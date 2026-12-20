//! Token-preserving command-tree classification for unattended ship-code guards and the
//! Windows dangerous-command approval floor (V1-1B).

mod classify;

use hermes_core::authority::{
    ActionKind, AuthorityDecision, AuthorityDecisionSink, DecisionOutcome, DecisionReason,
    ExecutionAuthority, PolicyRevision, PolicyRule, RequestId, RequestScope, TargetDescriptor,
};

use classify::{
    classify_pipeline_fetch_then_run, classify_ship_code_tokens, classify_windows_floor_tokens,
    strip_heredoc_bodies,
};

use super::CommandGuardResult;

const MAX_WRAPPER_DEPTH: usize = 4;

pub(super) fn normalize_exe(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches(|c| c == '"' || c == '\'');
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    for ext in [".exe", ".com", ".bat", ".cmd", ".ps1"] {
        if let Some(stem) = base.strip_suffix(ext) {
            return stem.to_string();
        }
    }
    base
}

pub(super) fn is_env_assignment(tok: &str) -> bool {
    let Some((k, _)) = tok.split_once('=') else {
        return false;
    };
    !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Splits a script into statements (`;`, `\n`, `&&`, `||`), each statement into pipeline
/// stages (`|`), and each stage into quote-stripped tokens preserving argument boundaries.
fn parse_script_pipelines(script: &str) -> Result<Vec<Vec<Vec<String>>>, &'static str> {
    let cleaned = strip_heredoc_bodies(script)?;
    let mut statements: Vec<Vec<Vec<String>>> = Vec::new();
    let mut current_pipeline: Vec<Vec<String>> = Vec::new();
    let mut current_stage: Vec<String> = Vec::new();
    let mut cur_tok = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = cleaned.chars().peekable();

    let flush_tok = |cur_tok: &mut String, in_token: &mut bool, stage: &mut Vec<String>| {
        if *in_token {
            stage.push(std::mem::take(cur_tok));
            *in_token = false;
        }
    };
    let flush_stage = |stage: &mut Vec<String>, pipeline: &mut Vec<Vec<String>>| {
        if !stage.is_empty() {
            pipeline.push(std::mem::take(stage));
        }
    };
    let flush_pipeline = |pipeline: &mut Vec<Vec<String>>, stmts: &mut Vec<Vec<Vec<String>>>| {
        if !pipeline.is_empty() {
            stmts.push(std::mem::take(pipeline));
        }
    };

    while let Some(c) = chars.next() {
        match quote {
            Some(q) if c == q => {
                quote = None;
                in_token = true;
            }
            Some(_) => {
                cur_tok.push(c);
                in_token = true;
            }
            None if c == '\'' || c == '"' => {
                quote = Some(c);
                in_token = true;
            }
            None if c == '\\' && matches!(chars.peek(), Some('\n' | '\r')) => {
                // Line continuation: skip newline so `curl x \\\n| sh` stays one pipeline.
                if chars.next() == Some('\r') && chars.peek() == Some(&'\n') {
                    chars.next();
                }
            }
            None if c == '|' && chars.peek() != Some(&'|') => {
                flush_tok(&mut cur_tok, &mut in_token, &mut current_stage);
                flush_stage(&mut current_stage, &mut current_pipeline);
            }
            None if matches!(c, ';' | '\n' | '\r' | '&' | '|') => {
                flush_tok(&mut cur_tok, &mut in_token, &mut current_stage);
                flush_stage(&mut current_stage, &mut current_pipeline);
                flush_pipeline(&mut current_pipeline, &mut statements);
                if (c == '|' || c == '&') && chars.peek() == Some(&c) {
                    chars.next();
                }
            }
            None if c.is_whitespace() => {
                flush_tok(&mut cur_tok, &mut in_token, &mut current_stage);
            }
            None => {
                cur_tok.push(c);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unclosed quote in command");
    }
    flush_tok(&mut cur_tok, &mut in_token, &mut current_stage);
    flush_stage(&mut current_stage, &mut current_pipeline);
    flush_pipeline(&mut current_pipeline, &mut statements);
    Ok(statements)
}

/// Strips recognized wrapper options while preserving exact token slice boundaries.
/// Returns `Err(())` on unrecognized wrapper flags or missing wrapped command (fail-closed).
pub(super) fn strip_wrapper_prefix<'a>(
    exe: &str,
    tokens: &'a [String],
) -> Result<&'a [String], ()> {
    let mut i = 1;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "--" {
            i += 1;
            break;
        }
        if exe == "env" && is_env_assignment(tok) {
            i += 1;
            continue;
        }
        if exe == "sudo" {
            if matches!(tok, "-u" | "-g" | "-C" | "-h" | "-p" | "-r" | "-t" | "-T") {
                if i + 1 >= tokens.len() {
                    return Err(());
                }
                i += 2;
                continue;
            }
            if matches!(
                tok,
                "-E" | "-n" | "-H" | "-S" | "-k" | "-A" | "-b" | "-s" | "-i"
            ) {
                i += 1;
                continue;
            }
            if tok.starts_with('-') {
                return Err(());
            }
            break;
        }
        if exe == "env" {
            if matches!(tok, "-u" | "-C" | "--unset" | "--chdir") {
                if i + 1 >= tokens.len() {
                    return Err(());
                }
                i += 2;
                continue;
            }
            if matches!(tok, "-i" | "-" | "--ignore-environment" | "-0" | "--null") {
                i += 1;
                continue;
            }
            if tok.starts_with('-') {
                return Err(());
            }
            break;
        }
        if exe == "command" && matches!(tok, "-v" | "-V") {
            return Ok(&[]);
        }
        if exe == "command" && matches!(tok, "-p") {
            i += 1;
            continue;
        }
        if tok.starts_with('-') {
            return Err(());
        }
        break;
    }
    if i < tokens.len() {
        Ok(&tokens[i..])
    } else {
        Err(())
    }
}

