//! HTTPS downloads held in memory, limited in size and to GitHub's release hosts.

use std::time::Duration;

use hermes_core::AgentError;

use super::{refused, MAX_REDIRECTS};

/// A client that attaches no token, cookie or credential and follows redirects only to
/// `hosts`, over HTTPS unless `https_only` is off (tests serve plain HTTP).
pub(super) fn client(hosts: &[String], https_only: bool) -> Result<reqwest::Client, AgentError> {
    let hosts = hosts.to_vec();
    reqwest::Client::builder()
        .user_agent(format!("reformed-agent/{}", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        .timeout(Duration::from_secs(600))
        .redirect(reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() < MAX_REDIRECTS
                && allowed(&hosts, https_only, attempt.url())
            {
                attempt.follow()
            } else {
                attempt.error("redirect refused")
            }
        }))
        .build()
        .map_err(|e| AgentError::Io(e.to_string()))
}

pub(super) fn allowed(hosts: &[String], https_only: bool, url: &reqwest::Url) -> bool {
    (url.scheme() == "https" || (!https_only && url.scheme() == "http"))
        && url
            .host_str()
            .is_some_and(|host| hosts.iter().any(|allowed| allowed == host))
}

/// Reads at most `limit` bytes; any status but success refuses.
pub(super) async fn fetch(
    client: &reqwest::Client,
    url: &str,
    what: &str,
    limit: usize,
) -> Result<Vec<u8>, AgentError> {
    let mut response = client.get(url).send().await.map_err(|e| {
        if e.is_redirect() {
            refused(format!(
                "a redirect for {what} left the GitHub release hosts or went past {MAX_REDIRECTS} hops"
            ))
        } else {
            AgentError::Io(format!("could not download {what}: {e}"))
        }
    })?;
    let status = response.status();
    if !status.is_success() {
        let hint = if matches!(status.as_u16(), 403 | 429) {
            "; GitHub may be limiting requests without a sign-in, so try again later"
        } else {
            ""
        };
        return Err(refused(format!("{what} is not available ({status}){hint}")));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| AgentError::Io(format!("could not download {what}: {e}")))?
    {
        if chunk.len() > limit - body.len() {
            return Err(refused(format!("{what} is larger than {limit} bytes")));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
