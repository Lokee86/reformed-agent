use super::{redact_command_args, redact_display, redact_words};

#[test]
fn redact_display_masks_userinfo_and_secret_named_values() {
    assert_eq!(
        redact_display("https://user:p@ss@mcp.example.com/mcp"),
        "https://***@mcp.example.com/mcp"
    );
    assert_eq!(
        redact_display("https://tok123@mcp.example.com/mcp"),
        "https://***@mcp.example.com/mcp"
    );
    assert_eq!(
        redact_display("https://mcp.example.com/mcp?transport=sse&x-api-key=abc"),
        "https://mcp.example.com/mcp?transport=sse&x-api-key=***"
    );
    assert_eq!(redact_display("--opt=api_key=abc"), "--opt=api_key=***");
    assert_eq!(redact_display("X-Api-Key: abc"), "X-Api-Key: ***");
    assert_eq!(
        redact_display("--api-key-file=/run/key"),
        "--api-key-file=/run/key"
    );
}

#[test]
fn redact_display_keeps_addresses_and_ports_but_masks_tokens_beside_them() {
    assert_eq!(
        redact_display("http://127.0.0.1:8080/mcp?token=abc123&transport=sse"),
        "http://127.0.0.1:8080/mcp?token=***&transport=sse"
    );
    assert_eq!(
        redact_display("https://u:p@10.0.0.5/mcp"),
        "https://***@10.0.0.5/mcp"
    );
    assert_eq!(redact_display("10.1.2.3:9000"), "10.1.2.3:9000");
    assert_eq!(redact_display("--host=127.0.0.1"), "--host=127.0.0.1");
}

#[test]
fn redact_display_masks_an_address_that_may_be_part_of_a_secret() {
    // The bearer token swallows its stand-in, so the marks no longer
    // line up with the addresses.
    let out = redact_display("Authorization: Bearer 10.0.0.1 http://10.0.0.2/mcp");
    assert!(!out.contains("10.0.0.1"), "{out}");
    // A stand-in already in the text would take the swallowed address.
    let out = redact_display("\u{E000} Authorization: Bearer 10.0.0.1");
    assert!(!out.contains("10.0.0.1"), "{out}");
    assert_eq!(redact_display("API_KEY=10.0.0.1"), "API_KEY=***");
    // A rule that wants 4 or more characters still sees the stand-in.
    let out = redact_display("pwd: 10.0.0.1");
    assert!(!out.contains("10.0.0.1"), "{out}");
}

