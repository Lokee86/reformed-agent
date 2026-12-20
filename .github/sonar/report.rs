//! Accept the line records from one Linux cargo-llvm-cov report.
use std::env;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::{Component, Path};

/// The checkout root that Linux runners record in coverage paths.
const RUNNER_ROOT: &str = "/home/runner/work/reformed-agent/reformed-agent/";

fn source<'a>(name: &'a str, root: &Path) -> Result<&'a str, &'static str> {
    let path = name.strip_prefix(RUNNER_ROOT).unwrap_or(name);
    let file = Path::new(path);
    if !(path.starts_with("crates/") || path.starts_with(".github/sonar/"))
        || !path.ends_with(".rs")
        || path.contains(['\\', '\r', '\0'])
        || file
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("unexpected source path in Rust coverage");
    }
    let full = root.join(file);
    if !full.is_file() || full.canonicalize().as_deref().ok() != Some(full.as_path()) {
        return Err("coverage does not match the checked-out Rust sources");
    }
    Ok(path)
}

fn prepare(
    input: impl BufRead,
    mut output: impl Write,
    root: &Path,
    required: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut in_file = false;
    let mut last = 0;
    let mut hits = false;
    let mut applies = false;
    for line in input.lines() {
        let line = line?;
        if let Some(name) = line.strip_prefix("SF:") {
            if in_file {
                return Err("missing end_of_record".into());
            }
            let file = source(name, root)?;
            applies = file.starts_with(required);
            writeln!(output, "SF:{file}")?;
            in_file = true;
            last = 0;
        } else if let Some(data) = line.strip_prefix("DA:") {
            let (line, count) = data.split_once(',').ok_or("malformed DA record")?;
            let line: u32 = line.parse()?;
            let count: u64 = count.parse()?;
            if !in_file || line <= last {
                return Err("invalid Rust coverage line".into());
            }
            writeln!(output, "DA:{line},{count}")?;
            last = line;
            hits |= applies && count > 0;
        } else if line == "end_of_record" {
            if !in_file {
                return Err("unexpected end_of_record".into());
            }
            writeln!(output, "end_of_record")?;
            in_file = false;
        }
    }
    if in_file || !hits {
        return Err("incomplete Rust coverage or no executed lines".into());
    }
    output.flush()?;
    Ok(())
}

pub(super) fn read() -> Result<(), Box<dyn std::error::Error>> {
    let root = fs::canonicalize(env::args_os().nth(2).ok_or("missing checkout")?)?;
    let report = File::open(env::args_os().nth(3).ok_or("missing LCOV file")?)?;
    if !report.metadata()?.is_file() || report.metadata()?.len() > 128 * 1024 * 1024 {
        return Err("unexpected coverage file".into());
    }
    prepare(
        BufReader::new(report),
        BufWriter::new(io::stdout().lock()),
        &root,
        match env::args().nth(4).as_deref() {
            Some("reader") => ".github/sonar/",
            Some("workspace") | None => "crates/",
            _ => return Err("unknown report scope".into()),
        },
    )
}

/// Returns the path of the listed record that `line` starts, if any.
fn listed_record(line: &str, listed: &str) -> Option<String> {
    let name = line.strip_prefix("SF:")?;
    let path = name.strip_prefix(RUNNER_ROOT).unwrap_or(name);
    listed
        .split_terminator('\0')
        .any(|s| s == path)
        .then(|| path.to_owned())
}

fn unterminated(path: &str) -> Box<dyn std::error::Error> {
    format!("missing end_of_record for {path}").into()
}

/// Copies `report` without the records that `listed_record` selects. A listed
/// record without its `end_of_record` fails rather than hiding later lines.
fn copy_unlisted(
    report: impl BufRead,
    output: &mut impl Write,
    listed: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut dropping: Option<String> = None;
    for line in report.lines() {
        let line = line?;
        if let Some(path) = &dropping {
            if line.starts_with("SF:") {
                return Err(unterminated(path));
            }
            dropping = dropping.filter(|_| line != "end_of_record");
            continue;
        }
        dropping = listed_record(&line, listed);
        if dropping.is_none() {
            writeln!(output, "{line}")?;
        }
    }
    dropping.map_or(Ok(()), |path| Err(unterminated(&path)))
}

/// Removes each whole record whose path is in `listed`, the NUL-separated
/// files that the base changed after the head branched. Pull request coverage
/// measures the merge, so these records do not describe the head's sources.
fn drop_listed(
    report: impl BufRead,
    mut output: impl Write,
    listed: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    if listed.split_terminator('\0').any(str::is_empty) {
        return Err("empty path in the list of changed files".into());
    }
    copy_unlisted(report, &mut output, listed)?;
    Ok(output.flush()?)
}

