// Programs, wrapper words and shell arguments given by an expansion, and zsh
// code: not known until the shell runs, so a person decides (not blocked).

const COMPUTED: &str = "an expansion may name another command";
const ZSH: &str = "zsh code may run commands in forms too unclear to check";

fn assert_asks(commands: &[&str], reason: &str) {
    for command in commands {
        let read = pipe_shell::command_lines::command_lines(command).unwrap();
        assert_eq!(read.ask, Some(reason), "{command:?}");
        assert_eq!(hardline_reason(command, false), None, "{command:?}");
        assert!(detect_dangerous_command(command).is_some(), "{command:?}");
        assert_eq!(
            check_approval(command),
            ApprovalDecision::RequiresConfirmation,
            "{command:?}"
        );
    }
}

#[test]
fn an_expansion_in_a_program_or_wrapper_word_asks() {
    assert_asks(
        &[
            "\"$VENV/bin/python\" x.py",
            "eval \"$(ssh-agent -s)\"",
            "sudo -u \"$USER\" cmd",
            "command -v \"$x\"",
            "bash script.sh \"$x\"",
            "cmd=ls; \"$cmd\"",
            "$cmd now",
            "\"${x:-ls}\"",
            "re$x",
            "$(echo ls)",
            "`echo ls`",
            "$((1))",
            "<(echo) x",
            "env \"$cmd\"",
            "env FOO=$x",
            "env -$opts",
            "sudo -u $user ls",
            "command \"$cmd\" now",
            "exec nohup $cmd",
            "flock $lock ls",
            "time $cmd",
            "if $cmd; then :; fi",
            "! $cmd",
        ],
        COMPUTED,
    );
}

#[test]
fn an_expansion_in_shell_args_asks_and_non_command_expansions_pass() {
    assert_asks(
        &[
            "sh -c '\"$cmd\"'",
            "bash -c 'sudo $(echo ls)'",
            "cmd=ls; sh -c \"$cmd\"",
            "sh -c \"$(printf ls)\"",
            "sh $opts",
            "bash -c 'echo \"$1\"' _ \"$x\"",
            "fish -c \"$cmd\"",
            "fish --command=$cmd",
            "(($cmd) )",
            "echo $(($cmd) )",
        ],
        COMPUTED,
    );
    assert_hardline(&[
        "\"$cmd\"; r'e'boot",
        "$(echo ls); re{boot,}",
        "sudo bash -c \"reboot $x\"",
        "sh -c \"$x\"; 'reboot'",
    ]);
    for command in [
        "FOO=$x ls",
        "x=$(date) true",
        "echo \"$x\" $(date) `date`",
        "exec >\"$log\" 2>&1",
        "[ -n \"$x\" ] && echo y",
        "for f in $files; do echo \"$f\"; done",
        "case $x in $y) echo y;; esac",
        "a=($x $y)",
        "(( $# > 1 )) && echo many",
        "echo $(( $n + 1 ))",
        "sh -c 'echo \"$HOME\"'",
    ] {
        assert_eq!(
            pipe_shell::command_lines::command_lines(command).unwrap().ask,
            None,
            "{command:?}"
        );
        assert_eq!(hardline_reason(command, false), None, "{command:?}");
    }
}

#[test]
fn zsh_code_asks() {
    assert_asks(
        &[
            "zsh -c 'for i (1) ls'",
            "zsh -c 'if [[ -n x ]] ls'",
            "zsh -c 'while true { ls }'",
            "zsh -c 'echo hi'",
            "zsh -fc ls",
            "sudo zsh -c ls",
            "sh -c \"zsh -c 'ls'\"",
        ],
        ZSH,
    );
    assert_no_hardline(&["zsh", "zsh -f script.zsh", "zsh -c"]);
    assert_eq!(
        pipe_shell::command_lines::command_lines("zsh -f script.zsh")
            .unwrap()
            .ask,
        None
    );
}

#[test]
fn the_first_reason_a_person_must_decide_is_kept() {
    let read = pipe_shell::command_lines::command_lines("zsh -c ls; \"$cmd\"").unwrap();
    assert_eq!(read.ask, Some(ZSH));
}

#[test]
fn a_command_no_pattern_names_is_asked_about_by_its_reason() {
    for command in [
        "\"$VENV/bin/python\" x.py",
        "eval \"$(ssh-agent -s)\"",
        "sudo -u \"$USER\" cmd",
        "command -v \"$x\"",
        "bash script.sh \"$x\"",
    ] {
        let finding = detect_dangerous_command(command).unwrap();
        assert_eq!(finding.pattern_key, COMPUTED, "{command:?}");
        assert_eq!(finding.description, COMPUTED, "{command:?}");
    }
}

