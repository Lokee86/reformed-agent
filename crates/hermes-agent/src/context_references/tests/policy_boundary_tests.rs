//! Boundary inputs for every clause of the `@url` address policy and the HTML
//! stripper: each address sits just inside or just outside one range, or
//! matches one side of a compound condition only.

use std::net::IpAddr;
use std::str::FromStr;

use reqwest::header::{HeaderMap, HeaderValue, LOCATION};
use url::Url;

use crate::context_references::sanitize_html_to_text;
use crate::context_references::url_fetch::resolve_redirect_hop;
use crate::context_references::url_policy::{
    is_blocked_ip, raw_location_is_unsafe, validate_hop_url, validate_raw_http_url, UrlFetchError,
    BLOCKED_REDIRECT_MSG,
};

fn blocked(raw: &str) -> bool {
    is_blocked_ip(&IpAddr::from_str(raw).unwrap())
}

#[test]
fn ipv4_ranges_block_their_edges_and_nothing_beside_them() {
    for raw in [
        "100.64.0.0",
        "100.127.255.255",
        "169.254.0.0",
        "172.16.0.0",
        "172.31.255.255",
        "192.0.0.255",
        "192.0.2.255",
        "192.88.99.255",
        "192.168.255.255",
        "198.18.0.0",
        "198.19.255.255",
        "198.51.100.255",
        "203.0.113.255",
    ] {
        assert!(blocked(raw), "{raw} must be blocked");
    }
    // Each address matches only some parts of one rule: the first octet
    // alone, or the later octets without the first.
    for raw in [
        "100.63.255.255",
        "100.128.0.0",
        "8.64.1.1",
        "169.1.1.1",
        "8.254.1.1",
        "172.15.255.255",
        "172.32.0.0",
        "8.16.1.1",
        "192.1.0.1",
        "192.0.1.1",
        "192.0.3.1",
        "8.0.2.1",
        "8.8.0.1",
        "192.1.99.1",
        "192.88.1.1",
        "8.88.99.1",
        "8.8.99.1",
        "192.1.1.1",
        "8.168.1.1",
        "198.17.255.255",
        "198.20.0.0",
        "8.18.1.1",
        "198.1.100.1",
        "198.51.1.1",
        "8.51.100.1",
        "8.8.100.1",
        "203.1.113.1",
        "203.0.1.1",
        "8.0.113.1",
        "8.8.113.1",
        "168.63.129.17",
        "223.255.255.255",
    ] {
        assert!(!blocked(raw), "{raw} must be allowed");
    }
}

#[test]
fn ipv6_embedded_ipv4_and_range_edges_follow_the_ipv4_policy() {
    for raw in [
        "2002:a00:1::1",
        "2002:c0a8:101::1",
        "64:ff9b::a00:1",
        "::ffff:0:a00:1",
        "2001:1ff:ffff::1",
        "1fff:ffff::1",
        "3fff:fff:ffff::1",
    ] {
        assert!(blocked(raw), "{raw} must be blocked");
    }
    // 6to4, NAT64 and IPv4-translated forms of 8.8.8.8 are public, as are the
    // global unicast addresses just past each reserved IPv6 range.
    for raw in [
        "2002:808:808::1",
        "64:ff9b::808:808",
        "::ffff:0:808:808",
        "2001:200::1",
        "2001:db7::1",
        "2001:db9::1",
        "3fff:1000::1",
        "2000::1",
    ] {
        assert!(!blocked(raw), "{raw} must be allowed");
    }
}

#[test]
fn raw_url_rejects_c1_controls_and_location_needs_a_real_scheme() {
    for raw in ["https://example.com/\u{85}", "https://example.com/\u{9f}x"] {
        assert!(!validate_raw_http_url(raw));
    }
    // A prefix that cannot be a scheme leaves a relative reference, which is
    // resolved against the current URL and checked again afterwards.
    for loc in ["1abc:foo", "a_b:foo", ":foo", "./x:y"] {
        assert!(!raw_location_is_unsafe(loc), "{loc} is a relative path");
    }
}

fn hop(current: &str, loc: &str) -> Result<Url, UrlFetchError> {
    let mut headers = HeaderMap::new();
    headers.insert(LOCATION, HeaderValue::from_str(loc).unwrap());
    resolve_redirect_hop(&Url::parse(current).unwrap(), &headers)
}

#[test]
fn relative_location_with_a_colon_resolves_against_the_hop_then_is_validated() {
    for (loc, expected) in [
        ("1abc:foo", "https://example.com/dir/1abc:foo"),
        ("a_b:foo", "https://example.com/dir/a_b:foo"),
        (":foo", "https://example.com/dir/:foo"),
        ("./x:y", "https://example.com/dir/x:y"),
    ] {
        let next = hop("https://example.com/dir/page", loc).unwrap();
        assert_eq!(next.as_str(), expected, "Location: {loc}");
        // The fetch loop requests `next` directly; it must pass the hop policy.
        assert_eq!(validate_hop_url(next.as_str(), true), Ok(next));
        // The same reference from a blocked host keeps that host and is refused.
        assert_eq!(
            hop("http://127.0.0.1/dir/page", loc),
            Err(UrlFetchError::Blocked(BLOCKED_REDIRECT_MSG)),
            "Location: {loc}"
        );
    }
}

#[test]
fn sanitize_html_handles_comments_raw_text_and_attribute_edges() {
    for (html, expected) in [
        ("text<!-- c -->ok", "text ok"),
        ("ab<!-->ok", "ab ok"),
        ("ab<!--->ok", "ab ok"),
        ("ab<!-- x --!>ok", "ab ok"),
        ("kept<script", "kept"),
        ("kept<style", "kept"),
        ("<script>x</script", ""),
        ("a<script>x</script>b", "a b"),
        ("a<style>x</STYLE >b", "a b"),
        ("<p a=bcd=\"x>y\">ok</p>", "y\">ok"),
        ("<p a  =\"x>y\">ok</p>", "ok"),
        ("<p><b>x</b></p>", "x"),
        ("a<?x>b<!y>c</ z>d", "a b c d"),
    ] {
        assert_eq!(sanitize_html_to_text(html), expected, "input: {html}");
    }
}
