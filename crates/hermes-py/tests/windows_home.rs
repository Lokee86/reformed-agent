#![cfg(windows)]

use hermes_py::expanduser;
use std::{env, path::PathBuf};

#[test]
fn expanduser_prefers_the_profile_and_falls_back_to_the_drive_and_home_path() {
    env::set_var("USERPROFILE", r"C:\Profiles\Fixture");
    env::set_var("HOMEDRIVE", "D:");
    env::set_var("HOMEPATH", r"\Homes\Fixture");
    assert_eq!(
        expanduser("~").unwrap(),
        PathBuf::from(r"C:\Profiles\Fixture")
    );

    env::remove_var("USERPROFILE");
    assert_eq!(
        expanduser(r"~\notes").unwrap(),
        PathBuf::from(r"D:\Homes\Fixture\notes")
    );
    assert_eq!(
        expanduser("~Fixture").unwrap(),
        PathBuf::from(r"D:\Homes\Fixture")
    );
    assert_eq!(
        expanduser(r"~Guest\notes").unwrap(),
        PathBuf::from(r"D:\Homes\Guest\notes")
    );

    env::remove_var("HOMEPATH");
    assert_eq!(
        expanduser("~").unwrap_err(),
        "Could not determine home directory."
    );
}
