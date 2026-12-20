//! Git Bash path reading and the tokenizer's comment and quoted-newline handling.

use std::path::PathBuf;

use super::*;

fn words(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| item.to_string()).collect()
}

#[test]
fn git_bash_paths_name_the_drive_or_the_temporary_directory() {
    let temp = std::env::temp_dir();
    assert_eq!(git_bash_path("/tmp/x.sh"), Some(temp.join("x.sh")));
    assert_eq!(git_bash_path("/tmp"), Some(temp.join("")));
    assert_eq!(
        git_bash_path("/c/Users/me/x.sh"),
        Some(PathBuf::from("C:/Users/me/x.sh"))
    );
    assert_eq!(git_bash_path("/d"), Some(PathBuf::from("D:/")));
    for other in ["/tmpx", "/cd/x", "/1/x", "/", "c/x", ""] {
        assert_eq!(git_bash_path(other), None, "{other}");
    }
}

#[test]
fn a_comment_runs_to_the_end_of_its_line() {
    assert_eq!(shlex_tokens("x #abc\ny z"), Ok(words(&["x", "y", "z"])));
    assert_eq!(shlex_tokens("x;#c\n;y"), Ok(words(&["x", ";", ";", "y"])));
}

#[test]
fn a_single_quoted_newline_is_data() {
    assert_eq!(
        command_segments("echo 'a\nb' && ls"),
        [words(&["echo", "a\nb"]), words(&["ls"])]
    );
    assert_eq!(
        command_segments("echo \"it's\nok\""),
        [words(&["echo", "it's\nok"])]
    );
}
