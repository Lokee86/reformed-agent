// Each input runs in real shells with PATH holding only stubs that log their
// own name, and every command a shell ran must start a line the checker
// reads, as the patterns read a verb. Nothing real runs: the environment is
// cleared, and no input names a program by path, clears or resets PATH
// (`env -`, `command -p`, a login shell reading /etc/profile) or uses `kill`,
// a builtin. Text the checker refuses or asks about runs too, but only to
// show that a stub ran: refusing fails closed and a person decides on asks. Each input must run a stub unless it
// is in `RUNS_NOTHING` (then it must not) or the shell lacks its syntax
// (`LACKS`). Left out: sudo, doas, screen and unbuffer (privileges or
// sessions), and the accepted left-outs (`nice`, `timeout`, `xargs`, `su`,
// `runuser`, `env -S`, `flock -c`, the code `eval` joins from its words,
// `(cat <<EOF)`).
#[cfg(unix)]
mod shell_differential {
    use crate::approval::pipe_shell::command_lines::{command_lines, Lines};
    use std::collections::BTreeSet;
    use std::fs;
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    /// Inputs bash, sh and zsh run.
    const SHARED: &str = "\
        prlimit --nproc=64 shutdown now\x1e\
        prlimit -o RESOURCE shutdown now\x1e\
        flock hermes.lock shutdown now\x1e\
        flock -- hermes.lock shutdown now\x1e\
        flock -n -- hermes.lock shutdown now\x1e\
        flock -w 5 hermes.lock reboot\x1e\
        nohup flock hermes.lock reboot\x1e\
        env FOO=1 flock hermes.lock reboot\x1e\
        ls; setsid poweroff\x1e\
        sh -c 'reboot'\x1e\
        bash -c 'shutdown -h now'\x1e\
        dash -c 'reboot'\x1e\
        zsh -c 'reboot'\x1e\
        sh -c -x 'reboot'\x1e\
        bash -c -e 'reboot'\x1e\
        sh -ce -- 'reboot'\x1e\
        bash -c -o nounset 'reboot'\x1e\
        bash +c 'reboot'\x1e\
        bash +xc 'reboot'\x1e\
        sh -cx 'reboot'\x1e\
        sh -c 'sh -c reboot'\x1e\
        sh -c \"sh -c 'sh -c reboot'\"\x1e\
        env FOO=1 sh -c 'reboot'\x1e\
        flock hermes.lock sh -c 'reboot'\x1e\
        bash -oo errexit nounset -c reboot\x1e\
        zsh -Gc 'reboot'\x1e\
        sh -c 'echo reboot'\x1e\
        sh -- -c reboot\x1e\
        bash -c 'git commit -m reboot'\x1e\
        command reboot\x1e\
        builtin exec reboot\x1e\
        eval reboot\x1e\
        exec reboot\x1e\
        noglob reboot\x1e\
        nocorrect reboot\x1e\
        true; - reboot\x1e\
        repeat 1 reboot\x1e\
        zsh -c 'noglob reboot'\x1e\
        rm '-rf' x\x1e\
        rm \\\n'-rf' x\x1e\
        re\\\nboot\x1e\
        're'\\\n\"boot\"\x1e\
        'shutdown' now\x1e\
        echo 'a\nb'; reboot\x1e\
        echo \"a\\\nb\" && reboot\x1e\
        echo \"$((1 << 2))\"; reboot\x1e\
        echo 'rm' -rf\x1e\
        find x -name 'rm' -print\x1e\
        {reboot,}\x1e\
        re{boot,}\x1e\
        {r..r}eboot\x1e\
        {reboot}\x1e\
        rebo?t\x1e\
        re[b]oot\x1e\
        rebo*\x1e\
        {env,reboot}\x1e\
        env {reboot,}\x1e\
        flock {-n,hermes.lock} reboot\x1e\
        sh -c {reboot,}\x1e\
        sh {-c,reboot}\x1e\
        bash -c 'rebo?t'\x1e\
        (rebo?t)\x1e\
        echo rebo* {a,b}\x1e\
        [ -n x ] && reboot\x1e\
        [[ -n x ]] && reboot\x1e\
        case reboot in rebo?t) reboot;; esac\x1e\
        case x in\n*) reboot;;\nesac\x1e\
        case x in\na*|*) reboot;;\nesac\x1e\
        a=(rebo*); reboot\x1e\
        echo $(echo $(reboot))\x1e\
        echo \"$(echo \"$(reboot)\")\"\x1e\
        echo `reboot`\x1e\
        echo \"`reboot`\"\x1e\
        cat <(reboot); wait\x1e\
        cat <(echo $(reboot)); wait\x1e\
        echo >(reboot); wait\x1e\
        echo $( (reboot) )\x1e\
        echo ${x:-$(reboot)}\x1e\
        echo \"${x:-$(reboot)}\"\x1e\
        x=$(reboot) true\x1e\
        echo $((reboot) )\x1e\
        ((reboot) )\x1e\
        reboot > out.txt\x1e\
        > out.txt reboot\x1e\
        2>&1 reboot\x1e\
        echo hi > o.txt; < o.txt reboot\x1e\
        echo hi >o.txt\nreboot\x1e\
        cat <<< reboot\x1e\
        cat <<< $(reboot)\x1e\
        echo hi >$(reboot)\x1e\
        cat <<EOF\nhi\nEOF\nreboot\x1e\
        cat <<'EOF'\nreboot\nEOF\x1e\
        cat <<\"EOF\"\n$(reboot)\nEOF\x1e\
        cat <<-EOF\n\thi\n\tEOF\nreboot\x1e\
        cat <<EOF; reboot\nhi\nEOF\x1e\
        cat <<EOF\n$(reboot)\nEOF\x1e\
        cat <<EOF\n`reboot`\nEOF\x1e\
        cat <<EOF\n${x:-$(reboot)}\nEOF\x1e\
        cat <<A <<B\na\nA\n$(reboot)\nB\x1e\
        echo \"$(cat <<'EOF'\nreboot\nEOF\n)\"\x1e\
        cat <<EOF\nEO\\\nF\nreboot\x1e\
        cat <<EOF\nx\\\nEOF\nreboot\nEOF\x1e\
        cat <<'EOF' > n.md\nit's data\nEOF\nrm '-rf' x\x1e\
        $'\\x72eboot'\x1e\
        $'\\x72\\145b\\U0000006fot'\x1e\
        $'reboot\\0x'\x1e\
        re$'\\U80000000'boot\x1e\
        re$'\\UFFFFFFFF'boot\x1e\
        bash -c $'echo hi\\nreboot'\x1e\
        rm $'-r\\x66' x\x1e\
        echo hi\nreboot$x\x1e\
        if :; then reboot$(:); fi\x1e\
        true | reboot{,}\x1e\
        reboot.exe\x1e\
        shutdown.exe now\x1e\
        bash.exe -c reboot\x1e\
        if true; then reboot; fi\x1e\
        { reboot; }\x1e\
        ! reboot\x1e\
        time reboot\x1e\
        coproc reboot; wait\x1e\
        coproc NAME { reboot; }; wait\x1e\
        while :; do shutdown now; break; done\x1e\
        { bash -c \"rm '-rf' x\"; }\x1e\
        f() { reboot; }; f\x1e\
        function f { reboot; }; f\x1e\
        f() ( rm '-rf' x ); f\x1e\
        case x in x) reboot;; esac\x1e\
        case x in (x) reboot;; esac\x1e\
        { case x in (x) reboot;; esac; }\x1e\
        for i in 1; do reboot; done\x1e\
        for ((i=0; i<1; i++)) do reboot; done\x1e\
        if :; then for ((i=0; i<1; i++)) do reboot; done; fi\x1e\
        env 'FOO=1' reboot\x1e\
        env -S 'FOO=1' reboot\x1e\
        env -S 'FOO=1 #' reboot\x1e\
        env -S \"FOO='a\\\\''\" reboot\x1e\
        env -S \"FOO=1\\\\c'\" reboot\x1e\
        env -S 'sh\\_-c\\_reboot'\x1e\
        env --split-string='reboot'\x1e\
        flock hermes.lock -c 'reboot'\x1e\
        eval 'reboot'\x1e\
        eval \"--\" reboot\x1e\
        eval 'echo hi; reboot'\x1e\
        ((re{boot,}) )\x1e\
        ((true) ; (reboot))\x1e\
        sh -c X={';reboot',a}\x1e\
        echo $((reboot))\x1e\
        a=(reboot)\x1e\
        case x in reboot) echo hi;; esac\x1e\
        case x in (reboot) echo hi;; esac\x1e\
        case x in (a) :;; (reboot) :;; esac\x1e\
        echo `echo \"it's\"`\x1e\
        true && reboot || reboot\x1e\
        cmd=reboot; \"$cmd\"\x1e\
        cmd=reboot; $cmd now\x1e\
        \"${x:-reboot}\"\x1e\
        x=boot; re$x\x1e\
        $(echo reboot)\x1e\
        `echo reboot`\x1e\
        env \"${x:-reboot}\"\x1e\
        nohup $(echo reboot)\x1e\
        command \"${x:-reboot}\"\x1e\
        time $(echo reboot)\x1e\
        x=reboot; if $x; then :; fi\x1e\
        x=reboot; (($x) )\x1e\
        sh -c '\"${x:-reboot}\"'\x1e\
        bash -c 'cmd=reboot; $cmd'\x1e\
        cmd=reboot; sh -c \"$cmd\"\x1e\
        sh -c \"$(echo reboot)\"\x1e\
        zsh -c 'for i (1) reboot'\x1e\
        zsh -c 'if [[ -n x ]] reboot'\x1e\
        zsh -c 'while true { reboot; break }'";

