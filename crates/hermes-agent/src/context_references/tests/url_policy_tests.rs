use std::net::IpAddr;
use std::str::FromStr;

use reqwest::header::{HeaderMap, HeaderValue, LOCATION};
use url::Url;

use crate::context_references::url_fetch::resolve_redirect_hop;
use crate::context_references::url_policy::{
    is_blocked_hostname, is_blocked_ip, raw_location_is_unsafe, validate_hop_url,
    validate_raw_http_url, UrlFetchError, BLOCKED_REDIRECT_MSG, BLOCKED_URL_MSG,
};
use crate::context_references::{format_url_fetch_warning, sanitize_html_to_text};

#[test]
fn ipv4_denylist_blocks_private_cloud_metadata_and_reserved_ranges() {
    let blocked = [
        "0.0.0.0",
        "10.0.0.1",
        "100.64.0.1",
        "100.100.100.200",
        "127.0.0.1",
        "168.63.129.16",
        "169.254.169.254",
        "172.16.0.1",
        "192.0.0.1",
        "192.0.2.1",
        "192.88.99.1",
        "192.168.1.1",
        "198.18.0.1",
        "198.19.255.254",
        "198.51.100.1",
        "203.0.113.1",
        "224.0.0.1",
        "240.0.0.1",
        "255.255.255.255",
    ];
    for raw in blocked {
        assert!(is_blocked_ip(&IpAddr::from_str(raw).unwrap()));
    }
    for raw in ["1.1.1.1", "8.8.8.8", "93.184.216.34"] {
        assert!(!is_blocked_ip(&IpAddr::from_str(raw).unwrap()));
    }
}

const BLOCKED_IPV6: &[&str] = &[
    "::",
    "::1",
    "::ffff:127.0.0.1",
    "::ffff:192.0.2.1",
    "::ffff:168.63.129.16",
    "::ffff:169.254.169.254",
    "::ffff:100.100.100.200",
    "::127.0.0.1",
    "::ffff:0:198.51.100.1",
    "64:ff9b::169.254.169.254",
    "64:ff9b::198.51.100.1",
    "64:ff9b:1::1",
    "2002:7f00:0001::1",
    "2002:cb00:7101::1",
    "2001:0::1",
    "2001:2::1",
    "2001:5::1",
    "2001:10::1",
    "2001:20::1",
    "2001:30::1",
    "2001:1ff::1",
    "2001:db8::1",
    "3fff::1",
    "3fff:0fff::1",
    "4000::1",
    "5f00::1",
    "fe80::1",
    "fec0::1",
    "fc00::1",
    "fd00:ec2::254",
    "fd00:ec2::23",
    "fd20:ce::254",
    "100::1",
    "ff02::1",
];

#[test]
fn ipv6_denylist_blocks_non_global_doc_reserved_and_embedded_forms() {
    for raw in BLOCKED_IPV6 {
        assert!(is_blocked_ip(&IpAddr::from_str(raw).unwrap()));
    }
    for raw in [
        "2606:2800:220:1:248:1893:25c8:1946",
        "2001:4860:4860::8888",
        "3fff:1000::1",
    ] {
        assert!(!is_blocked_ip(&IpAddr::from_str(raw).unwrap()));
    }
}

#[test]
fn metadata_and_local_hostnames_are_blocked() {
    for host in [
        "",
        ".",
        "localhost",
        "LOCALHOST.",
        "sub.localhost",
        "local",
        "printer.local.",
        "internal",
        "metadata.google.internal",
        "METADATA.GOOGLE.INTERNAL.",
        "metadata.internal",
        "instance-data.ec2.internal",
        "metadata.goog",
        "sub.metadata.goog.",
        "metadata",
        "instance-data",
    ] {
        assert!(is_blocked_hostname(host));
    }
    assert!(!is_blocked_hostname("example.com") && !is_blocked_hostname("fetch.example.test"));
}

#[test]
fn obfuscated_and_non_global_ip_literals_are_blocked() {
    for obfuscated in [
        "http://2130706433/",
        "http://0x7f000001/",
        "http://0177.0.0.1/",
        "http://127.1/",
        "http://168.63.129.16/metadata",
        "http://198.18.0.1/bench",
        "http://192.0.2.1/doc",
        "http://198.51.100.1/doc",
        "http://203.0.113.1/doc",
        "http://[2001:5::1]/ietf",
        "http://[2001:1ff::1]/ietf",
        "http://[2001:db8::1]/doc",
        "http://[3fff::1]/doc",
        "http://[5f00::1]/srv6",
        "http://[4000::1]/reserved",
        "http://[::ffff:7f00:1]/",
        "http://[fd00:ec2::254]/latest/meta-data/",
        "http://[fd00:ec2::23]/v1/credentials",
        "http://[fd20:ce::254]/computeMetadata/v1/",
        "http://metadata.google.internal/computeMetadata/v1/",
        "http://localhost:8080/",
    ] {
        assert_eq!(
            validate_hop_url(obfuscated, false),
            Err(UrlFetchError::Blocked(BLOCKED_URL_MSG))
        );
    }
    assert!(validate_hop_url("https://93.184.216.34/page", false).is_ok());
    assert!(validate_hop_url("https://[2606:2800:220:1:248:1893:25c8:1946]:443/p", false).is_ok());
}

