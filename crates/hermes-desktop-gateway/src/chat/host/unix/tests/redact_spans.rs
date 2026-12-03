use super::super::redact::{redact_text_with_budget, RedactedCapture};

/// Inputs from earlier reviews, each with the secrets in it.
const REVIEWED_INPUTS: &[(&str, &[&str])] = &[
    ("api_key = \"abc123\" ok\n", &["abc123"]),
    (
        "MY_TOKEN=\"first secret second\": \"another value\"\n",
        &["first", "another value"],
    ),
    ("PASSWORD=\"mytoken12\": \"x y\"\n", &["mytoken12", "x y"]),
    (
        "auth='x \"token\": \"abc ' def ghi\"\n",
        &["abc", "def ghi"],
    ),
    (
        "https://x.example/cb?token=\"a\"&code=SECRET123 done\n",
        &["SECRET123"],
    ),
    (
        "authorization: bearer topsecret1234567890abcdef\nok\n",
        &["1234567890"],
    ),
    (
        "password = mysecret1234567890 zzz\n",
        &["mysecret1234567890"],
    ),
    ("pay with 4111 1111 1111 1111 today\n", &["4111 1111"]),
    (
        "https://user:supersecret@example.com/path\n",
        &["supersecret"],
    ),
    ("1.2.3.4,password: hunter2secret\n", &["hunter2secret"]),
    (
        concat!("{\"apiKey\": \"sk-proj-", "abc123def456ghi789jkl012\"}\n"),
        &["abc123def456"],
    ),
    ("export SECRET_TOKEN=mypassword\n", &["mypassword"]),
    (
        "password=mysecret&username=bob&token=opaqueValue\n",
        &["mysecret", "opaqueValue"],
    ),
    ("pre MY_TOKEN=\"first\nsecond\"\nok\n", &["first", "second"]),
    (
        "GET https://api.example.com/oauth/cb?code=abc123xyz789&state=ok\n",
        &["abc123xyz789"],
    ),
    (
        "postgres://admin:dbpass@db.internal:5432/app\n",
        &["dbpass"],
    ),
    (
        "Token: eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.abc123def456ghij\n",
        &["eyJzdWIi"],
    ),
    (
        "\"secret\": \"part1\\\"\npart2 QQQQ\", \"after\": 1\n",
        &["part1", "part2"],
    ),
    (
        "echo \"TOKEN=\" PASSWORD=\"hunter2 two words\"\n",
        &["hunter2", "two words"],
    ),
    (
        "echo 'TOKEN=' password='hunter2 two words'\n",
        &["hunter2", "two words"],
    ),
    (
        "GITHUB_TOKEN=\nAuthorization: Bearer abcdefghijklmnopqrstuvwx\n",
        &["ghijklmnop"],
    ),
    ("API_TOKEN=\npassword: hunter2secret\n", &["hunter2secret"]),
    ("NPM_TOKEN=\nDB_PASSWORD=hunter2\n", &["hunter2"]),
    ("password:\npassword: hunter2secret\n", &["hunter2secret"]),
    (
        "{\"log\": \"PASSWORD=\\\"hunter2 two\\\" ok\"}\n",
        &["hunter2"],
    ),
    ("{'password': 'hunter2 two'}\n", &["hunter2"]),
    (
        concat!(
            "id -----BEGIN ",
            "PRIVATE KEY-----\nKEYBODY\n-----END ",
            "PRIVATE KEY-----\nok\n"
        ),
        &["KEYBODY"],
    ),
    (
        concat!(
            "-----BEGIN ",
            "PRIVATE KEY-----\nKEYBODY password=\"x y\"\n-----END ",
            "PRIVATE KEY-----\nok\n"
        ),
        &["KEYBODY", "x y"],
    ),
    (
        concat!(
            "MY_TOKEN=\"a -----BEGIN ",
            "PRIVATE KEY-----\nKEYBODY\" more\n-----END ",
            "PRIVATE KEY-----\nok\n"
        ),
        &["KEYBODY"],
    ),
    (
        concat!(
            "MY_TOKEN=\"in\n-----BEGIN ",
            "PRIVATE KEY-----\ninner\n-----END ",
            "PRIVATE KEY-----\nendq\" MY_SECRET=\"s1\ns2\"\n"
        ),
        &["inner", "s2"],
    ),
    (
        concat!(
            "x secret = \"-----BEGIN ",
            "PRIVATE KEY-----\\n\" \\\n\"MIIEbodyone\"\n\"MIIEbodytwo\"\n"
        ),
        &["MIIEbody"],
    ),
];