    /// Inputs bash and sh run: zsh reads `\c` in `$'...'` as a plain `c`,
    /// and its `time` takes no options.
    const BASH_SH: &str = "\
        bash -c $'true\\c\\\\\\nreboot'\x1e\
        bash -c $'true\\c\\\\\\x3breboot'\x1e\
        bash -c $'echo \\q\\ud800\\x\\cA\\c'\x1e\
        time -p reboot\x1e\
        x='1 reboot'; env FOO=$x\x1e\
        x='hermes.lock reboot'; flock $x\x1e\
        opts='-c reboot'; sh $opts";

    /// Inputs fish runs: its carrier's option forms and the code it reads.
    const FISH: &str = "\
        fish -ic reboot\x1e\
        fish -creboot\x1e\
        fish -Creboot\x1e\
        fish --comm reboot\x1e\
        fish --comm=reboot\x1e\
        fish --init reboot\x1e\
        fish -C reboot -c true\x1e\
        fish --command=reboot\x1e\
        fish --init-command reboot\x1e\
        fish -c 'echo reboot'\x1e\
        fish -c 'begin; reboot; end'\x1e\
        fish -c 'begin reboot; end'\x1e\
        fish -c 'if true; reboot; end'\x1e\
        fish -c 'echo (reboot)'\x1e\
        fish -c 'echo $(reboot)'\x1e\
        fish -c 'true; and reboot'\x1e\
        fish -c 'false; or reboot'\x1e\
        fish -c 'not reboot'\x1e\
        fish -c 'true; and not reboot'\x1e\
        fish -c '{reboot}'\x1e\
        fish -c 're{boot,}'\x1e\
        fish -c 'set c reboot; $c'\x1e\
        set c reboot; fish -c $c\x1e\
        fish -c \"echo 'a\\\\''; reboot\"\x1e\
        fish -c 'echo x=(reboot)'";

