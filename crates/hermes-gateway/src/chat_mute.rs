//! Per-chat mute store behind the gateway's `/mute` toggle.
//!
//! While a chat is muted the gateway drops ordinary messages there before any
//! session or agent work: no turn, no tokens, no reply. Slash commands always
//! get through, so a second `/mute` lifts it. State lives in
//! `<HERMES_HOME>/.chat_mutes.json`, so a mute survives a restart. Each chat key
//! (`<platform>:<chat_id>`) holds its recent `[start, end]` intervals in Unix
//! seconds, where a null end is indefinite. Reads never fail: a missing,
//! unreadable or corrupt store reads as nothing muted, so a broken file can
//! never silence every chat. The next `/mute` logs a warning and replaces it.

use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

const STORE_FILE: &str = ".chat_mutes.json";
/// How long a closed interval is kept after it ends.
const CLOSED_RETENTION_SECS: f64 = 600.0;

const UNMUTED: &str = "🔊 Unmuted: I'm listening to this chat again.";
const USAGE: &str = "Usage: `/mute [duration]`, for example `/mute`, `/mute 30m` or `/mute 2h`.";
const MUTED: &str =
    "🔇 Muted. I'll ignore messages in this chat until you send `/mute` again; slash commands still work.";

/// `[start, end]`; `None` ends never.
type Interval = (f64, Option<f64>);

/// The store key for a chat.
pub fn chat_key(platform: &str, chat_id: &str) -> String {
    format!("{platform}:{chat_id}")
}

fn store_path(home: &Path) -> PathBuf {
    home.join(STORE_FILE)
}

/// The store; `None` when one exists but cannot be read as a JSON object.
fn read(home: &Path) -> Option<Map<String, Value>> {
    match std::fs::read_to_string(store_path(home)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(Map::new()),
        result => match result
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
        {
            Some(Value::Object(store)) => Some(store),
            _ => None,
        },
    }
}

fn load(home: &Path) -> Map<String, Value> {
    read(home).unwrap_or_default()
}