#[test]
fn hardening_quotes_loops_and_arithmetic_fallbacks() {
    for command in [
        "echo \"${a:-it's}\" && rm \"-rf\" /",
        "echo \"${a:-'}\" && rm '-rf' /",
    ] {
        assert_eq!(
            hardline_reason(command, false),
            Some("shell code too nested or ambiguous to check"),
            "{command:?}"
        );
    }
    assert_hardline(&[
        "echo \"it's\" && rm \"-rf\" /",
        "case x in (a) /sbin/reboot;; esac",
        "case x in (a|b) /sbin/reboot;; esac",
        "{ case x in (a) 'reboot';; esac; }",
        "for ((i=0; i<1; i++)) do /sbin/reboot; done",
        "for ((i=0; i<1; i++)) { /sbin/reboot; }",
        "if :; then for ((i=0; i<1; i++)) do 'reboot'; done; fi",
        "((true) && 'reboot' )",
        "((true) ; (reboot))",
        "((true) | (reboot))",
        "echo $((true) ; (reboot))",
    ]);
    assert_no_hardline(&["echo \"${a:-'x'}\"", "(( (1 + 2) * 3 ))"]);
    for command in [
        r"echo `re\\boot`",
        r"echo `\$cmd`",
        "echo \"`\\\"rm\\\" \\\"-rf\\\" /`\"",
    ] {
        assert_eq!(
            hardline_reason(command, false),
            Some("escapes inside backticks too unclear to check"),
            "{command:?}"
        );
    }
}

#[test]
fn hardening_wrappers_carriers_and_redirections() {
    assert_hardline(&[
        "env 'FOO=1' /sbin/reboot",
        "env -- 'FOO=1' /sbin/reboot",
        "env -S '/sbin/reboot'",
        "env -Sreboot",
        "env -S '-i' /sbin/reboot",
        "env -S 'FOO=1' 'reboot'",
        "env -S '' /sbin/reboot",
        "env -S '-i' bash -c 'reboot'",
        "env --split-string='rm -rf /'",
        "env --split='reboot'",
        "env --split 'FOO=1 /sbin/reboot'",
        "flock /tmp/x -c '/sbin/reboot'",
        "flock -c '/sbin/reboot' /tmp/x",
        "flock /tmp/x --command='/sbin/reboot'",
        "flock /tmp/x --comm='reboot'",
        "flock /tmp/x -creboot",
        "eval '/sbin/reboot'",
        "eval 'echo hi; /sbin/reboot'",
        "eval -- 'rm -rf /'",
        "eval {reboot,}",
        r"sh -c $'echo hi >/dev/\x73da'",
        r"echo hi >/dev/$'\x73'da",
        "echo hi > '/dev/sda'",
        "echo hi {fd}>'/dev/sda'",
        "echo hi <>'/dev/sda'",
    ]);
    assert_no_hardline(&[
        "env -S",
        "env -S 'echo' *.log",
        "flock /tmp/x -c 'echo hi'",
        "eval 'echo hi'",
        "cat < '/dev/sda'",
    ]);
    assert_asks(&["env -S \"$cmd\"", "flock /tmp/x -c \"$cmd\""], COMPUTED);
    assert!(detect_dangerous_command(r"sh -c $'echo hi >/etc/\x70asswd'").is_some());
}

#[test]
fn hardening_expansion_boundaries_and_plus_s() {
    for command in [
        "((re{boot,}) )",
        "((rebo?t) )",
        "echo $((re{boot,}) )",
        "sh -c X={';/sbin/reboot',a}",
        "sh -c X={';rm \"-rf\" /',a}",
        "env X={a,b} ls",
        "bash +s *.sh",
    ] {
        assert_eq!(
            hardline_reason(command, false),
            Some("a glob or brace may expand into another command"),
            "{command:?}"
        );
    }
}

#[test]
fn hardening_fish_quotes_eval_backticks_and_options() {
    assert_hardline(&[
        "fish -c \"echo 'a\\''; /sbin/reboot\"",
        "fish -c \"echo 'a\\\\\\\\'; /sbin/reboot\"",
        "fish -c 'echo x=(/sbin/reboot)'",
        "fish -c 'echo x=(re{boot,})'",
        "fish -p /tmp/p -c '/sbin/reboot'",
        "fish -d 1 -c '/sbin/reboot'",
        "fish --profile /tmp/p -c '/sbin/reboot'",
        "fish --profile=/tmp/p -c '/sbin/reboot'",
        "fish -c 'eval \"echo '\\''a\\\\'\\'''\\''; /sbin/reboot\"'",
        "fish -c 'eval \"a=(/sbin/reboot)\"'",
        "fish -c 'echo \"`\"; /sbin/reboot'",
        "fish -c 'echo ` && /sbin/reboot'",
    ]);
    assert_asks(&["fish -c 'echo x=($cmd)'"], COMPUTED);
    assert_no_hardline(&[
        "fish -c \"echo 'it\\'s ok'\"",
        "fish -c 'echo $argv' *.log",
        "fish -c 'echo $argv' -- *.log",
    ]);
}