fn capture<T: AsRef<[u8]>>(chunks: &[T]) -> String {
    let mut cap = RedactedCapture::new();
    for chunk in chunks {
        assert!(!cap.push(chunk.as_ref()));
    }
    cap.finish(false)
}

#[test]
fn redacted_capture_masks_a_secret_opened_inside_another_span() {
    let begin = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
    let end = ["-----END ", "PRIVATE KEY-----"].concat();
    let lines = format!("{}\n", "M".repeat(63)).repeat(520);

    // A private key with no END, opened inside a quoted value that closes later, takes the value
    // and the rest with it, as its body may run on outside the value.
    let key_in_quote = format!("id MY_TOKEN=\"a secret {begin}\n{lines}\"\n");
    assert_eq!(
        capture(&[key_in_quote.as_bytes()]),
        "id [REDACTED PRIVATE KEY]"
    );
    let small = format!("id MY_TOKEN=\"a secret {begin}\nMMMM\n\"\n");
    assert_eq!(capture(&[small.as_bytes()]), "id [REDACTED PRIVATE KEY]");
    let concatenated = format!("x secret = \"{begin}\\n\" \\\n\"MIIEbody1\"\n{begin}\nMIIEbody2\n");
    assert_eq!(
        capture(&[concatenated.as_bytes()]),
        "x [REDACTED PRIVATE KEY]"
    );

    // An unclosed quoted value inside a closed private key takes the key with it.
    let quote_in_key = format!("id {begin}\nKEYBODY password=\"x\n{lines}{end}\n");
    assert_eq!(capture(&[quote_in_key.as_bytes()]), "id \"[REDACTED]");
    let small = format!("id {begin}\nKEYBODY password=\"x\n{end}\n");
    assert_eq!(capture(&[small.as_bytes()]), "id \"[REDACTED]");
}

#[test]
fn redacted_capture_masks_keys_and_values_closed_in_later_pushes() {
    let begin = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
    let end = ["-----END ", "PRIVATE KEY-----"].concat();
    let lines = format!("{}\n", "M".repeat(63)).repeat(520);

    // An END earlier in the same quoted value does not close the key opened after it.
    let head = format!("id MY_TOKEN=\"a {end} secret {begin}\n{lines}\"\n");
    let rest = format!("{end}\nlater\n");
    assert_eq!(
        capture(&[head.as_bytes(), rest.as_bytes()]),
        "id [REDACTED PRIVATE KEY]\nlater\n"
    );

    let head = format!("{begin}\nKEYBODY password=\"x\n{lines}");
    let rest = format!("\" ok\n{end}\n\"password\": \"multi word\"\n");
    let out = capture(&[head.as_bytes(), rest.as_bytes()]);
    assert!(!out.contains("multi word"), "{out}");
    assert_eq!(out, "[REDACTED PRIVATE KEY]\n\"password\": \"***\"\n");
}

#[test]
fn redacted_capture_redacts_single_word_values_and_keys_closing_after_their_header() {
    let begin = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
    let end = ["-----END ", "PRIVATE KEY-----"].concat();

    assert_eq!(
        capture(&[b"api_key = \"abc123\" ok\n"]),
        "api_key = \"[REDACTED]\" ok\n"
    );

    let shared_dashes = format!("{begin}END PRIVATE KEY-----\nBODY\n{end}\nok\n");
    assert_eq!(
        capture(&[shared_dashes.as_bytes()]),
        "[REDACTED PRIVATE KEY]\nok\n"
    );
    let stray_begin = format!("-----BEGIN{shared_dashes}");
    assert_eq!(
        capture(&[stray_begin.as_bytes()]),
        "-----BEGIN[REDACTED PRIVATE KEY]\nok\n"
    );
}

#[test]
fn redacted_capture_redacts_a_quoted_value_inside_or_across_a_private_key_with_it() {
    let begin = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
    let end = ["-----END ", "PRIVATE KEY-----"].concat();

    let inside = format!("{begin}\nKEYBODY password=\"x y\"\n{end}\nok\n");
    assert_eq!(
        capture(&[inside.as_bytes()]),
        "[REDACTED PRIVATE KEY]\nok\n"
    );

    let across = format!("MY_TOKEN=\"a {begin}\nKEYBODY\" more\n{end}\nok\n");
    assert_eq!(
        capture(&[across.as_bytes()]),
        "[REDACTED PRIVATE KEY]\nok\n"
    );
}

