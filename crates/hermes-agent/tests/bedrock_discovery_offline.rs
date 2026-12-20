#[tokio::test]
async fn discover_bedrock_model_ids_returns_empty_without_credentials() {
    let dir = tempfile::tempdir().expect("tempdir");
    let missing_file = dir.path().join("missing-aws-file");
    for key in [
        "AWS_BEARER_TOKEN_BEDROCK",
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "AWS_PROFILE",
    ] {
        std::env::remove_var(key);
    }
    std::env::set_var("AWS_SHARED_CREDENTIALS_FILE", &missing_file);
    std::env::set_var("AWS_CONFIG_FILE", &missing_file);
    std::env::set_var("HOME", dir.path());
    std::env::set_var("USERPROFILE", dir.path());

    let ids = hermes_agent::bedrock::discover_bedrock_model_ids("").await;
    assert!(ids.is_empty());
}
