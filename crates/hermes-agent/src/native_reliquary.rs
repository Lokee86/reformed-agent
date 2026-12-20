//! Reformed's native Reliquary host. Core owns storage, processing and recall policy.

pub(crate) mod capture;
mod commands;
mod direct;
mod history;
mod profile;
pub(crate) mod turn;

pub use capture::owns_gateway_session;
pub use commands::{archive, archive_tree, control, identity, status};
pub(crate) use profile::selected_at;
pub use profile::{enabled_at, enroll, Caller};

// The base64 marker in a data URL is case-insensitive and may have surrounding spaces.
fn has_inline_data(text: &str) -> bool {
    text.split(';').skip(1).any(|part| {
        part.split_once(',')
            .is_some_and(|(tag, _)| tag.trim_ascii().eq_ignore_ascii_case("base64"))
    })
}

fn safe_recall_text(text: &str) -> bool {
    !has_inline_data(text) && hermes_intelligence::redact_sensitive_text(text) == text
}

#[cfg(test)]
mod tests;