#[test]
fn hardening_avoids_false_positives_on_heredocs_globs_data_and_backticks() {
    assert_no_hardline(&[
        "cat <<EOF\nhello \\\nworld\nEOF",
        "cat <<-EOF\n\thello \\\n\tworld\n\tEOF",
        "bash run.sh *.log",
        "bash -x run.sh *.log",
        "bash -c 'echo \"$@\"' _ *.log",
        "bash -s *.log",
        "fish run.fish *.log",
        "fish -- run.fish *.log",
    ]);
    assert_hardline(&[
        "cat <<EOF\nEO\\\nF\nreboot",
        "cat <<EOF\nx\\\nEOF\nreboot\nEOF",
        "bash *.sh",
        "fish -c {reboot,}",
        "case x in (a) (reboot);; esac",
        "a=($(reboot))",
        "echo $(($(reboot)))",
    ]);
    let safe_data = [
        "echo $((reboot))",
        "(( reboot = 1 ))",
        "(( a | reboot ))",
        "a=(reboot)",
        "case $x in reboot) echo hi;; esac",
        "case $x in foo|reboot) echo hi;; esac",
        "case $x in (reboot) echo hi;; esac",
        "case $x in (foo|reboot) echo hi;; esac",
        "case \"$1\" in (-h) echo help;; (*.log) echo log;; esac",
        "case x in (a) :;; (reboot) :;; esac",
        "case x in\n(-h) echo 1;;\n(reboot) echo 2;;\nesac",
        "echo `echo \"it's\"`",
    ];
    assert_no_hardline(&safe_data);
    for command in safe_data {
        assert_eq!(detect_dangerous_command(command), None, "{command:?}");
    }
}

#[test]
fn hardening_case_depth_fish_private_env_comments_and_sudo_list() {
    assert_hardline(&[
        "case x in x) (/sbin/reboot);; esac",
        "case x in a) echo 1;; b|c) (reboot);; esac",
        "fish -P -c '/sbin/reboot'",
        "env -S 'FOO=1 #' /sbin/reboot",
        "env -S 'rm #' -rf /",
    ]);
    assert_no_hardline(&[
        "case x in a|b) echo 1;; (*.log) echo 2;; esac",
        "case x in (a) echo esac;; (reboot) :;; esac",
        "env -S \"echo '#'\" /sbin/reboot",
        "env -S 'echo \"#\"' /sbin/reboot",
        "env -S 'echo a\\#b' /sbin/reboot",
        "sudo --list /sbin/reboot",
    ]);
    assert_eq!(
        hardline_reason("sudo --list /sbin/reboot", false),
        None
    );
}

#[test]
fn hardening_env_split_gnu_escapes_quotes_and_vars() {
    assert_hardline(&[
        "eval \"--\" /sbin/reboot",
        "env -S \"FOO='a\\\\''\" /sbin/reboot",
        "env -S \"FOO=1\\\\c'\" /sbin/reboot",
        "env -S 'sh\\_-c\\_/sbin/reboot'",
        "env -S \"FOO='unclosed\" /sbin/reboot",
        "env -S 'FOO=\"unclosed' /sbin/reboot",
        "env -S 'FOO=\"1\\c\"' /sbin/reboot",
        "env -S 'echo \\q'",
        "env -S 'echo a\\'",
    ]);
    assert_asks(&["env -S '${CMD}'", "env -S '\"${CMD}\"'"], COMPUTED);
    assert_no_hardline(&[
        "env -S 'echo' *.log",
        "env -S 'echo \"a\\_b\\t\\n\\r\\f\\v\"'",
        "env -S 'echo \"\\\"\\\\\\$\"'",
        "env -S 'printf %s \"a\\#b\"'",
        "env -S \"echo ''\"",
    ]);
    let lines = |cmd: &str| pipe_shell::command_lines::command_lines(cmd).unwrap().lines;
    assert_eq!(lines("bash -c $'echo \\xc3\\xa9'")[1], "echo é");
    assert_eq!(lines("bash -c $'echo \\303\\251'")[1], "echo é");
    assert_eq!(lines("bash -c $'echo \\c?'")[1], "echo \x7f");
}
