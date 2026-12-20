//! Same-origin HTTP redirect enforcement for provider clients.
//!
//! Prevents credential headers (`Authorization`, `ChatGPT-Account-ID`, `x-api-key`,
//! `x-amz-security-token`, custom `extra_headers`) and request bodies from crossing
//! origins on HTTP redirects.

pub(crate) const CROSS_ORIGIN_REDIRECT_ERR_PREFIX: &str = "Refused cross-origin redirect";
pub(crate) const CROSS_ORIGIN_REDIRECT_ERR_LOWER: &str = "refused cross-origin redirect";

pub(crate) fn same_origin(first: &reqwest::Url, next: &reqwest::Url) -> bool {
    first.host().is_some()
        && first.scheme() == next.scheme()
        && first.host() == next.host()
        && first.port_or_known_default() == next.port_or_known_default()
}

pub(crate) fn format_origin(url: &reqwest::Url) -> String {
    let host = url.host_str().unwrap_or("<no-host>");
    match url.port_or_known_default() {
        Some(port) => format!("{}://{host}:{port}", url.scheme()),
        None => format!("{}://{host}", url.scheme()),
    }
}

pub(crate) fn validate_redirect_target(
    previous: &[reqwest::Url],
    next: &reqwest::Url,
) -> Result<(), String> {
    let Some(first) = previous.first() else {
        return Err(format!(
            "{CROSS_ORIGIN_REDIRECT_ERR_PREFIX}: missing initial origin for target {}",
            format_origin(next)
        ));
    };
    if same_origin(first, next) {
        Ok(())
    } else {
        Err(format!(
            "{CROSS_ORIGIN_REDIRECT_ERR_PREFIX} from {} to {}",
            format_origin(first),
            format_origin(next)
        ))
    }
}

pub(crate) fn same_origin_redirect_policy() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        match validate_redirect_target(attempt.previous(), attempt.url()) {
            Ok(()) => reqwest::redirect::Policy::default().redirect(attempt),
            Err(message) => attempt.error(message),
        }
    })
}

pub(crate) fn format_reqwest_error(err: &reqwest::Error) -> String {
    let mut source = std::error::Error::source(err);
    while let Some(cause) = source {
        let detail = cause.to_string();
        if detail.starts_with(CROSS_ORIGIN_REDIRECT_ERR_PREFIX) {
            return detail;
        }
        source = cause.source();
    }
    err.to_string()
}