#[test]
fn redacted_capture_redacts_credentials_split_across_pushes() {
    let begin = ["-----BEGIN ", "PRIVATE KEY-----"].concat();
    let end = ["-----END ", "PRIVATE KEY-----"].concat();
    let token = "s".repeat(33_000);
    let x = "x".repeat(33_000);
    let cases = [
        (
            format!("authorization: bearer {token}"),
            format!("sss{begin}\nBODY\n{end}\n"),
            "BODY",
        ),
        (
            format!("authorization: bearer {token}-----BEGI"),
            format!("N PRIVATE KEY-----\nBODY\n{end}\n"),
            "BODY",
        ),
        (
            format!("1.2.3.4,{x},password:"),
            " hunter2secret\n".to_owned(),
            "hunter2secret",
        ),
        (
            format!("1.2.3.4,{x},authorization:"),
            " bearer abcdefghijklmnopqrstuvwxyz\n".to_owned(),
            "abcdefghij",
        ),
        (
            "pay with 4111 1111 1111 ".to_owned(),
            "1111 today\n".to_owned(),
            "4111",
        ),
    ];
    for (head, rest, secret) in cases {
        let out = capture(&[head.as_bytes(), rest.as_bytes()]);
        assert!(!out.contains(secret), "{out}");
        assert!(!out.contains(&"s".repeat(20)), "{out}");
    }

    let out = capture(&[format!("authorization: bearer {token} tail").as_bytes()]);
    assert!(!out.contains(&"s".repeat(20)), "{out}");
    assert!(out.ends_with(" tail"), "{out}");
}

#[test]
fn redacted_capture_redacts_with_full_context_whatever_the_chunking() {
    // A sensitive query parameter far into a long minified JSON line, pushed in 8 KiB reads.
    let json = format!(
        "{{\"data\":\"{}\",\"url\":\"https://x.example/cb?state={}&code=SECRET123\"}}\n",
        "d".repeat(40_000),
        "s".repeat(600)
    );
    let chunks: Vec<&[u8]> = json.as_bytes().chunks(8192).collect();
    let out = capture(chunks.as_slice());
    assert!(!out.contains("SECRET123"), "{out}");

    // A quoted value beside a sensitive query parameter in the same URL.
    let out = capture(&[b"https://x.example/cb?token=\"a\"&code=SECRET123 done\n"]);
    assert!(!out.contains("SECRET123"), "{out}");

    // A secret value in the other quote type, opened inside a quoted secret value that closes
    // first, runs on to its own close.
    let out = capture(&[b"auth='x \"token\": \"abc ' def ghi\"\n"]);
    assert!(!out.contains("abc"), "{out}");
    assert!(!out.contains("def ghi"), "{out}");
}

#[test]
fn redacted_capture_drops_a_credential_cut_off_by_the_cap() {
    let cases = [
        (
            "ok\nlog key: AIzaSyA1b2c3d4e5f6g7h8i9j0klmnopqrstuv end\n",
            "ok\nlog key: AIzaSyA1b2c3",
        ),
        (
            "ok\nx MY_TOKEN=\"alpha beta gamma\" end\n",
            "ok\nx MY_TOKEN=\"alpha beta gam",
        ),
        (
            "ok\npay 4111 1111 1111 1111 today\n",
            "ok\npay 4111 1111 1111 11",
        ),
    ];
    for (line, kept) in cases {
        let mut cap = RedactedCapture::with_cap(kept.len());
        assert!(cap.push(line.as_bytes()));
        assert_eq!(cap.finish(true), "ok\n\n[output truncated]");
    }
}

#[test]
fn redacted_capture_never_closes_a_value_on_a_quote_that_opens_another() {
    assert_eq!(
        capture(&[b"echo \"TOKEN=\" PASSWORD=\"hunter2 two words\"\n"]),
        "echo \"TOKEN=\"***\"\n"
    );
    assert_eq!(
        capture(&[b"echo 'TOKEN=' password='hunter2 two words'\n"]),
        "echo 'TOKEN='***'\n"
    );
}

