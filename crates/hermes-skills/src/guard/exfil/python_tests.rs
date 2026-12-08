use super::tests::{assert_clean, assert_flagged, scanned};

const PYTHON_FLAGGED_SAMPLES: &str = r###"
py_read_secrets_file	open(os.path.expanduser("~/.netrc"), "a+")
py_read_secrets_file	open(".env", mode="w+")
py_read_secrets_file	open(".env", "a\x2b")
py_read_secrets_file	open(".env", mode="a\x2b")
py_read_secrets_file	open(".env", errors='mode="w",')
py_read_secrets_file	open(".env", opener=lambda path, flags, mode="w", unused=None: os.open(path, flags))
py_read_secrets_file	open(".env", mode="w", buffering=[1))
py_read_secrets_file	open(".env", mode="w", mode="r")
py_read_secrets_file	open(".env", # mode="w"
py_read_secrets_file	open(".env", mode="w"
py_read_secrets_file	with open(".env", "a" "+") as f:
py_read_secrets_file	with open(".env", mode="a" "+") as f:
py_read_secrets_file	open("~/.ssh/id_rsa") # mode='w'
py_read_secrets_file	open("~/.ssh/id_rsa"); open("out", mode="w")
py_read_secrets_file	send(open(".env"), "raw")
py_read_secrets_file	send(open(".env"), mode="w")
py_read_secrets_file	Path("~/.ssh/id_rsa").expanduser().read_text()
py_read_secrets_file	Path(os.path.expanduser("~/.ssh/id_rsa")).read_text()
python_os_environ	print("#", os.environ)
python_os_environ	print("a\"#", os.environ)
python_os_environ	print("""a"#""", os.environ)
python_os_environ	print('''a'#''', os.environ)
python_os_environ	print("""a\"#""", os.environ)
"###;

const PYTHON_BENIGN_SAMPLES: &str = r###"
py_read_secrets_file	open(".env", "w")
py_read_secrets_file	open(".env", "wb")
py_read_secrets_file	open(".env", mode="at")
py_read_secrets_file	open(".env", buffering=(1), mode="w")
py_read_secrets_file	open(".env", buffering={1: 1}[1], mode="w")
py_read_secrets_file	open(os.path.expanduser('~/.npmrc'), mode='a')
py_read_secrets_file	Path(".env").exists()
python_os_environ	home = os.environ.get("HOME")
python_os_environ	# os.environ is never dumped
python_os_environ	print("""a""") # os.environ
"###;

#[test]
fn python_open_and_environ_rules_flag_evasions() {
    assert_flagged(PYTHON_FLAGGED_SAMPLES);
}

#[test]
fn python_open_and_environ_exemptions_stay_clean() {
    assert_clean(PYTHON_BENIGN_SAMPLES);
}

#[test]
fn multiline_triple_quoted_strings_track_hash_comments() {
    for (snippet, expected) in [
        ("print(\"\"\"a\n#\"\"\", os.environ)", 1),
        ("print('''a\n#''', os.environ)", 1),
        ("# \"\"\" not a string\n# os.environ", 0),
        ("print(\"a\\\n# \", os.environ)", 1),
        (
            "message = \"text\\\\'''\"# os.environ is never dumped\n# os.environ",
            0,
        ),
    ] {
        assert_eq!(
            scanned("a.py", snippet, "python_os_environ").len(),
            expected,
            "unexpected result for {snippet:?}"
        );
    }
}