pub(super) fn drop_changed() -> Result<(), Box<dyn std::error::Error>> {
    let (Some(report), Some(listed)) = (env::args_os().nth(2), env::args_os().nth(3)) else {
        return Err("expected an LCOV file and a list of changed files".into());
    };
    let report = File::open(report)?;
    let file = report.metadata()?;
    if !file.is_file() || file.len() > 128 * 1024 * 1024 {
        return Err("unexpected coverage file".into());
    }
    let listed = fs::read_to_string(listed)?;
    drop_listed(
        BufReader::new(report),
        BufWriter::new(io::stdout().lock()),
        &listed,
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = ".github/sonar/report.rs";

    fn check(text: &str) -> Result<String, Box<dyn std::error::Error>> {
        let mut out = Vec::new();
        prepare(
            text.as_bytes(),
            &mut out,
            &fs::canonicalize(".")?,
            ".github/sonar/",
        )?;
        Ok(String::from_utf8(out)?)
    }

    #[test]
    fn maps_runner_paths_and_keeps_missed_lines() {
        let relative = format!("SF:{FILE}\nDA:1,2\nDA:2,0\nend_of_record\n");
        let absolute =
            relative.replace("SF:", "SF:/home/runner/work/reformed-agent/reformed-agent/");
        assert_eq!(check(&absolute).unwrap(), relative);
        assert_eq!(check(&relative).unwrap(), relative);
    }

    #[test]
    fn reader_hits_cannot_hide_an_empty_workspace() {
        let root = fs::canonicalize(".").unwrap();
        let reader = format!("SF:{FILE}\nDA:1,2\nend_of_record\n");
        let workspace = "SF:crates/hermes-core/src/lib.rs\nDA:1,0\nend_of_record\n";
        for report in [reader.clone(), format!("{workspace}{reader}")] {
            assert!(prepare(report.as_bytes(), io::sink(), &root, "crates/").is_err());
        }
        let covered = workspace.replace("DA:1,0", "DA:1,1");
        prepare(covered.as_bytes(), io::sink(), &root, "crates/").unwrap();
    }

    #[test]
    fn refuses_empty_truncated_and_malformed_reports() {
        for data in [
            "",
            "DA:1,0\n",
            "DA:1\n",
            "DA:0,1\n",
            "DA:2,1\nDA:1,1\n",
            "DA:1,-1\n",
        ] {
            assert!(check(&format!("SF:{FILE}\n{data}end_of_record\n")).is_err());
        }
        assert!(check("").is_err());
        assert!(check(&format!("SF:{FILE}\nDA:1,2\n")).is_err());
        assert!(check(&format!("SF:{FILE}\nSF:{FILE}\nDA:1,1\nend_of_record")).is_err());
        assert!(check("DA:1,2\nend_of_record").is_err());
        assert!(check("end_of_record").is_err());
    }

    #[test]
    fn rejects_unmapped_and_escaping_sources() {
        for bad in [
            "crates/missing.rs",
            "/tmp/unrelated.rs",
            "crates/../../outside.rs",
            "crates/Cargo.toml",
        ] {
            assert!(check(&format!("SF:{bad}\nDA:1,1\nend_of_record")).is_err());
        }
    }

    const LIB: &str = "crates/hermes-core/src/lib.rs";

    /// Runs the drop pass and validation as the workflow chains them.
    fn chain(text: &str, listed: &str, required: &str) -> Result<String, String> {
        let mut kept = Vec::new();
        drop_listed(text.as_bytes(), &mut kept, listed).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        let root = fs::canonicalize(".").unwrap();
        prepare(&kept[..], &mut out, &root, required).map_err(|e| e.to_string())?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn drops_whole_listed_records_and_keeps_their_neighbours() {
        let before = format!("SF:{FILE}\nDA:1,2\nDA:2,0\nend_of_record\n");
        let after = "SF:.github/sonar/main.rs\nDA:3,1\nend_of_record\n";
        let added = "SF:/home/runner/work/reformed-agent/reformed-agent/crates/missing.rs\nDA:3,4\nend_of_record\n";
        let changed = format!("SF:{LIB}\nDA:7,1\nend_of_record\n");
        let report = format!("{before}{added}{after}{changed}");
        let listed = format!("crates/missing.rs\0{LIB}\0");
        let mut kept = Vec::new();
        drop_listed(report.as_bytes(), &mut kept, &listed).unwrap();
        assert_eq!(String::from_utf8(kept).unwrap(), format!("{before}{after}"));
        let result = chain(&report, &listed, ".github/sonar/");
        assert_eq!(result.unwrap(), format!("{before}{after}"));
    }

    #[test]
    fn a_truncated_listed_record_fails_closed() {
        let next = format!("SF:{FILE}\nDA:1,1\nend_of_record\n");
        let listed = "crates/missing.rs";
        for report in [
            format!("SF:{listed}\nDA:1,1\n{next}"),
            format!("{next}SF:{listed}\nDA:1,1\n"),
        ] {
            let error = drop_listed(report.as_bytes(), io::sink(), listed);
            assert_eq!(
                error.unwrap_err().to_string(),
                "missing end_of_record for crates/missing.rs"
            );
        }
        let stray = format!("SF:{listed}\nDA:1,1\nend_of_record\nDA:2,1\n{next}");
        let error = chain(&stray, listed, ".github/sonar/");
        assert_eq!(error.unwrap_err(), "invalid Rust coverage line");
    }

    #[test]
    fn unlisted_missing_and_unsafe_sources_still_fail() {
        let listed = "crates/other.rs\0crates/missing\0crates/missing.rs.orig\0";
        let missing = format!(
            "SF:crates/missing.rs\nDA:1,1\nend_of_record\nSF:{FILE}\nDA:1,1\nend_of_record\n"
        );
        let error = chain(&missing, listed, ".github/sonar/");
        assert_eq!(
            error.unwrap_err(),
            "coverage does not match the checked-out Rust sources"
        );
        for bad in [
            "/tmp/unrelated.rs",
            "crates/../../outside.rs",
            "crates\\other.rs",
            "crates/Cargo.toml",
        ] {
            let error = chain(
                &format!("SF:{bad}\nDA:1,1\nend_of_record\n"),
                listed,
                "crates/",
            );
            assert_eq!(
                error.unwrap_err(),
                "unexpected source path in Rust coverage"
            );
        }
    }

    #[test]
    fn dropped_records_cannot_satisfy_the_required_scope() {
        let report = format!("SF:{LIB}\nDA:1,1\nend_of_record\nSF:{FILE}\nDA:1,2\nend_of_record\n");
        assert!(chain(&report, "", "crates/").is_ok());
        let error = chain(&report, LIB, "crates/");
        assert_eq!(
            error.unwrap_err(),
            "incomplete Rust coverage or no executed lines"
        );
    }

    #[test]
    fn empty_paths_are_rejected_not_dropped() {
        let report = "SF:\nDA:1,1\nend_of_record\n";
        for listed in ["", "crates/missing.rs\0"] {
            let error = chain(report, listed, "crates/");
            assert_eq!(
                error.unwrap_err(),
                "unexpected source path in Rust coverage"
            );
        }
        for listed in ["\0", "crates/a.rs\0\0crates/b.rs\0"] {
            let error = chain(report, listed, "crates/");
            assert_eq!(
                error.unwrap_err(),
                "empty path in the list of changed files"
            );
        }
    }

    fn dropped(report: &str, listed: &str) -> String {
        let mut kept = Vec::new();
        drop_listed(report.as_bytes(), &mut kept, listed).unwrap();
        String::from_utf8(kept).unwrap()
    }

    #[test]
    fn list_entries_match_whole_paths_only() {
        let report = "SF:crates/x/a.rs\nDA:1,1\nend_of_record\n\
                      SF:crates/a.rs.orig\nDA:1,1\nend_of_record\n\
                      SF:./crates/a.rs\nDA:1,1\nend_of_record\n";
        assert_eq!(dropped(report, "a.rs\0crates/a.rs\0x/a.rs\0"), report);
    }

    #[test]
    fn copies_unlisted_reports_byte_for_byte() {
        let report =
            format!("TN:\nSF:{LIB}\nFN:3,f\nDA:3,1\nBRDA:3,0,0,-\nLF:1\nLH:1\nend_of_record\n");
        assert_eq!(dropped(&report, "crates/a.rs\0"), report);
        assert_eq!(dropped(&report, ""), report);
        assert_eq!(dropped("", "crates/a.rs\0"), "");
    }

    #[test]
    fn ends_the_last_line_of_a_report_without_a_trailing_newline() {
        let report = format!("SF:{LIB}\nDA:1,1\nend_of_record");
        assert_eq!(dropped(&report, "crates/a.rs\0"), format!("{report}\n"));
        assert_eq!(dropped(&report, LIB), "");
    }

    #[test]
    fn drops_every_record_of_a_listed_file_in_crlf_reports() {
        let kept = format!("SF:{FILE}\r\nDA:1,1\r\nend_of_record\r\n");
        let gone = "SF:crates/missing.rs\r\nDA:1,1\r\nend_of_record\r\n";
        let report = format!("{gone}{kept}{gone}{kept}");
        let result = chain(&report, "crates/missing.rs\0", ".github/sonar/");
        let expected = format!("SF:{FILE}\nDA:1,1\nend_of_record\n").repeat(2);
        assert_eq!(result.unwrap(), expected);
    }
}
