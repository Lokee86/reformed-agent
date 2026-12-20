use super::*;

#[test]
fn ha_backend_default_byte_limits_match_expected_constants() {
    assert_eq!(HA_MAX_RESPONSE_BYTES, 4_194_304);
    assert_eq!(HA_MAX_ERROR_BODY_BYTES, 4_096);
    let backend = HaRestBackend::new("http://127.0.0.1:8123".into(), "ha-fixture".into());
    assert_eq!(backend.max_response_bytes, 4_194_304);
    assert_eq!(backend.max_error_bytes, 4_096);
}
