//! An install from before the rename keeps its home `~/.hermes-agent-ultra`: the
//! server uses it on every start and never creates the new home.

use std::process::Command;

#[test]
fn server_uses_the_earlier_home_and_never_creates_the_new_one() {
    let user = tempfile::tempdir().unwrap();
    let earlier = user.path().join(".hermes-agent-ultra");
    std::fs::create_dir(&earlier).unwrap();
    std::fs::write(earlier.join("config.yaml"), "model:\n  default: m\n").unwrap();
    for _start in 0..2 {
        // An unusable address stops the server once its home and configuration are chosen.
        let output = Command::new(env!("CARGO_BIN_EXE_hermes-http"))
            .env("HOME", user.path())
            .env("USERPROFILE", user.path())
            .env_remove("HERMES_HOME")
            .env_remove("REFORMED_AGENT_HOME")
            .env_remove("HERMES_AGENT_ULTRA_HOME")
            .env("HERMES_HTTP_ADDR", "not an address")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains("Using your existing home"), "{stderr}");
        assert!(!user.path().join(".reformed-agent").exists(), "{stderr}");
    }
}
