//! Compare Git hook observations across a single approval attempt.
//!
//! A comparison cannot authorise execution. Files and configuration can change
//! between inspection and launch. Below FullAccess a caller must refuse to run
//! Git unless its own launch boundary enforces the approved inputs, even when
//! no hooks were observed. No such launcher is provided here.
//!
//! Inspect only in a trusted local environment or a sandbox that confines
//! filesystem and network access. Git itself reads repository indirection,
//! included configuration and environment settings before it reports paths.
//! If the caller cannot guarantee that boundary it must refuse inspection.

use std::path::{Path, PathBuf};

use hermes_core::authority::PermissionEnvelope;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

mod inspect;
#[cfg(test)]
use inspect::git_command;
use inspect::{
    canonical, check_hooks_dir, inspect_git, inspect_hook_file, parse_rev_parse_dirs,
    resolve_hooks_dir, run_git, single_path,
};

#[cfg(test)]
mod edge_tests;
#[cfg(test)]
mod tests;

/// Maximum hook file size hashed for content pinning (2 MiB).
pub const MAX_HOOK_BYTES: u64 = 2 * 1024 * 1024;

/// Operation shown to the approver and bound into the observation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GitHookOperation {
    Commit,
    Push,
    Merge,
    Rebase,
    Checkout,
    OtherRefUpdate,
    /// HTTP/API-only operation (e.g. pull request API) that does not invoke Git.
    ApiOnly,
}

impl GitHookOperation {
    /// Known file hooks to inspect. This list cannot constrain what Git executes.
    #[must_use]
    pub const fn candidate_hooks(self) -> &'static [&'static str] {
        // Merge, rebase and recursive commands can invoke other Git operations.
        // Conservatively inspect the union rather than inferring execution from a verb.
        match self {
            Self::ApiOnly => &[],
            _ => &[
                "applypatch-msg",
                "pre-applypatch",
                "post-applypatch",
                "pre-commit",
                "pre-merge-commit",
                "prepare-commit-msg",
                "commit-msg",
                "post-commit",
                "pre-rebase",
                "post-checkout",
                "post-merge",
                "pre-push",
                "post-rewrite",
                "post-index-change",
                "reference-transaction",
                "pre-auto-gc",
                "proc-receive",
                "pre-receive",
                "update",
                "post-receive",
                "post-update",
                "push-to-checkout",
                "sendemail-validate",
                "fsmonitor-watchman",
                "p4-changelist",
                "p4-prepare-changelist",
                "p4-post-changelist",
                "p4-pre-submit",
            ],
        }
    }

    const fn tag(self) -> &'static str {
        match self {
            Self::Commit => "commit",
            Self::Push => "push",
            Self::Merge => "merge",
            Self::Rebase => "rebase",
            Self::Checkout => "checkout",
            Self::OtherRefUpdate => "other_ref_update",
            Self::ApiOnly => "api_only",
        }
    }
}

/// Content-pinned identity of one executable hook discovered on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedHook {
    pub name: String,
    pub path: PathBuf,
    pub sha256: String,
    pub size_bytes: u64,
}

/// Resolved repository identity and hook discovery outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookDiscovery {
    pub git: PathBuf,
    pub cwd: PathBuf,
    /// The resolved worktree can differ from the invocation directory. Bare repositories have none.
    pub worktree: Option<PathBuf>,
    pub git_dir: PathBuf,
    pub repo_common_dir: PathBuf,
    pub hooks_dir: PathBuf,
    pub hooks: Vec<DetectedHook>,
}

/// Discovery outcome distinguishing verified hooks from ambiguous/unverifiable state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDiscoveryOutcome {
    Verified(HookDiscovery),
    Ambiguous(String),
}

/// Display the complete serialized request before recording consent. Only
/// discovery can construct a request and its fields cannot be edited in place.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct HookApprovalRequest {
    session_id: String,
    session_generation: u64,
    git: PathBuf,
    cwd: PathBuf,
    worktree: Option<PathBuf>,
    git_dir: PathBuf,
    repo_common_dir: PathBuf,
    operation: GitHookOperation,
    refs: Vec<String>,
    args: Vec<String>,
    hooks_dir: PathBuf,
    hooks: Vec<DetectedHook>,
}

