//! The body of a batched `POST /api/webapp/socket-ticket` (upstream
//! hermes_cli/web_session_sockets.py `parse_socket_ticket_batch`): a reconnect burst asks for
//! every socket ticket it needs in one round trip. Each ticket is still minted and spent alone.

use axum::http::StatusCode;
use serde_json::Value;

/// Most tickets one request mints (upstream `MAX_BATCH_TICKETS`).
pub const MAX_BATCH_TICKETS: usize = 64;
/// Largest batch body read (upstream `MAX_BATCH_TICKET_BODY_BYTES`).
pub const MAX_BATCH_BODY: usize = 8 * 1024;

/// A refusal: its status and the `detail` it answers with.
type Refused = (StatusCode, String);

/// The sockets `raw` asks for, in order; None for an empty body (the single-ticket query form).
/// Takes `{"sockets": [name, ...]}` or `{"socket": name, "count": n}`, where an absent or empty
/// `socket` is `default_socket`. `count` is refused before a list of that size is built.
pub fn batch_names(raw: &[u8], default_socket: &str) -> Result<Option<Vec<String>>, Refused> {
    if raw.is_empty() {
        return Ok(None);
    }
    let bad = |text: &str| (StatusCode::BAD_REQUEST, text.to_owned());
    let too_many = || {
        (
            StatusCode::TOO_MANY_REQUESTS,
            format!("at most {MAX_BATCH_TICKETS} tickets per request"),
        )
    };
    let body: Value =
        serde_json::from_slice(raw).map_err(|_| bad("Batch ticket body is not JSON"))?;
    let Value::Object(body) = body else {
        return Err(bad("Batch ticket body must be an object"));
    };
    let present = |key: &str| body.get(key).filter(|v| !v.is_null());
    let names = present("sockets");
    if let Some(count) = present("count") {
        if names.is_some() {
            return Err(bad(
                "Batch ticket takes {sockets: [...]} or {socket, count}, not both",
            ));
        }
        let count = count
            .as_u64()
            .filter(|&n| n >= 1)
            .ok_or_else(|| bad("count must be a positive integer"))?;
        if count > MAX_BATCH_TICKETS as u64 {
            return Err(too_many());
        }
        let socket = match body.get("socket") {
            Some(Value::String(s)) if !s.is_empty() => s.as_str(),
            None | Some(Value::Null | Value::String(_)) => default_socket,
            Some(_) => "",
        };
        if socket.is_empty() {
            return Err(bad("Unknown socket"));
        }
        return Ok(Some(vec![socket.to_owned(); count as usize]));
    }
    let names = match names {
        Some(Value::Array(names)) if !names.is_empty() => names,
        _ => {
            return Err(bad(
                "Batch ticket needs {sockets: [...]} or {socket, count}",
            ))
        }
    };
    if names.len() > MAX_BATCH_TICKETS {
        return Err(too_many());
    }
    names
        .iter()
        .map(|name| name.as_str().filter(|s| !s.is_empty()).map(str::to_owned))
        .collect::<Option<Vec<_>>>()
        .map(Some)
        .ok_or_else(|| bad("Unknown socket"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(raw: &str, default_socket: &str) -> Refused {
        batch_names(raw.as_bytes(), default_socket).unwrap_err()
    }

    #[test]
    fn a_batch_names_its_sockets_in_order_and_an_empty_body_is_the_single_form() {
        assert_eq!(batch_names(b"", "gateway").unwrap(), None);
        let names = |raw: &str, default_socket| {
            batch_names(raw.as_bytes(), default_socket)
                .unwrap()
                .unwrap()
        };
        assert_eq!(
            names(r#"{"sockets": ["gateway", "relay"]}"#, ""),
            ["gateway", "relay"]
        );
        assert_eq!(
            names(r#"{"socket": "gateway", "count": 2}"#, ""),
            ["gateway", "gateway"]
        );
        // An absent, null or empty `socket` falls back to the query's.
        for raw in [
            r#"{"count": 1}"#,
            r#"{"socket": null, "count": 1}"#,
            r#"{"socket": "", "count": 1, "sockets": null}"#,
        ] {
            assert_eq!(names(raw, "gateway"), ["gateway"], "{raw}");
        }
        let full = format!(r#"{{"sockets": {:?}}}"#, ["gateway"; MAX_BATCH_TICKETS]);
        assert_eq!(names(&full, "").len(), MAX_BATCH_TICKETS);
    }

    #[test]
    fn a_malformed_or_oversized_batch_is_refused_before_any_list_is_built() {
        let bad = StatusCode::BAD_REQUEST;
        for (raw, status, text) in [
            ("{", bad, "Batch ticket body is not JSON"),
            ("[]", bad, "Batch ticket body must be an object"),
            (
                r#"{"sockets": ["gateway"], "count": 1}"#,
                bad,
                "Batch ticket takes {sockets: [...]} or {socket, count}, not both",
            ),
            (r#"{"count": 0}"#, bad, "count must be a positive integer"),
            (r#"{"count": -1}"#, bad, "count must be a positive integer"),
            (r#"{"count": 1.5}"#, bad, "count must be a positive integer"),
            (
                r#"{"count": true}"#,
                bad,
                "count must be a positive integer",
            ),
            (
                r#"{"count": 18446744073709551615}"#,
                StatusCode::TOO_MANY_REQUESTS,
                "at most 64 tickets per request",
            ),
            (r#"{"count": 1}"#, bad, "Unknown socket"),
            (r#"{"socket": 7, "count": 1}"#, bad, "Unknown socket"),
            (
                "{}",
                bad,
                "Batch ticket needs {sockets: [...]} or {socket, count}",
            ),
            (
                r#"{"sockets": []}"#,
                bad,
                "Batch ticket needs {sockets: [...]} or {socket, count}",
            ),
            (r#"{"sockets": ["gateway", ""]}"#, bad, "Unknown socket"),
            (r#"{"sockets": ["gateway", 1]}"#, bad, "Unknown socket"),
        ] {
            assert_eq!(refused(raw, ""), (status, text.to_owned()), "{raw}");
        }
        let over = format!(r#"{{"sockets": {:?}}}"#, ["gateway"; MAX_BATCH_TICKETS + 1]);
        assert_eq!(refused(&over, "").0, StatusCode::TOO_MANY_REQUESTS);
    }
}