#[test]
fn redacted_capture_masks_escaped_and_single_quoted_secret_values() {
    let out = capture(&[b"{\"log\": \"PASSWORD=\\\"hunter2 two\\\" ok\"}\n"]);
    assert!(!out.contains("hunter2"), "{out}");
    assert!(out.starts_with("{\"log\": \"PASSWORD="), "{out}");
    assert_eq!(
        capture(&[b"{'password': 'hunter2 two'}\n"]),
        "{'password': '[REDACTED]'}\n"
    );
}

#[test]
fn redacted_capture_hides_every_secret_in_the_reviewed_inputs() {
    for &(input, secrets) in REVIEWED_INPUTS {
        let out = capture(&[input.as_bytes()]);
        for secret in secrets {
            assert!(!out.contains(secret), "{input:?} gave {out:?}");
        }
    }
}

#[test]
fn redacted_capture_keeps_an_empty_assignment_from_taking_the_next_line() {
    let cases = [
        (
            "GITHUB_TOKEN=\nAuthorization: Bearer abcdefghijklmnopqrstuvwx\n",
            "ghijklmnop",
        ),
        ("API_TOKEN=\npassword: hunter2secret\n", "hunter2secret"),
        ("NPM_TOKEN=\nDB_PASSWORD=hunter2\n", "hunter2"),
        ("password:\npassword: hunter2secret\n", "hunter2secret"),
    ];
    for (input, secret) in cases {
        let out = capture(&[input.as_bytes()]);
        assert!(!out.contains(secret), "{input:?} gave {out:?}");
    }
}

#[test]
fn redacted_capture_checks_a_repeated_line_once() {
    // With room for one distinct line, its repeats come from the cache, still redacted.
    let text =
        b"password: hunter2secret\nplain\npassword: hunter2secret\npassword: hunter2secret\n";
    assert_eq!(
        redact_text_with_budget(text, 1),
        "[REDACTED_PASSWORD]\nplain\n[REDACTED_PASSWORD]\n[REDACTED_PASSWORD]\n"
    );
}

#[test]
fn redacted_capture_withholds_the_rest_past_the_line_budget() {
    // The third distinct line passes the budget, so it and every line after it, cached or not,
    // are withheld; the whole-text pass still redacts the lines before it.
    let text = concat!(
        "a=1\nb=2\nmail me@example.com\nAPI_TOKEN=hunter2secret\na=1\n",
        "authorization:\nbearer\ntopsecret1234567890abcdef\n"
    );
    let out = redact_text_with_budget(text.as_bytes(), 2);
    assert_eq!(
        out,
        "a=1\nb=2\nmail [REDACTED_EMAIL]\n[REDACTED: rest not checked]"
    );
    assert!(!out.contains("hunter2secret"), "{out}");
    assert!(!out.contains("topsecret"), "{out}");
}

#[test]
fn a_cut_inside_a_card_or_phone_number_split_across_lines_leaves_none_of_its_digits() {
    // Their separators take a line break, so each can run over up to 4 lines.
    let cards = [
        "4111 1111 1111\n1111",
        "4111\n1111\n1111\n1111",
        "4111-1111\n1111 1111",
        "(555)\n123-4567",
    ];
    for card in cards {
        let text = format!("ok\npay {card} today\n");
        for kept in "ok\npay ".len().."ok\npay ".len() + card.len() {
            let mut cap = RedactedCapture::with_cap(kept);
            assert!(cap.push(text.as_bytes()));
            let out = cap.finish(true);
            assert_eq!(out, "ok\n\n[output truncated]", "{card:?} cut at {kept}");
        }
    }
}

#[test]
fn a_budget_cut_inside_a_card_split_across_lines_leaves_none_of_its_digits() {
    let text = "a=x\npay 4111 1111\n1111\n1111 b=2\nc=3\n";
    let out = redact_text_with_budget(text.as_bytes(), 1);
    assert_eq!(out, "a=x\n[REDACTED: rest not checked]");
}

#[test]
fn a_cut_just_after_a_card_split_across_lines_leaves_none_of_its_digits() {
    let mut cap = RedactedCapture::with_cap(24);
    assert!(cap.push(b"ok\n4111\n1111\n1111\n1111\nx\n"));
    assert_eq!(cap.finish(true), "ok\n\n[output truncated]");
    let out = redact_text_with_budget(b"a=x\n4111\n1111\n1111\n1111\nb=y\n", 1);
    assert_eq!(out, "a=x\n[REDACTED: rest not checked]");
}