/// The entry's intervals. A row other than a numeric start and a numeric or
/// null end is skipped, so a malformed row mutes nothing.
fn intervals(entry: Option<&Value>) -> Vec<Interval> {
    entry
        .and_then(|entry| entry.get("intervals"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| match row.as_array().map(Vec::as_slice) {
            Some([start, end]) => {
                let end = if end.is_null() {
                    None
                } else {
                    Some(end.as_f64()?)
                };
                Some((start.as_f64()?, end))
            }
            _ => None,
        })
        .collect()
}

fn end(interval: &Interval) -> f64 {
    interval.1.unwrap_or(f64::INFINITY)
}

fn is_live(interval: &Interval, at: f64) -> bool {
    interval.0 <= at && at < end(interval)
}

/// Ends at `at` every interval still open then, so at most one is ever live,
/// even after the clock steps back. True when one was live at `at`.
fn close_open(rows: &mut [Interval], at: f64) -> bool {
    let mut was_live = false;
    for interval in rows.iter_mut().filter(|interval| end(interval) > at) {
        was_live |= is_live(interval, at);
        interval.1 = Some(at);
    }
    was_live
}

/// True when the chat under `key` was muted at `at`.
pub fn is_muted(home: &Path, key: &str, at: f64) -> bool {
    intervals(load(home).get(key))
        .iter()
        .any(|interval| is_live(interval, at))
}

/// Saves `rows` for `key`, dropping every interval that closed more than the
/// retention period before `now` and every chat left without one.
fn write(home: &Path, key: &str, rows: Vec<Interval>, now: f64) -> std::io::Result<()> {
    let path = store_path(home);
    let old = read(home).unwrap_or_else(|| {
        tracing::warn!(path = %path.display(), "Unreadable chat mute store replaced");
        Map::new()
    });
    let mut store = Map::new();
    let others = old
        .into_iter()
        .filter(|(name, _)| name != key)
        .map(|(name, entry)| (name, intervals(Some(&entry))));
    for (name, rows) in others.chain([(key.to_owned(), rows)]) {
        let kept: Vec<Value> = rows
            .iter()
            .filter(|interval| end(interval) > now - CLOSED_RETENTION_SECS)
            .map(|(start, end)| json!([start, end]))
            .collect();
        if !kept.is_empty() {
            store.insert(name, json!({ "intervals": kept }));
        }
    }
    hermes_config::atomic_json_write_pretty(&path, &Value::Object(store))
        .map_err(std::io::Error::other)
}

/// Mutes `key` from `at`, indefinitely or for `seconds`, ending any mute still
/// open, so a new duration replaces the current end. Returns the new end.
pub fn set_mute(
    home: &Path,
    key: &str,
    seconds: Option<f64>,
    at: f64,
) -> std::io::Result<Option<f64>> {
    let until = seconds.map(|seconds| at + seconds);
    let mut rows = intervals(load(home).get(key));
    close_open(&mut rows, at);
    rows.push((at, until));
    write(home, key, rows, at)?;
    Ok(until)
}

/// Ends every mute open on `key` at `at`. False when the chat was not muted.
pub fn clear_mute(home: &Path, key: &str, at: f64) -> std::io::Result<bool> {
    let mut rows = intervals(load(home).get(key));
    if !close_open(&mut rows, at) {
        return Ok(false);
    }
    write(home, key, rows, at)?;
    Ok(true)
}

/// Parses a `/mute` argument into seconds. `Some(None)` is indefinite (empty or
/// `on`); a bare number is minutes; `m`, `h` and `d` and their longer spellings
/// are accepted. `None` for anything else, zero included.
pub fn parse_mute_duration(arg: &str) -> Option<Option<f64>> {
    let arg = arg.trim().to_ascii_lowercase();
    if arg.is_empty() || arg == "on" {
        return Some(None);
    }
    let digits = arg.len() - arg.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    let (number, unit) = arg.split_at(digits);
    let unit_seconds: u64 = match unit.trim_start() {
        "" | "m" | "min" | "mins" | "minute" | "minutes" => 60,
        "h" | "hr" | "hrs" | "hour" | "hours" => 3600,
        "d" | "day" | "days" => 86400,
        _ => return None,
    };
    let seconds = number.parse::<u64>().ok()?.checked_mul(unit_seconds)?;
    (seconds > 0).then_some(Some(seconds as f64))
}

/// Time left until `until` in whole minutes, rounded up: `2d 3h`, `1d 0h 59m`,
/// `2h 0m` or `5m` (at least `1m`).
pub fn format_remaining(until: f64, now: f64) -> String {
    let left = ((until - now) / 60.0).ceil().max(1.0) as u64;
    let (days, hours, minutes) = (left / 1440, left % 1440 / 60, left % 60);
    match (days, hours, minutes) {
        (0, 0, _) => format!("{minutes}m"),
        (0, _, _) => format!("{hours}h {minutes}m"),
        (_, _, 0) => format!("{days}d {hours}h"),
        _ => format!("{days}d {hours}h {minutes}m"),
    }
}

/// Runs `/mute [duration]` for `key` at `at` and returns the reply. A bare
/// `/mute` lifts a live mute; otherwise it mutes, replacing any current end.
pub fn handle_mute(home: &Path, key: &str, args: &str, at: f64) -> String {
    let saved = |error: std::io::Error| format!("❌ Could not save the mute: {error}");
    if args.trim().is_empty() {
        match clear_mute(home, key, at) {
            Ok(true) => return UNMUTED.to_owned(),
            Ok(false) => {}
            Err(error) => return saved(error),
        }
    }
    let Some(seconds) = parse_mute_duration(args) else {
        return USAGE.to_owned();
    };
    match set_mute(home, key, seconds, at) {
        Ok(Some(until)) => format!(
            "🔇 Muted for {}. I'll ignore messages in this chat until then; slash commands still work, and `/mute` again lifts it early.",
            format_remaining(until, at)
        ),
        Ok(None) => MUTED.to_owned(),
        Err(error) => saved(error),
    }
}

/// Now in Unix seconds.
pub fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |elapsed| elapsed.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_follow_the_upstream_grammar() {
        assert_eq!(parse_mute_duration(""), Some(None));
        assert_eq!(parse_mute_duration(" On "), Some(None));
        assert_eq!(parse_mute_duration("30"), Some(Some(1800.0)));
        assert_eq!(parse_mute_duration("30 mins"), Some(Some(1800.0)));
        assert_eq!(parse_mute_duration("2h"), Some(Some(7200.0)));
        assert_eq!(parse_mute_duration("1 Day"), Some(Some(86400.0)));
        for bad in [
            "0",
            "0m",
            "-5",
            "5w",
            "h",
            "abc",
            "99999999999999999999d",
            // Fits u64, but its seconds overflow.
            "18446744073709551615m",
        ] {
            assert_eq!(parse_mute_duration(bad), None, "{bad}");
        }
    }

    #[test]
    fn remaining_time_rounds_up() {
        assert_eq!(format_remaining(7200.0, 0.0), "2h 0m");
        assert_eq!(format_remaining(90061.0, 0.0), "1d 1h 2m");
        assert_eq!(format_remaining(86400.0, 0.0), "1d 0h");
        // `/mute 1499m` ends 59 minutes after a day.
        assert_eq!(format_remaining(1499.0 * 60.0, 0.0), "1d 0h 59m");
        assert_eq!(format_remaining(300.0, 0.5), "5m");
        assert_eq!(format_remaining(10.0, 0.0), "1m");
        assert_eq!(format_remaining(0.0, 50.0), "1m");
    }

    #[test]
    fn mutes_toggle_per_chat_and_judge_by_time() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let key = chat_key("telegram", "42");
        assert!(handle_mute(home, &key, "", 1000.0).starts_with("🔇 Muted."));
        assert!(is_muted(home, &key, 1000.0));
        assert!(!is_muted(home, &key, 999.0));
        assert!(!is_muted(home, &chat_key("telegram", "43"), 1000.0));
        // A new duration keeps the start and moves the end.
        assert_eq!(
            handle_mute(home, &key, "1h", 1100.0),
            "🔇 Muted for 1h 0m. I'll ignore messages in this chat until then; slash commands still work, and `/mute` again lifts it early."
        );
        assert!(is_muted(home, &key, 1000.0));
        assert!(!is_muted(home, &key, 4700.0));
        assert_eq!(handle_mute(home, &key, "", 2000.0), UNMUTED);
        assert!(!is_muted(home, &key, 2000.0));
        assert!(is_muted(home, &key, 1500.0), "earlier arrivals stay muted");
        // Not muted: a bare /mute mutes again; a bad argument changes nothing.
        assert_eq!(handle_mute(home, &key, "soon", 2100.0), USAGE);
        assert!(!is_muted(home, &key, 2100.0));
        assert_eq!(handle_mute(home, &key, "on", 2100.0), MUTED);
        assert!(is_muted(home, &key, 2100.0));
    }

    #[test]
    fn one_mute_is_live_after_the_clock_steps_back() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        assert_eq!(handle_mute(home, "a:1", "", 100.0), MUTED);
        assert_eq!(handle_mute(home, "a:1", "", 90.0), MUTED);
        assert_eq!(handle_mute(home, "a:1", "", 101.0), UNMUTED);
        assert!(!is_muted(home, "a:1", 101.0));
        assert!(!is_muted(home, "a:1", 1e12));
    }

    #[test]
    fn closed_intervals_are_pruned_after_the_retention_period() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        set_mute(home, "a:1", Some(60.0), 0.0).unwrap();
        set_mute(home, "b:2", None, 0.0).unwrap();
        clear_mute(home, "b:2", 10.0).unwrap();
        assert!(load(home).contains_key("a:1"));
        set_mute(home, "c:3", None, 10_000.0).unwrap();
        let store = load(home);
        assert!(!store.contains_key("a:1") && !store.contains_key("b:2"));
        assert!(!clear_mute(home, "a:1", 10_000.0).unwrap());
    }

    #[test]
    fn a_broken_store_reads_as_nothing_muted() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        std::fs::write(store_path(home), "not json").unwrap();
        assert!(!is_muted(home, "a:1", 0.0));
        std::fs::write(
            store_path(home),
            r#"{"a:1": {"intervals": [[0, "x"], ["bad", 5], [1], 7]}, "b:2": 3,
                "d:4": {"intervals": [[0, null]]}}"#,
        )
        .unwrap();
        assert!(!is_muted(home, "a:1", 1.0), "a malformed row mutes nothing");
        assert!(!is_muted(home, "b:2", 1.0));
        // The next write drops the malformed rows and keeps the valid mute.
        set_mute(home, "e:5", None, 1.0).unwrap();
        assert!(!is_muted(home, "a:1", 1.0) && !load(home).contains_key("a:1"));
        assert!(is_muted(home, "d:4", 1.0));
        // A write over a broken store logs a warning and starts from nothing.
        std::fs::write(store_path(home), "not json").unwrap();
        set_mute(home, "c:3", None, 0.0).unwrap();
        assert!(is_muted(home, "c:3", 0.0));
        // A store that exists but cannot be read at all reads as nothing muted.
        std::fs::remove_file(store_path(home)).unwrap();
        std::fs::create_dir(store_path(home)).unwrap();
        assert!(!is_muted(home, "c:3", 0.0));
    }

    #[test]
    fn a_store_that_cannot_be_written_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("file");
        std::fs::write(&file, "").unwrap();
        // A home below a file can be neither read nor written.
        let home = file.join("home");
        assert!(handle_mute(&home, "a:1", "", 1.0).starts_with("❌ Could not save the mute"));
        assert!(handle_mute(&home, "a:1", "5m", 1.0).starts_with("❌ Could not save the mute"));
        assert!(now() > 0.0);
    }

    #[cfg(unix)]
    #[test]
    fn a_live_mute_that_cannot_be_lifted_is_reported() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        set_mute(home, "a:1", None, 0.0).unwrap();
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o555)).unwrap();
        // Root ignores the mode, so there is nothing to test.
        let ignored = std::fs::write(home.join("probe"), "").is_ok();
        let reply = handle_mute(home, "a:1", "", 1.0);
        std::fs::set_permissions(home, std::fs::Permissions::from_mode(0o755)).unwrap();
        // Reported, not left looking lifted.
        assert!(
            ignored || reply.starts_with("❌ Could not save the mute"),
            "{reply}"
        );
        assert!(ignored || is_muted(home, "a:1", 1.0));
    }
}