#[test]
fn raw_url_validation_rejects_whitespace_controls_userinfo_and_bad_ports() {
    let userinfo = ["http://", "canary_u", ":", "canary_p", "@example.com/p"].concat();
    let backslash_auth = ["http://example.com\\", "@1.1.1.1/"].concat();
    let empty_userinfo = ["http://", "@example.com/"].concat();
    let invalid = [
        "",
        " https://example.com/",
        "https://example.com/ ",
        "https://example.com/\t",
        "https://example.com/\x7f",
        "ftp://example.com/file",
        "example.com/no-scheme",
        "http:/missing-slashes",
        "http:///empty-host",
        &backslash_auth,
        &empty_userinfo,
        &userinfo,
        "http://exa%6dple.com/",
        "http://exa mple.com/",
        "http://[::1/",
        "http://[]/",
        "http://[::1]junk/",
        "http://example.com]/",
        "http://:80/",
        "http://example.com:/",
        "http://example.com:0/",
        "http://example.com:080/",
        "http://example.com:+80/",
        "http://example.com:99999/",
        "http://[2606:2800:220:1:248:1893:25c8:1946]:0/",
    ];
    for raw in invalid {
        assert!(!validate_raw_http_url(raw));
    }
    assert_eq!(
        validate_hop_url("http://[zzzz]/", false),
        Err(UrlFetchError::Blocked(BLOCKED_URL_MSG))
    );
    assert!(validate_raw_http_url(
        "HTTPS://example.com:443/path?a=1#frag"
    ));
    assert!(validate_raw_http_url(
        "http://[2606:2800:220:1:248:1893:25c8:1946]/ok"
    ));
}

#[test]
fn raw_location_rejects_network_paths_and_unsafe_authorities() {
    let userinfo_loc = ["https://", "u", ":", "p", "@example.com/x"].concat();
    for bad_loc in [
        "",
        " /leading",
        "/trailing ",
        "/ctrl\r\n",
        "//evil.example.test/steal",
        "///evil.example.test/steal",
        r"\evil.example.test/steal",
        r"/\evil.example.test/steal",
        r"\/evil.example.test/steal",
        "javascript:alert(1)",
        "file:///etc/passwd",
        "http:evil.example.test",
        &userinfo_loc,
        "https://example.com:080/p",
    ] {
        assert!(raw_location_is_unsafe(bad_loc));
    }
    for ok_loc in [
        "/relative/path",
        "/path:with:colon",
        "next/page?x=1",
        "https://example.com/next",
    ] {
        assert!(!raw_location_is_unsafe(ok_loc));
    }
}

fn header_with_location(val: HeaderValue) -> HeaderMap {
    let mut map = HeaderMap::new();
    map.insert(LOCATION, val);
    map
}

#[test]
fn resolve_redirect_hop_rejects_missing_multi_downgrade_and_blocked() {
    let base = Url::parse("https://fetch.example.test/start").unwrap();
    assert_eq!(
        resolve_redirect_hop(&base, &HeaderMap::new()),
        Err(UrlFetchError::InvalidRedirect("missing Location header"))
    );
    let mut multi = HeaderMap::new();
    multi.append(LOCATION, HeaderValue::from_static("/a"));
    multi.append(LOCATION, HeaderValue::from_static("/b"));
    assert_eq!(
        resolve_redirect_hop(&base, &multi),
        Err(UrlFetchError::InvalidRedirect("multiple Location headers"))
    );
    let cases = [
        (
            HeaderValue::from_bytes(&[0xff, 0xfe]).unwrap(),
            UrlFetchError::InvalidRedirect("non-UTF-8 Location header"),
        ),
        (
            HeaderValue::from_static("//evil.example.test/p"),
            UrlFetchError::InvalidRedirect("unsafe redirect authority"),
        ),
        (
            HeaderValue::from_static("http://[zzzz]/"),
            UrlFetchError::InvalidRedirect("malformed Location header"),
        ),
        (
            HeaderValue::from_static("http://fetch.example.test/plain"),
            UrlFetchError::Blocked("redirect protocol downgrade is not allowed"),
        ),
        (
            HeaderValue::from_static("https://169.254.169.254/latest"),
            UrlFetchError::Blocked(BLOCKED_REDIRECT_MSG),
        ),
    ];
    for (val, expected) in cases {
        assert_eq!(
            resolve_redirect_hop(&base, &header_with_location(val)),
            Err(expected)
        );
    }
}

fn assert_error_redacts_canaries(err: UrlFetchError, canaries: &[&str]) {
    let disp = err.to_string();
    let dbg = format!("{err:?}");
    let warn = format_url_fetch_warning(err);
    assert!(!disp.is_empty() && !dbg.is_empty() && warn.starts_with("@url: "));
    for canary in canaries {
        assert!(!disp.contains(canary) && !dbg.contains(canary) && !warn.contains(canary));
    }
}

