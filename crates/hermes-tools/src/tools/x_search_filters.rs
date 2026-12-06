//! `x_search` filter checks, run before any request because xAI accepts
//! malformed dates silently and bills the call.

use super::*;

/// Trimmed handles without their leading `@`, blanks dropped. Stricter than
/// upstream: each must be an X username (1 to 15 letters, digits or `_`).
fn handles(params: &Value, field: &str) -> Result<Vec<String>, ToolError> {
    let items = match params.get(field) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(items)) => items,
        Some(_) => return Err(invalid(format!("{field} must be a list of X handles"))),
    };
    let mut handles = Vec::new();
    for item in items {
        let handle = item
            .as_str()
            .ok_or_else(|| invalid(format!("{field} must be a list of X handles")))?
            .trim()
            .trim_start_matches('@');
        if handle.is_empty() {
            continue;
        }
        if handle.len() > 15
            || !handle
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_')
        {
            return Err(invalid(format!(
                "{field}: {:?} is not a valid X handle",
                clean(handle)
            )));
        }
        handles.push(handle.to_string());
    }
    if handles.len() > MAX_HANDLES {
        return Err(invalid(format!(
            "{field} supports at most {MAX_HANDLES} handles"
        )));
    }
    Ok(handles)
}

/// A trimmed `YYYY-MM-DD` date, or `None` when blank. Stricter than upstream,
/// which also accepts unpadded months and days.
fn date(params: &Value, field: &str) -> Result<Option<(String, jiff::civil::Date)>, ToolError> {
    let raw = match params.get(field) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(text)) => text.trim(),
        Some(other) => return Err(invalid(format!("{field} must be YYYY-MM-DD (got {other})"))),
    };
    if raw.is_empty() {
        return Ok(None);
    }
    let shaped = raw.len() == 10
        && raw.bytes().enumerate().all(|(i, b)| {
            if i == 4 || i == 7 {
                b == b'-'
            } else {
                b.is_ascii_digit()
            }
        });
    match raw.parse::<jiff::civil::Date>() {
        Ok(parsed) if shaped => Ok(Some((raw.to_string(), parsed))),
        _ => Err(invalid(format!(
            "{field} must be YYYY-MM-DD (got {:?})",
            clean(raw)
        ))),
    }
}

/// The `x_search` tool definition and the names of the narrowing filters in it.
pub(super) fn x_search_tool_def(params: &Value) -> Result<(Value, Vec<&'static str>), ToolError> {
    let allowed = handles(params, "allowed_x_handles")?;
    let excluded = handles(params, "excluded_x_handles")?;
    if !allowed.is_empty() && !excluded.is_empty() {
        return Err(invalid(
            "allowed_x_handles and excluded_x_handles cannot be used together",
        ));
    }
    let from = date(params, "from_date")?;
    let to = date(params, "to_date")?;
    if let (Some((_, from)), Some((_, to))) = (&from, &to) {
        if from > to {
            return Err(invalid(format!(
                "from_date ({from}) must be on or before to_date ({to})"
            )));
        }
    }
    let today = jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date();
    if let Some((_, from)) = &from {
        if *from > today {
            return Err(invalid(format!(
                "from_date ({from}) is in the future; X Search only indexes past posts \
                 (today UTC is {today})"
            )));
        }
    }

    let mut tool = json!({"type": "x_search"});
    let mut active = Vec::new();
    for (key, value) in [
        (
            "allowed_x_handles",
            (!allowed.is_empty()).then(|| json!(allowed)),
        ),
        (
            "excluded_x_handles",
            (!excluded.is_empty()).then(|| json!(excluded)),
        ),
        ("from_date", from.map(|(raw, _)| json!(raw))),
        ("to_date", to.map(|(raw, _)| json!(raw))),
    ] {
        if let Some(value) = value {
            tool[key] = value;
            active.push(key);
        }
    }
    for key in ["enable_image_understanding", "enable_video_understanding"] {
        if params.get(key).and_then(Value::as_bool) == Some(true) {
            tool[key] = json!(true);
        }
    }
    Ok((tool, active))
}