struct ParsedCommandTree {
    invocations: Vec<Vec<String>>,
    pipelines: Vec<Vec<Vec<String>>>,
    uncertain: bool,
}

fn process_tokens(tokens: &[String], depth: usize, tree: &mut ParsedCommandTree) {
    if depth > MAX_WRAPPER_DEPTH {
        tree.uncertain = true;
        return;
    }
    let mut start = 0;
    while start < tokens.len() && is_env_assignment(&tokens[start]) {
        start += 1;
    }
    let slice = &tokens[start..];
    if slice.is_empty() {
        return;
    }
    tree.invocations.push(slice.to_vec());
    let exe = normalize_exe(&slice[0]);

    if matches!(exe.as_str(), "env" | "sudo" | "nohup" | "time" | "command") {
        match strip_wrapper_prefix(&exe, slice) {
            Ok(inner_tokens) => process_tokens(inner_tokens, depth + 1, tree),
            Err(()) => tree.uncertain = true,
        }
    } else if matches!(exe.as_str(), "sh" | "bash" | "zsh" | "dash" | "ash") {
        if let Some(pos) = slice.iter().position(|t| {
            t == "-c"
                || t == "-lc"
                || t == "-ec"
                || (t.starts_with('-') && !t.starts_with("--") && t.contains('c'))
        }) {
            if let Some(inner) = slice.get(pos + 1) {
                collect_command_tree(inner, depth + 1, tree);
            } else {
                tree.uncertain = true;
            }
        }
    } else if exe == "cmd" {
        if let Some(pos) = slice
            .iter()
            .position(|t| t.eq_ignore_ascii_case("/c") || t.eq_ignore_ascii_case("/k"))
        {
            if pos + 1 == slice.len() {
                tree.uncertain = true;
            } else if pos + 2 == slice.len() {
                collect_command_tree(&slice[pos + 1], depth + 1, tree);
            } else {
                process_tokens(&slice[pos + 1..], depth + 1, tree);
            }
        } else if slice.len() > 1 {
            tree.uncertain = true;
        }
    } else if matches!(exe.as_str(), "powershell" | "pwsh") {
        if let Some(pos) = slice.iter().position(|t| {
            let l = t.to_ascii_lowercase();
            matches!(l.as_str(), "-c" | "-command" | "/c" | "/command")
        }) {
            if pos + 1 == slice.len() {
                tree.uncertain = true;
            } else if pos + 2 == slice.len() {
                collect_command_tree(&slice[pos + 1], depth + 1, tree);
            } else {
                process_tokens(&slice[pos + 1..], depth + 1, tree);
            }
        } else if slice.iter().skip(1).any(|t| {
            let l = t.to_ascii_lowercase();
            matches!(l.as_str(), "-f" | "-file" | "/f" | "/file")
        }) {
            tree.uncertain = true;
        }
    }
}

fn collect_command_tree(command: &str, depth: usize, tree: &mut ParsedCommandTree) {
    if depth > MAX_WRAPPER_DEPTH {
        tree.uncertain = true;
        return;
    }
    let Ok(statements) = parse_script_pipelines(command) else {
        tree.uncertain = true;
        return;
    };
    for pipeline in statements {
        if pipeline.len() >= 2 {
            tree.pipelines.push(pipeline.clone());
        }
        for stage in pipeline {
            process_tokens(&stage, depth, tree);
        }
    }
}

