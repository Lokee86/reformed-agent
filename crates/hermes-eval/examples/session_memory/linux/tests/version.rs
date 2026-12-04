use super::*;
use std::os::unix::fs::PermissionsExt;

#[test]
fn reads_a_long_version_output_to_the_end() {
    let dir = tempfile::tempdir().unwrap();
    let agent = dir.path().join("agent");
    // 1 MiB is well over the 64 KiB kept plus a pipe buffer, so a command whose output is
    // not read to the end blocks on its write until the run times out.
    let script = format!(
        "#!/bin/sh\n\
         [ \"$1\" = --version ] || exec env -i HOME=\"$HOME\" HERMES_HOME=\"$HERMES_HOME\" \
         PATH=\"$PATH\" '{}' {CLIENT} --exact --nocapture\n\
         echo 'mock 1.0'\n\
         exec head -c 1048576 /dev/zero\n",
        test_binary().display()
    );
    fs::write(&agent, script).unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    let report = cli(
        dir.path(),
        &format!("{MARKER}chat {{base_url}}"),
        &[
            "--sessions",
            "2",
            "--delay-ms",
            "1000",
            "--interval-ms",
            "10",
            "--timeout-ms",
            "30000",
            "--",
            agent.to_str().unwrap(),
        ],
    )
    .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(
        report["timed_out"],
        false,
        "{}",
        explain(dir.path(), &report)
    );
    assert_eq!(report["valid"], true, "{report}");
    assert_eq!(report["version"], "mock 1.0", "{report}");
}

#[test]
fn stops_a_version_command_whose_output_never_ends() {
    let dir = tempfile::tempdir().unwrap();
    let agent = dir.path().join("agent");
    // `yes` writes without end. Once the kept 64 KiB are read the pipe is dropped, so its
    // next write ends it with SIGPIPE and the run does not wait for the timeout.
    let script = format!(
        "#!/bin/sh\n\
         [ \"$1\" = --version ] || exec env -i HOME=\"$HOME\" HERMES_HOME=\"$HERMES_HOME\" \
         PATH=\"$PATH\" '{}' {CLIENT} --exact --nocapture\n\
         echo 'mock 1.0'\n\
         exec yes\n",
        test_binary().display()
    );
    fs::write(&agent, script).unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    let report = cli(
        dir.path(),
        &format!("{MARKER}chat {{base_url}}"),
        &[
            "--sessions",
            "2",
            "--delay-ms",
            "1000",
            "--interval-ms",
            "10",
            "--timeout-ms",
            "30000",
            "--",
            agent.to_str().unwrap(),
        ],
    )
    .unwrap_or_else(|error| panic!("{error:?}"));
    assert_eq!(
        report["timed_out"],
        false,
        "{}",
        explain(dir.path(), &report)
    );
    assert_eq!(report["version"], "mock 1.0", "{report}");
}
