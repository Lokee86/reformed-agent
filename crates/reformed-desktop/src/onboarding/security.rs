//! Zeroization-aware credential buffer, custom masked secret input widget (no egui
//! `TextEdit`/`Undoer` plaintext copies), and WHATWG URL policy validators.

use std::net::Ipv4Addr;

use eframe::egui::{self, Event, Key, Sense, Stroke, Ui};
use zeroize::{Zeroize as _, Zeroizing};

/// Zeroization-aware credential buffer that explicitly zeroizes the previous
/// backing allocation on every insert, pop, replacement, or clear.
#[derive(Default)]
pub(crate) struct ZeroizingTextBuffer(Zeroizing<String>);

impl ZeroizingTextBuffer {
    pub(crate) fn new() -> Self {
        Self(Zeroizing::new(String::new()))
    }

    pub(crate) fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub(crate) fn char_count(&self) -> usize {
        self.0.chars().count()
    }

    pub(crate) fn clear_zeroized(&mut self) {
        self.0.as_mut().zeroize();
        self.0.clear();
    }

    pub(crate) fn replace_zeroized(&mut self, value: &str) {
        let mut next = Zeroizing::new(String::with_capacity(value.len()));
        next.push_str(value);
        self.clear_zeroized();
        self.0 = next;
    }

    pub(crate) fn push_str_zeroized(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let mut next = Zeroizing::new(String::with_capacity(self.0.len() + text.len()));
        next.push_str(self.0.as_str());
        next.push_str(text);
        self.clear_zeroized();
        self.0 = next;
    }

    pub(crate) fn pop_char_zeroized(&mut self) -> bool {
        let Some((last_idx, _)) = self.0.char_indices().next_back() else {
            return false;
        };
        let mut next = Zeroizing::new(String::with_capacity(last_idx));
        next.push_str(&self.0[..last_idx]);
        self.clear_zeroized();
        self.0 = next;
        true
    }
}

/// Focusable masked secret input widget that writes directly into [`ZeroizingTextBuffer`]
/// without using `egui::TextEdit` or its non-zeroizing `Undoer` history.
pub(crate) fn masked_secret_input(
    ui: &mut Ui,
    label: &str,
    secret: &mut ZeroizingTextBuffer,
) -> bool {
    let desired = egui::vec2(ui.available_width().clamp(160.0, 320.0), 26.0);
    let (rect, response) = ui.allocate_exact_size(desired, Sense::click());
    if response.clicked() {
        response.request_focus();
    }
    ui.ctx().accesskit_node_builder(response.id, |builder| {
        builder.set_role(egui::accesskit::Role::PasswordInput);
        builder.set_label(label);
    });

    let mut changed = false;
    if response.has_focus() {
        let mut appended = Zeroizing::new(String::new());
        let mut backspaces = 0usize;
        ui.input(|input| {
            for event in &input.events {
                match event {
                    Event::Text(text) | Event::Paste(text) => appended.push_str(text),
                    Event::Key {
                        key: Key::Backspace,
                        pressed: true,
                        ..
                    } => backspaces += 1,
                    _ => {}
                }
            }
        });
        for _ in 0..backspaces {
            if secret.pop_char_zeroized() {
                changed = true;
            }
        }
        if !appended.is_empty() {
            secret.push_str_zeroized(appended.as_str());
            changed = true;
        }
    }

    let visuals = ui.style().interact(&response);
    let border = if response.has_focus() {
        Stroke::new(1.5, ui.visuals().selection.stroke.color)
    } else {
        visuals.bg_stroke
    };
    ui.painter().rect(
        rect,
        4.0,
        ui.visuals().extreme_bg_color,
        border,
        egui::StrokeKind::Inside,
    );
    let masked: String = std::iter::repeat_n('•', secret.char_count()).collect();
    ui.painter().text(
        rect.left_center() + egui::vec2(6.0, 0.0),
        egui::Align2::LEFT_CENTER,
        masked,
        egui::TextStyle::Body.resolve(ui.style()),
        ui.visuals().text_color(),
    );
    changed
}

/// Strict loopback HTTP(S) URL check (`localhost`, canonical `127.0.0.0/8`, or `[::1]`).
pub fn is_strict_loopback_http_url(raw: &str) -> bool {
    canonicalize_endpoint_url(raw, true).is_some()
}

/// Validates an HTTP(S) endpoint URL across the entire string (rejecting backslashes,
/// whitespace, ASCII control chars, userinfo, and percent-encoded authority tricks) and
/// returns its canonical WHATWG string representation.
pub(crate) fn canonicalize_endpoint_url(raw: &str, require_loopback: bool) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || c == '\\')
    {
        return None;
    }
    let after_scheme = trimmed
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("http://"))
        .map(|_| &trimmed[7..])
        .or_else(|| {
            trimmed
                .get(..8)
                .filter(|p| p.eq_ignore_ascii_case("https://"))
                .map(|_| &trimmed[8..])
        })?;

    let raw_authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if raw_authority.is_empty()
        || raw_authority.ends_with(':')
        || raw_authority.contains('@')
        || raw_authority.contains('%')
    {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    let host = parsed.host()?;
    if require_loopback {
        let is_loopback = match host {
            url::Host::Domain(dom) => {
                dom.eq_ignore_ascii_case("localhost")
                    && raw_host_without_port(raw_authority).eq_ignore_ascii_case("localhost")
            }
            url::Host::Ipv4(ip) => {
                let raw_host = raw_host_without_port(raw_authority);
                ip.is_loopback()
                    && raw_host
                        .parse::<Ipv4Addr>()
                        .is_ok_and(|raw_ip| raw_ip == ip && raw_host == ip.to_string())
            }
            url::Host::Ipv6(ip) => ip.is_loopback(),
        };
        if !is_loopback {
            return None;
        }
    }
    Some(parsed.as_str().to_string())
}

fn raw_host_without_port(authority: &str) -> &str {
    match authority.split_once(':') {
        Some((h, _)) => h,
        None => authority,
    }
}

#[cfg(test)]
mod tests {
    use super::{is_strict_loopback_http_url, ZeroizingTextBuffer};

    #[test]
    fn zeroizing_buffer_handles_empty_ops_and_loopback_without_port() {
        let mut buf = ZeroizingTextBuffer::default();
        buf.push_str_zeroized("");
        assert!(!buf.pop_char_zeroized());
        assert!(is_strict_loopback_http_url("http://localhost/v1"));
    }
}