#[test]
fn url_fetch_error_display_debug_and_warnings_are_secret_free() {
    let base = Url::parse("https://fetch.example.test/start").unwrap();
    let user_url = [
        "https://",
        "CANARY_U",
        ":",
        "CANARY_P",
        "@fetch.example.test/x",
    ]
    .concat();
    let loc_hdr = header_with_location(HeaderValue::from_static("//evil.test/CANARY_LOC"));
    let canaries = [
        "CANARY_PATH",
        "CANARY_Q",
        "CANARY_U",
        "CANARY_P",
        "CANARY_LOC",
    ];
    for err in [
        validate_hop_url("http://127.0.0.1/CANARY_PATH?k=CANARY_Q", false).unwrap_err(),
        validate_hop_url(&user_url, false).unwrap_err(),
        resolve_redirect_hop(&base, &loc_hdr).unwrap_err(),
        UrlFetchError::TooManyRedirects,
        UrlFetchError::Timeout,
        UrlFetchError::HttpStatus(404),
        UrlFetchError::ContentLengthExceeded {
            declared: 5,
            max_bytes: 4,
        },
        UrlFetchError::BodyLimitExceeded {
            received: 5,
            max_bytes: 4,
        },
        UrlFetchError::BodySizeOverflow,
        UrlFetchError::ClientBuildFailed,
        UrlFetchError::ConnectFailed,
        UrlFetchError::BodyReadFailed,
    ] {
        assert_error_redacts_canaries(err, &canaries);
    }
    let w503 = format_url_fetch_warning(UrlFetchError::HttpStatus(503));
    assert_eq!(w503, "@url: failed to fetch URL (HTTP 503)");
}

#[test]
fn sanitize_html_preserves_custom_elements_and_document_order() {
    for (html, expected) in [
        ("<script-widget>ok</script-widget>", "ok"),
        ("<style-widget>ok</style-widget>", "ok"),
        ("<style>/* <script> */</style><p>visible</p>", "visible"),
        (
            "<script>var s = \"<style>\";</script><p>visible</p>",
            "visible",
        ),
        (
            "<script type=\"module\">x</script><style media=\"all\">y</style><p>ok</p>",
            "ok",
        ),
        ("<script/src=x>y</script><p>ok</p>", "ok"),
        (
            "<!-- <style> --><script>var s = \"</style>\"; alert(1);</script><p>ok</p>",
            "ok",
        ),
        ("<!--><p>ok</p>", "ok"),
        ("<!---><p>ok</p>", "ok"),
        ("<!-- <script> --!><p>ok</p>", "ok"),
        ("<p>kept</p><!-- trailing", "kept"),
    ] {
        assert_eq!(sanitize_html_to_text(html), expected);
    }
}

#[test]
fn sanitize_html_handles_quoted_attributes_bare_lt_unclosed_tags_and_utf8() {
    for (html, expected) in [
        ("<p title=\"<!--\">ok</p>", "ok"),
        ("<p title=\"a>b\">ok</p>", "ok"),
        ("<p title = 'a\"b>c'>ok</p>", "ok"),
        ("<a href=/it's>ok</a>", "ok"),
        ("<!DOCTYPE html><?xml version=\"1.0\"?><p>hi</p>", "hi"),
        ("1 < 2 && a <", "1 < 2 && a <"),
        ("<p>kept</p><p title=\"unclosed", "kept"),
        ("<p>kept</p><script type=\"module\"", "kept"),
        ("<script data-x=\">\">alert(1)</script><p>ok</p>", "ok"),
        (
            "<script>var s = \"</script\"; alert(1);</script><p>ok</p>",
            "ok",
        ),
        ("<p title=\"héllo>🌐\">café 🌐</p>", "café 🌐"),
    ] {
        assert_eq!(sanitize_html_to_text(html), expected);
    }
}

#[test]
fn sanitize_html_keeps_unquoted_values_literal_and_ends_bogus_comments_at_first_gt() {
    for (html, expected) in [
        ("<p data-x=a='b>ok</p>", "ok"),
        ("<p data-x=a=b c=\"d>e\">ok</p>", "ok"),
        ("<p a=x\"y>ok</p>", "ok"),
        ("<p a= \"x>y\">ok</p>", "ok"),
        ("<p a==\"b>ok</p>", "ok"),
        ("<p a=\"x\" = \"y>ok</p>", "ok"),
        ("<p a=\"x\"b=\"y>z\">ok</p>", "ok"),
        ("<p=\"y>ok</p>", "ok"),
        ("<p a b=\"c>d\">ok</p>", "ok"),
        ("<p a \"y>ok</p>", "ok"),
        ("<p a/=\"y>ok</p>", "ok"),
        ("</p=\"x>ok</p>", "ok"),
        ("<p>a</p =\"x\">ok", "a ok"),
        ("<?x a=\">ok", "ok"),
        ("<!x a='>ok", "ok"),
        ("<![CDATA[ x ]]>ok", "ok"),
        ("</ a=\">ok", "ok"),
        ("</>ok", "ok"),
        ("kept<!", "kept"),
        ("kept </", "kept"),
    ] {
        assert_eq!(sanitize_html_to_text(html), expected, "input: {html}");
    }
}