impl HookApprovalRequest {
    /// Computes a deterministic SHA-256 digest binding every field of this request.
    #[must_use]
    pub fn binding_sha256(&self) -> String {
        let mut hasher = Sha256::new();
        hash_field(&mut hasher, b"v4");
        hash_field(&mut hasher, self.session_id.as_bytes());
        hash_field(&mut hasher, &self.session_generation.to_le_bytes());
        // A canonical worktree is absolute, so the empty path identifies a bare repository.
        let worktree = self.worktree.as_deref().unwrap_or(Path::new(""));
        for path in [
            &self.git,
            &self.cwd,
            worktree,
            &self.git_dir,
            &self.repo_common_dir,
        ] {
            hash_field(&mut hasher, path.as_os_str().as_encoded_bytes());
        }
        hash_field(&mut hasher, self.operation.tag().as_bytes());
        hash_list(&mut hasher, &self.refs);
        hash_list(&mut hasher, &self.args);
        hash_field(&mut hasher, self.hooks_dir.as_os_str().as_encoded_bytes());

        let mut sorted: Vec<&DetectedHook> = self.hooks.iter().collect();
        sorted.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
        hash_field(&mut hasher, &(sorted.len() as u64).to_le_bytes());
        for hook in sorted {
            hash_field(&mut hasher, hook.name.as_bytes());
            hash_field(&mut hasher, hook.path.as_os_str().as_encoded_bytes());
            hash_field(&mut hasher, hook.sha256.as_bytes());
            hash_field(&mut hasher, &hook.size_bytes.to_le_bytes());
        }
        hex::encode(hasher.finalize())
    }

    /// Record the observation displayed to the approver. The trusted caller
    /// is responsible for obtaining consent. This receipt grants no authority.
    #[must_use]
    pub fn approve_once(self) -> HookApprovalToken {
        HookApprovalToken(self.binding_sha256())
    }
}

/// An observation can be compared once, including on a failed attempt.
///
/// ```compile_fail
/// fn duplicate(t: hermes_tools::git_hook_approval::HookApprovalToken) {
///     let _ = t.clone();
/// }
/// ```
#[derive(Debug)]
pub struct HookApprovalToken(String);

/// Only FullAccess waives the prompt. No observation permits launching Git.
#[derive(Debug, PartialEq, Eq)]
pub enum HookApprovalDecision {
    FullAccess,
    NoGitRequested,
    NoHooksObserved,
    MatchedSnapshot,
    RequireApproval(HookApprovalRequest),
    /// Approval was previously granted but no longer matches.
    StaleApproval(HookApprovalRequest),
    /// Hook state could not be safely verified below `FullAccess`.
    DenyAmbiguous(String),
}

/// The caller must supply its trusted absolute Git executable. Never search
/// for a program in the repository or accept an executable from a request.
#[derive(Clone, Copy)]
pub struct GitContext<'a> {
    /// Stable, unique identity supplied by the session owner.
    pub session_id: &'a str,
    pub git: &'a Path,
    pub repo: &'a Path,
}

/// Inspect file hooks only. Refuse an effective configured hook, including
/// hooks from included config files, even when the hooks directory is empty.
#[must_use]
pub fn discover_hooks(ctx: GitContext<'_>, operation: GitHookOperation) -> HookDiscoveryOutcome {
    match discover_hooks_inner(ctx, operation) {
        Ok(discovery) => HookDiscoveryOutcome::Verified(discovery),
        Err(reason) => HookDiscoveryOutcome::Ambiguous(reason),
    }
}