#[test]
fn redact_display_masks_a_header_or_flag_value_to_its_end() {
    for (input, shown) in [
        ("Authorization: Basic dXNlcjpwYXNz", "Authorization: ***"),
        ("Authorization : Bearer abc", "Authorization : ***"),
        ("Cookie: sid=a; csrf=b", "Cookie: ***"),
        ("--password=p#ss&x", "--password=***"),
        ("MCP_TOKEN=abc ./server", "MCP_TOKEN=***"),
        (
            "AUTHORIZATION=Bearer 0123456789abcdef0123456789abcdef",
            "AUTHORIZATION=***",
        ),
        ("Authorization=Bearer x", "Authorization=***"),
        (r#"{"notionToken":"ntn_abc123"}"#, r#"{"notionToken":***"#),
    ] {
        assert_eq!(redact_display(input), shown, "{input}");
    }
}

#[test]
fn redact_display_masks_signature_and_encoded_query_names() {
    for (input, shown) in [
        (
            "https://acct.blob.core.windows.net/mcp?sv=1&sig=abc",
            "https://acct.blob.core.windows.net/mcp?sv=1&sig=***",
        ),
        (
            "https://mcp.example.com/mcp?X-Goog-Signature=abc",
            "https://mcp.example.com/mcp?X-Goog-Signature=***",
        ),
        (
            "https://mcp.example.com/mcp?%74oken=abc",
            "https://mcp.example.com/mcp?%74oken=***",
        ),
        (
            "https://mcp.example.com/mcp?access_token[]=x",
            "https://mcp.example.com/mcp?access_token[]=***",
        ),
        (
            "https://mcp.example.com/mcp?%25252574oken=canary&%25252525%252525%2525%25%333374icket=canarySplitQzx&%FF=keep&%zz=keep",
            "https://mcp.example.com/mcp?%25252574oken=***&%25252525%252525%2525%25%333374icket=***&%FF=keep&%zz=keep",
        ),
        (
            "https://mcp.example.com/mcp?bearer=canary&pass=canary&passphrase=canary&pat=canary&cookie=canary&authorization=canary&signing_key=canary&bypass=1&compat=1&monkey=keep&hotkey=keep&api_key_file=/run/key",
            "https://mcp.example.com/mcp?bearer=***&pass=***&passphrase=***&pat=***&cookie=***&authorization=***&signing_key=***&bypass=1&compat=1&monkey=keep&hotkey=keep&api_key_file=/run/key",
        ),
    ] {
        assert_eq!(redact_display(input), shown, "{input}");
    }
    let deep =
        redact_display("https://mcp.example.com/mcp?%252525252525252574icket=canaryDeepQzx&page=2");
    assert!(!deep.contains("canaryDeepQzx"), "{deep}");
    assert!(deep.ends_with("74icket=***&page=2"), "{deep}");
    assert_eq!(redact_display("bearer=canary"), "bearer=***");
    assert_eq!(
        redact_display("--bearer-file=/run/key"),
        "--bearer-file=/run/key"
    );
}

#[test]
fn redact_display_walks_a_long_chain_of_pairs_without_recursing() {
    let chain = "a=".repeat(50_000);
    let out = redact_display(&format!("{chain}token=abc"));
    assert!(out == format!("{chain}token=***"), "chain not redacted");
}

#[test]
fn redact_words_masks_the_value_after_a_secret_flag() {
    assert_eq!(
        redact_words([
            "--token",
            "abc123",
            "--bearer",
            "canary",
            "--bearer-file",
            "/run/bearer",
            "--api-key-file",
            "/run/key",
            "-y",
        ]),
        [
            "--token",
            "***",
            "--bearer",
            "***",
            "--bearer-file",
            "/run/bearer",
            "--api-key-file",
            "/run/key",
            "-y",
        ]
    );
    assert_eq!(
        redact_words(["--token", "\"abc\"", "./server"]),
        ["--token", "***", "./server"]
    );
}

#[test]
fn redact_words_masks_a_quoted_value_split_on_spaces() {
    assert_eq!(
        redact_words("npx server --password \"two words\" -y".split_whitespace()),
        ["npx", "server", "--password", "***", "***", "-y"]
    );
    assert_eq!(
        redact_words("mcp-remote --header \"Authorization: Bearer abc\" -y".split_whitespace()),
        [
            "mcp-remote",
            "--header",
            "\"Authorization:***",
            "***",
            "***",
            "-y"
        ]
    );
}

#[test]
fn redact_command_args_keeps_quote_state_out_of_args() {
    let (cmd, args) = redact_command_args(
        &["npx", "--password", "\"unclosed"],
        &["--port".into(), "8080".into()],
    );
    assert_eq!(cmd, ["npx", "--password", "***"]);
    assert_eq!(args, ["--port", "8080"]);

    let (cmd, args) = redact_command_args(
        &["npx", "--token"],
        &["canary".into(), "--port".into(), "8080".into()],
    );
    assert_eq!(cmd, ["npx", "--token"]);
    assert_eq!(args, ["***", "--port", "8080"]);

    let (cmd, args) = redact_command_args(
        &["npx"],
        &[
            "--password".into(),
            "p\"ss".into(),
            "--port".into(),
            "8080".into(),
        ],
    );
    assert_eq!(cmd, ["npx"]);
    assert_eq!(args, ["--password", "***", "--port", "8080"]);
}