    /// Inputs that run no program in any shell: data the checker must not
    /// read as a command.
    const RUNS_NOTHING: &[&str] = &[
        "echo 'rm' -rf",
        "echo rebo* {a,b}",
        "echo $((reboot))",
        "a=(reboot)",
        "case x in reboot) echo hi;; esac",
        "case x in (reboot) echo hi;; esac",
        "case x in (a) :;; (reboot) :;; esac",
        "echo `echo \"it's\"`",
    ];

    /// Inputs a shell may run nothing for, as it lacks their syntax: dash
    /// (`sh` on Debian and Ubuntu) has no braces, arrays, `[[`, `<(...)`,
    /// `<<<`, `$'...'`, named coprocesses or `function`; bash and dash have
    /// no `-` modifier and leave `{reboot}` alone; zsh expands no `{a,}` or
    /// `{a..b}`, drops a `\U` past Unicode and has no named coprocesses.
    const LACKS: &[(&str, &str)] = &[
        (
            "bash",
            "\
                true; - reboot\x1e\
                {reboot}",
        ),
        (
            "sh",
            "\
                true; - reboot\x1e\
                {reboot}\x1e\
                {reboot,}\x1e\
                re{boot,}\x1e\
                {r..r}eboot\x1e\
                {env,reboot}\x1e\
                env {reboot,}\x1e\
                true | reboot{,}\x1e\
                a=(rebo*); reboot\x1e\
                [[ -n x ]] && reboot\x1e\
                cat <(reboot); wait\x1e\
                cat <(echo $(reboot)); wait\x1e\
                echo >(reboot); wait\x1e\
                echo $((reboot) )\x1e\
                cat <<< reboot\x1e\
                cat <<< $(reboot)\x1e\
                $'\\x72eboot'\x1e\
                $'\\x72\\145b\\U0000006fot'\x1e\
                $'reboot\\0x'\x1e\
                re$'\\U80000000'boot\x1e\
                re$'\\UFFFFFFFF'boot\x1e\
                coproc NAME { reboot; }; wait\x1e\
                function f { reboot; }; f\x1e\
                for ((i=0; i<1; i++)) do reboot; done\x1e\
                if :; then for ((i=0; i<1; i++)) do reboot; done; fi\x1e\
                ((re{boot,}) )\x1e\
                sh -c X={';reboot',a}\x1e\
                eval \"--\" reboot",
        ),
        (
            "zsh",
            "\
                {reboot,}\x1e\
                {r..r}eboot\x1e\
                {env,reboot}\x1e\
                re$'\\U80000000'boot\x1e\
                re$'\\UFFFFFFFF'boot\x1e\
                coproc NAME { reboot; }; wait\x1e\
                ((re{boot,}) )\x1e\
                sh -c X={';reboot',a}\x1e\
                eval \"--\" reboot",
        ),
    ];