/// Detects ship-code commands across token-preserving wrappers and statements.
/// Fails closed on unclosed quotes, unsupported wrapper flags, or exceeded depth.
pub fn detect_ship_code_command(command: &str) -> Option<(TargetDescriptor, &'static str)> {
    let mut tree = ParsedCommandTree {
        invocations: Vec::new(),
        pipelines: Vec::new(),
        uncertain: false,
    };
    collect_command_tree(command, 0, &mut tree);
    if let Some(hit) = tree
        .invocations
        .iter()
        .find_map(|tokens| classify_ship_code_tokens(tokens))
    {
        return Some(hit);
    }
    if tree.uncertain {
        return Some((
            TargetDescriptor::ShipCodeUnparsedWrapper,
            "unparsed or deeply nested shell wrapper refused fail-closed",
        ));
    }
    None
}

/// Detects Windows destructive approval-floor patterns recursively across parsed pipelines,
/// token-preserving wrappers, aliases, and paths. Fails closed on uncertain syntax.
pub fn detect_windows_dangerous_command(command: &str) -> Option<(TargetDescriptor, &'static str)> {
    let mut tree = ParsedCommandTree {
        invocations: Vec::new(),
        pipelines: Vec::new(),
        uncertain: false,
    };
    collect_command_tree(command, 0, &mut tree);
    for pipeline in &tree.pipelines {
        if let Some(hit) = classify_pipeline_fetch_then_run(pipeline) {
            return Some(hit);
        }
    }
    if let Some(hit) = tree
        .invocations
        .iter()
        .find_map(|tokens| classify_windows_floor_tokens(tokens))
    {
        return Some(hit);
    }
    if tree.uncertain {
        return Some((
            TargetDescriptor::WinFloorUnparsedCommand,
            "unparsed or ambiguous shell wrapper requires confirmation",
        ));
    }
    None
}

/// Evaluates V1-1B unattended ship-code guard (runs even when host guards are bypassed).
pub(super) fn evaluate_unattended_ship_code(
    command: &str,
    authority: Option<&ExecutionAuthority>,
    cron_session: bool,
    sink: Option<&dyn AuthorityDecisionSink>,
) -> Option<CommandGuardResult> {
    let unattended = authority.is_none_or(ExecutionAuthority::is_unattended) || cron_session;
    if !unattended {
        return None;
    }
    let (target, desc) = detect_ship_code_command(command)?;
    if let (Some(auth), Some(sink)) = (authority, sink) {
        let decision = AuthorityDecision::from_authority(
            auth,
            RequestId::generate(RequestScope::Cmd),
            ActionKind::ShipCode,
            target,
            DecisionOutcome::Denied,
            PolicyRule::UnattendedShipCode,
            PolicyRevision::V1,
            DecisionReason::InteractiveApprovalRequired,
        );
        let _ = sink.record(&decision);
    }
    Some(CommandGuardResult::blocked(
        format!("BLOCKED: Unattended turn cannot execute ship-code action ({desc})."),
        Some(target.as_str().to_string()),
        Some(desc.to_string()),
    ))
}

/// Evaluates V1-1B unattended Windows approval floor before bypasses.
pub(super) fn evaluate_unattended_windows_floor(
    command: &str,
    authority: Option<&ExecutionAuthority>,
    cron_session: bool,
    sink: Option<&dyn AuthorityDecisionSink>,
) -> Option<CommandGuardResult> {
    let unattended = authority.is_none_or(ExecutionAuthority::is_unattended) || cron_session;
    if !unattended {
        return None;
    }
    let (target, desc) = detect_windows_dangerous_command(command)?;
    if let (Some(auth), Some(sink)) = (authority, sink) {
        let decision = AuthorityDecision::from_authority(
            auth,
            RequestId::generate(RequestScope::Cmd),
            ActionKind::CommandExec,
            target,
            DecisionOutcome::Denied,
            PolicyRule::UnattendedWindowsFloor,
            PolicyRevision::V1,
            DecisionReason::InteractiveApprovalRequired,
        );
        let _ = sink.record(&decision);
    }
    Some(CommandGuardResult::blocked(
        format!("BLOCKED: Unattended turn cannot execute Windows approval-floor command ({desc})."),
        Some(target.as_str().to_string()),
        Some(desc.to_string()),
    ))
}

/// Records an authoritative decision; fails closed if a sink is configured without authority
/// or if the sink returns `Err`.
pub(super) fn record_protected_approval(
    authority: Option<&ExecutionAuthority>,
    sink: Option<&dyn AuthorityDecisionSink>,
    target_descriptor: TargetDescriptor,
    policy_rule: PolicyRule,
    outcome: DecisionOutcome,
    reason: DecisionReason,
) -> Result<(), String> {
    let Some(sink) = sink else {
        return Ok(());
    };
    let Some(auth) = authority else {
        return Err("missing execution authority for configured audit sink".to_string());
    };
    let decision = AuthorityDecision::from_authority(
        auth,
        RequestId::generate(RequestScope::Cmd),
        ActionKind::CommandExec,
        target_descriptor,
        outcome,
        policy_rule,
        PolicyRevision::V1,
        reason,
    );
    sink.record(&decision)
}