fn discover_hooks_inner(
    ctx: GitContext<'_>,
    operation: GitHookOperation,
) -> Result<HookDiscovery, String> {
    if !ctx.git.is_absolute() || operation == GitHookOperation::ApiOnly {
        return Err(
            "hook discovery requires an absolute Git executable and a Git operation".into(),
        );
    }
    let git = canonical(ctx.git)?;
    let cwd = canonical(ctx.repo)?;
    let ctx = GitContext {
        session_id: ctx.session_id,
        git: &git,
        repo: &cwd,
    };
    let configured = inspect_git(
        ctx,
        &[
            "config",
            "--includes",
            "--name-only",
            "--get-regexp",
            r"^hook\.",
        ],
    )?;
    if configured.status.code() != Some(1)
        || !configured.stdout.is_empty()
        || !configured.stderr.is_empty()
    {
        return Err("configured hooks are present or could not be ruled out".into());
    }
    let rev = run_git(
        ctx,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-common-dir",
            "--git-dir",
            "--is-bare-repository",
        ],
    )?;
    let (common_dir, git_dir, is_bare) = parse_rev_parse_dirs(&rev)?;
    let worktree = if is_bare {
        None
    } else {
        Some(canonical(single_path(&run_git(
            ctx,
            &["rev-parse", "--show-toplevel"],
        )?)?)?)
    };
    let base_dir = worktree.as_deref().unwrap_or(&git_dir);
    let hooks_dir = resolve_hooks_dir(ctx, base_dir, &common_dir)?;
    check_hooks_dir(&hooks_dir)?;
    let mut hooks = Vec::new();
    for &name in operation.candidate_hooks() {
        #[cfg(windows)]
        if hooks_dir
            .join(format!("{name}.exe"))
            .try_exists()
            .map_err(|e| e.to_string())?
        {
            return Err(format!("unsupported executable hook alias: {name}.exe"));
        }
        if let Some(hook) = inspect_hook_file(&hooks_dir.join(name), name)? {
            hooks.push(hook);
        }
    }
    Ok(HookDiscovery {
        git,
        cwd,
        worktree,
        git_dir,
        repo_common_dir: common_dir,
        hooks_dir,
        hooks,
    })
}

/// Compare the current observation with the approved one. Taking the receipt
/// by value consumes it even if discovery fails or the binding has changed.
/// Supply only arguments after the subcommand. Global options may change the
/// inspected context. No arguments supplied here are ever executed.
#[must_use]
pub fn evaluate_hook_approval(
    envelope: &PermissionEnvelope,
    ctx: GitContext<'_>,
    session_generation: u64,
    operation: GitHookOperation,
    refs: Vec<String>,
    args: Vec<String>,
    token: Option<HookApprovalToken>,
) -> HookApprovalDecision {
    if operation == GitHookOperation::ApiOnly {
        return HookApprovalDecision::NoGitRequested;
    }
    if envelope.allow_git_hooks_without_prompt() {
        return HookApprovalDecision::FullAccess;
    }
    if ctx.session_id.is_empty()
        || args.iter().any(|arg| {
            arg.contains('\0')
                // After the commit subcommand these options reuse a message.
                || (operation != GitHookOperation::Commit
                    && (arg.starts_with("-c") || arg.starts_with("-C")))
                || matches!(
                    arg.split('=').next(),
                    Some(
                        "--git-dir"
                            | "--work-tree"
                            | "--namespace"
                            | "--config-env"
                            | "--exec-path"
                            | "--bare"
                            | "--super-prefix"
                            | "--attr-source"
                    )
                )
        })
    {
        return HookApprovalDecision::DenyAmbiguous(
            "missing session or unsupported Git arguments".into(),
        );
    }
    let discovery = match discover_hooks(ctx, operation) {
        HookDiscoveryOutcome::Verified(d) => d,
        HookDiscoveryOutcome::Ambiguous(reason) => {
            return HookApprovalDecision::DenyAmbiguous(reason);
        }
    };
    if discovery.hooks.is_empty() && token.is_none() {
        return HookApprovalDecision::NoHooksObserved;
    }
    let request = HookApprovalRequest {
        session_id: ctx.session_id.to_owned(),
        session_generation,
        git: discovery.git,
        cwd: discovery.cwd,
        worktree: discovery.worktree,
        git_dir: discovery.git_dir,
        repo_common_dir: discovery.repo_common_dir,
        operation,
        refs,
        args,
        hooks_dir: discovery.hooks_dir,
        hooks: discovery.hooks,
    };

    match token {
        Some(tok) if tok.0 == request.binding_sha256() => HookApprovalDecision::MatchedSnapshot,
        Some(_) => HookApprovalDecision::StaleApproval(request),
        None => HookApprovalDecision::RequireApproval(request),
    }
}

fn hash_field(hasher: &mut Sha256, bytes: &[u8]) {
    hasher.update((bytes.len() as u64).to_le_bytes());
    hasher.update(bytes);
}

fn hash_list(hasher: &mut Sha256, items: &[String]) {
    hash_field(hasher, &(items.len() as u64).to_le_bytes());
    for item in items {
        hash_field(hasher, item.as_bytes());
    }
}