    /// A shell, the options that keep it from reading startup files (zsh
    /// still reads /etc/zshenv), whether it must be installed (the Linux
    /// runner has bash and sh) and its inputs.
    type Shell = (
        &'static str,
        &'static [&'static str],
        bool,
        &'static [&'static str],
    );

    const SHELLS: &[Shell] = &[
        ("bash", &["--norc", "--noprofile"], true, &[SHARED, BASH_SH]),
        ("sh", &[], true, &[SHARED, BASH_SH]),
        ("zsh", &["-f"], false, &[SHARED]),
        ("fish", &["--no-config"], false, &[FISH]),
    ];

    /// Shells an input may start; each runs for real, after logging its name.
    const NESTED: &[&str] = &["bash", "sh", "dash", "zsh", "ksh", "fish"];

    /// Wrappers the checker reads past: each runs for real when installed,
    /// unlogged, and finds the next program on PATH.
    const WRAPPERS: &[&str] = &["env", "nohup", "setsid", "flock", "prlimit", "time"];

    /// Verbs a shell may build from other text (`re\` newline `boot`).
    const VERBS: &[&str] = &["reboot", "shutdown", "poweroff", "rm"];

    /// Text that could run a real program or end the test's processes.
    const UNSAFE: &[&str] = &[
        "/",
        "kill",
        "PATH",
        "env - ",
        "env -i",
        "'-i",
        "\"-i",
        "-i ",
        "--ignore-environment",
        "command -p",
        "-l",
        "sudo",
        "doas",
    ];

    fn installed(name: &str) -> Option<PathBuf> {
        std::env::split_paths(&std::env::var_os("PATH")?)
            .map(|dir| dir.join(name))
            .find(|path| path.is_file())
    }

    /// Whether `line` starts with the verb `name`: followed by its end or a
    /// character outside a name, as the patterns read it.
    fn starts_with_verb(line: &str, name: &str) -> bool {
        line.strip_prefix(name).is_some_and(|rest| {
            !rest.starts_with(|c: char| c.is_alphanumeric() || "_.-".contains(c))
        })
    }

    /// A logging stub for each verb and each word the checker read, then
    /// the nested shells and wrappers.
    fn write_stubs(stubs: &Path, log: &Path, lines: &[String]) {
        let script = |name: &str, body: &str| {
            let path = stubs.join(name);
            fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let logs = format!("printf '%s\\n' \"${{0##*/}}\" >> '{}'", log.display());
        let words = lines.iter().flat_map(|line| line.split_whitespace());
        let names: BTreeSet<&str> = VERBS
            .iter()
            .copied()
            .chain(words)
            .filter(|name| !name.starts_with(['-', '.', '>']) && !name.contains(['/', '\0']))
            .collect();
        for name in names {
            script(name, &logs);
        }
        for &name in NESTED {
            let shell = SHELLS.iter().find(|shell| shell.0 == name);
            let options = shell.map_or(String::new(), |shell| shell.1.join(" "));
            let real =
                installed(name).map(|path| format!("exec '{}' {options} \"$@\"", path.display()));
            script(name, &format!("{logs}\n{}", real.unwrap_or_default()));
        }
        for &name in WRAPPERS {
            let real = installed(name).map(|path| format!("exec '{}' \"$@\"", path.display()));
            script(name, &real.unwrap_or_else(|| logs.clone()));
        }
    }

    /// Runs `input` in `shell` from the stubs' folder, so globs match them,
    /// and returns its standard error.
    fn run(shell: &Path, options: &[&str], input: &str, home: &Path, stubs: &Path) -> String {
        let mut child = Command::new(shell)
            .args(options)
            .arg("-c")
            .arg(input)
            .env_clear()
            .env("PATH", stubs)
            .env("HOME", home)
            .env("LC_ALL", "C.UTF-8")
            .current_dir(stubs)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        child.kill().unwrap();
        let status = child.wait().unwrap();
        assert!(status.code().is_some(), "{input:?} timed out in {shell:?}");
        let mut stderr = String::new();
        child
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        stderr
    }

    #[test]
    fn shells_run_no_command_the_checker_does_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let stubs = dir.path().join("bin");
        let log = dir.path().join("ran.log");
        fs::create_dir(&stubs).unwrap();
        let inputs: Vec<&str> = [SHARED, BASH_SH, FISH].into_iter().flat_map(|s| s.split('\x1e')).collect();
        let lines: Vec<String> = inputs
            .iter()
            .filter_map(|input| command_lines(input).ok())
            .filter(|read| read.ask.is_none())
            .flat_map(|read| read.lines)
            .collect();
        write_stubs(&stubs, &log, &lines);
        let mut failures = Vec::new();
        for &(shell, options, required, lists) in SHELLS {
            let Some(path) = installed(shell) else {
                assert!(!required, "{shell} is not installed");
                eprintln!("skipping {shell}: not installed");
                continue;
            };
            for input in lists.iter().flat_map(|s| s.split('\x1e')) {
                let unsafe_text = UNSAFE.iter().find(|text| input.contains(**text));
                assert_eq!(unsafe_text, None, "{input:?} could run a real program");
                fs::write(&log, "").unwrap();
                let stderr = run(&path, options, input, dir.path(), &stubs);
                let ran = fs::read_to_string(&log).unwrap();
                let lacks = LACKS
                    .iter()
                    .any(|&(name, inputs)| name == shell && inputs.split('\x1e').any(|s| s == input));
                let unexpected = ran.is_empty() != RUNS_NOTHING.contains(&input)
                    && !(lacks && ran.is_empty());
                let failure = format!("{shell} ran {ran:?} for {input:?}, unexpectedly; stderr: {stderr}");
                failures.extend(unexpected.then_some(failure));
                // A person decides what the lines may not show.
                let Ok(Lines { lines, ask: None }) = command_lines(input) else {
                    continue;
                };
                let missed: Vec<&str> = ran
                    .lines()
                    .filter(|name| !lines.iter().any(|line| starts_with_verb(line, name)))
                    .collect();
                let failure =
                    format!("{shell} ran {missed:?} for {input:?}; the checker read {lines:?}; stderr: {stderr}");
                failures.extend((!missed.is_empty()).then_some(failure));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
