use super::*;
use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;

const SHA: &str = "0123456789012345678901234567890123456789";
const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
const CI: &str = ".github/workflows/ci-ready.yml";
const PR: &str = ".github/workflows/sonar-pr.yml";

fn select(run: &str, prs: &str, tip: &str, rehearsal: bool) -> Result<Option<String>> {
    target::select("42", rehearsal, |args| {
        let path = args[0];
        if path.ends_with("/actions/runs/42") {
            Ok(run.into())
        } else if path.ends_with("/pulls") {
            Ok(prs.into())
        } else if path.ends_with("/branches/main") || path.contains("/compare/") {
            Ok(tip.into())
        } else {
            Err("unexpected request".into())
        }
    })
}

#[test]
fn main_requires_a_current_successful_run() {
    let run =
        format!("42\tyungSNAT/reformed-agent\t1\tsuccess\tpush\t{CI}\t{SHA}\t1\tdev\tmain\t\n");
    assert_eq!(
        select(&run, "", SHA, false).unwrap(),
        Some(format!("sha={SHA}"))
    );
    assert!(select(&run, "", BASE, false).unwrap().is_none());
    assert!(select(&run, "", "", false).is_err());
    for (from, to) in [
        ("42", "41"),
        ("success", "failure"),
        ("main", "other"),
        (CI, PR),
        ("yungSNAT/", "other/"),
        (SHA, "invalid"),
        ("push", "pull_request_target"),
    ] {
        assert!(select(&run.replace(from, to), "", SHA, false).is_err());
    }
}

#[test]
fn forks_require_an_exact_unambiguous_head_even_without_run_pr_metadata() {
    let run = format!(
        "42\tyungSNAT/reformed-agent\t1\tsuccess\tpull_request\t{PR}\t{SHA}\t2\tdev\ttopic\t"
    );
    let pull = format!("9\topen\ttrue\t2\ttopic\t{SHA}\t1\tmain\t{BASE}");
    let result = select(&run, &pull, "", false).unwrap().unwrap();
    assert_eq!(
        result,
        format!("number=9\nbranch=topic\nbase=main\ncomparison={BASE}\nsha={SHA}")
    );
    assert!(select(&run, &pull.replace("true", "false"), "", false)
        .unwrap()
        .is_some());
    for (from, to) in [
        ("open", "closed"),
        ("topic", "older"),
        (SHA, BASE),
        ("\t2\t", "\t3\t"),
        ("\t1\t", "\t3\t"),
    ] {
        assert!(select(&run, &pull.replace(from, to), "", false)
            .unwrap()
            .is_none());
    }
    assert!(select(&run, &format!("{pull}\n{pull}"), "", false).is_err());
    assert!(select(&run, &pull.replace("main", "bad name"), "", false).is_err());
    let closed = pull.replace("open", "closed");
    assert!(select(&run.replace(PR, CI), &closed, "true", true)
        .unwrap()
        .is_some());
    assert!(select(&run.replace(PR, CI), &closed, "false", true)
        .unwrap()
        .is_none());
}

#[test]
fn a_changed_base_routes_coverage_to_the_head() {
    let run = format!(
        "42\tyungSNAT/reformed-agent\t1\tsuccess\tpull_request\t{CI}\t{SHA}\t1\tdev\ttopic\t{BASE}"
    );
    let pull = format!("9\topen\tfalse\t1\ttopic\t{SHA}\t1\tmain\t{BASE}");
    assert!(select(&run, &pull, "true", false).unwrap().is_some());
    assert!(select(&run, &pull, "false", false).unwrap().is_none());
    assert!(select(&run.replace(CI, PR), &pull, "false", false)
        .unwrap()
        .is_some());
    assert!(select(&run.replace(CI, PR), &pull, "true", false)
        .unwrap()
        .is_none());
    assert!(select(&run, &pull, "", false).is_err());
    assert!(select(&run.replace(BASE, ""), &pull, "true", false).is_err());
}

#[test]
fn diff_intersects_executed_and_missed_rust_lines() {
    let report = b"SF:crates/a.rs\nDA:2,0\nSF:crates/b.rs\nDA:1,5\nSF:crates/c.rs\nDA:4,1\n";
    let diff = "+++ b/crates/a.rs\n@@ -4 +1,2 @@\n+++ b/crates/b.rs\n@@ -1 +2,0 @@\n+++ b/crates/c.rs\n@@ -2 +4 @@";
    let paths = measure::expected(&report[..], Some(diff)).unwrap();
    assert_eq!(
        paths,
        HashSet::from(["crates/a.rs".into(), "crates/c.rs".into()])
    );
    let main = measure::expected(&report[..], None).unwrap();
    assert_eq!(
        main,
        HashSet::from(["crates/b.rs".into(), "crates/c.rs".into()])
    );
}

#[test]
fn reject_stale_missing_or_unrelated_service_results() {
    let cases = |pr: &str, revision: &str, totals: &str, files: &str, expected: bool| {
        let mut paths = HashSet::new();
        if expected {
            paths.insert("crates/a.rs".into());
        }
        measure::confirm(SHA, pr, &paths, |endpoint, _| {
            if endpoint.starts_with("measures/component_tree") {
                Ok(files.into())
            } else if endpoint.starts_with("measures/component?") {
                Ok(totals.into())
            } else {
                Ok(revision.into())
            }
        })
    };
    for pr in ["", "9"] {
        assert!(cases(pr, SHA, "1\t100", "1\ncrates/a.rs", true).is_ok());
        for (revision, totals, files) in [
            (BASE, "1\t100", "1\ncrates/a.rs"),
            (SHA, "0\t", "0"),
            (SHA, "1\t100", "1\nother.js"),
            (SHA, "1\t0", "0"),
            (SHA, "1\t", "0"),
            (SHA, "", "0"),
        ] {
            assert!(cases(pr, revision, totals, files, true).is_err());
        }
    }
    assert!(cases("9", SHA, "0\t", "true", false).is_ok());
    assert!(cases("9", SHA, "0\t0.0", "0", false).is_err());
    assert!(cases("", SHA, "0\t", "true", false).is_err());
}

#[test]
fn checks_later_pages_for_a_matching_rust_file() {
    let paths = HashSet::from(["crates/a.rs".to_owned()]);
    let check = |last: &str| {
        measure::confirm(SHA, "", &paths, |endpoint, _| {
            if endpoint.starts_with("measures/component_tree") {
                assert!(endpoint.contains("&q=.rs&ps=100&"));
                match endpoint.split_once("&p=").unwrap().1 {
                    "1" => Ok("101\ncrates/another.rs".into()),
                    "2" => Ok(format!("101\n{last}")),
                    _ => panic!("requested a page beyond the reported total"),
                }
            } else if endpoint.starts_with("measures/component?") {
                Ok("101\t72".into())
            } else {
                Ok(SHA.into())
            }
        })
    };
    assert!(check("crates/a.rs").is_ok());
    assert!(check("crates/b.rs").is_err());
}

#[test]
fn a_matching_reader_file_cannot_substitute_for_the_application() {
    let both = b"SF:crates/a.rs\nDA:1,1\nSF:.github/sonar/main.rs\nDA:1,1\n";
    let diff = "+++ b/crates/a.rs\n@@ -1 +1 @@\n+++ b/.github/sonar/main.rs\n@@ -1 +1 @@";
    for changes in [None, Some(diff)] {
        let paths = measure::expected(&both[..], changes).unwrap();
        assert_eq!(paths, HashSet::from(["crates/a.rs".into()]));
    }
    let reader = "+++ b/.github/sonar/main.rs\n@@ -1 +1 @@";
    let paths = measure::expected(&both[..], Some(reader)).unwrap();
    assert_eq!(paths, HashSet::from([".github/sonar/main.rs".into()]));
}

#[test]
fn exclusions_parse_properties_continuations_and_coverage_keys() {
    let props = "\
        # comment ending with backslash \\\n\
        ! another comment\n\
        \n\
        sonar.exclusions = old/**\n\
        sonar.exclusions = third_party/**, \\\n\
          **/*_coverage_gen.rs , , trailing\\\\\n\
        sonar.coverage.exclusions: crates/**/gen/, \\\n\
          crates/extra?.rs\\";
    assert_eq!(
        measure::exclusions(props),
        vec![
            "third_party/**",
            "**/*_coverage_gen.rs",
            "trailing\\\\",
            "crates/**/gen/",
            "crates/extra?.rs",
        ]
    );
    assert!(measure::load_exclusions(&[Path::new("nonexistent.properties")]).is_err());
    let real = measure::load_exclusions(&[Path::new(".sonarcloud.properties")]).unwrap();
    assert!(real.iter().any(|p| p == "third_party/**"));
    assert!(real.iter().any(|p| p == "**/*_coverage_gen.rs"));
}

#[test]
fn excluded_only_pr_reaches_zero_new_lines_and_keeps_in_scope_files() {
    let gen = "crates/hermes-tools/src/tools/ultra_features_coverage_gen.rs";
    let vendor = "third_party/vendored/src/lib.rs";
    let app = "crates/hermes-tools/src/lib.rs";
    let reader = ".github/sonar/measure.rs";
    let report =
        format!("SF:{gen}\nDA:10,1\nSF:{vendor}\nDA:5,1\nSF:{app}\nDA:2,1\nSF:{reader}\nDA:1,1\n");
    let gen_diff = format!("+++ b/{gen}\n@@ -10 +10 @@");
    let gen_only = measure::expected(report.as_bytes(), Some(&gen_diff)).unwrap();
    assert!(gen_only.is_empty());
    let zero = measure::confirm(SHA, "9", &gen_only, |endpoint, _| {
        if endpoint.starts_with("measures/component?") {
            Ok("0\t".into())
        } else {
            Ok(SHA.into())
        }
    });
    assert_eq!(zero.unwrap(), "No new coverable lines");

    let vendor_diff = format!("+++ b/{vendor}\n@@ -5 +5 @@");
    assert!(measure::expected(report.as_bytes(), Some(&vendor_diff))
        .unwrap()
        .is_empty());

    let mixed_app = format!("{gen_diff}\n+++ b/{app}\n@@ -2 +2 @@");
    assert_eq!(
        measure::expected(report.as_bytes(), Some(&mixed_app)).unwrap(),
        HashSet::from([app.to_owned()])
    );
    let mixed_reader = format!("{gen_diff}\n+++ b/{reader}\n@@ -1 +1 @@");
    assert_eq!(
        measure::expected(report.as_bytes(), Some(&mixed_reader)).unwrap(),
        HashSet::from([reader.to_owned()])
    );
    assert_eq!(
        measure::expected(report.as_bytes(), None).unwrap(),
        HashSet::from([app.to_owned()])
    );
}

#[test]
fn glob_patterns_match_wildcards_and_directory_bounds() {
    let patterns = measure::exclusions(
        "sonar.exclusions=/third_party/**,./generated/,crates/**/gen/*.rs,crates/a?.rs,a**/b.rs,**/*_coverage_gen.rs",
    );
    let candidates = [
        ("third_party/x/lib.rs", true),
        ("third_party_extra/lib.rs", false),
        ("generated/a/b.rs", true),
        ("generated_other/a.rs", false),
        ("crates/gen/one.rs", true),
        ("crates/p/q/gen/two.rs", true),
        ("crates/gen/sub/two.rs", false),
        ("crates/my_gen/one.rs", false),
        ("crates/a1.rs", true),
        ("crates/a.rs", false),
        ("crates/a12.rs", false),
        ("crates/a/.rs", false),
        ("a/b.rs", true),
        ("ax/y/b.rs", true),
        ("ab.rs", false),
        ("root_coverage_gen.rs", true),
        ("crates/x/y_coverage_gen.rs", true),
        ("crates/x/y_coverage_gen.rs.bak", false),
    ];
    for (path, excluded) in candidates {
        let report = format!("SF:{path}\nDA:1,1\n");
        let diff = format!("+++ b/{path}\n@@ -1 +1 @@\n");
        let got = measure::expected_with(report.as_bytes(), Some(&diff), &patterns).unwrap();
        assert_eq!(got.is_empty(), excluded, "unexpected match for {path}");
    }
}

#[test]
fn rejects_revision_shift_during_measure_reads() {
    let run = |pr: &str, second: &str, totals: &str, has_paths: bool| {
        let checks = Cell::new(0usize);
        let paths = if has_paths {
            HashSet::from(["crates/a.rs".to_owned()])
        } else {
            HashSet::new()
        };
        let result = measure::confirm(SHA, pr, &paths, |endpoint, _| {
            if endpoint.starts_with("measures/component_tree") {
                Ok("1\ncrates/a.rs".into())
            } else if endpoint.starts_with("measures/component?") {
                Ok(totals.into())
            } else {
                let n = checks.get() + 1;
                checks.set(n);
                Ok(if n == 1 { SHA } else { second }.into())
            }
        });
        (result, checks.get())
    };
    for pr in ["", "9"] {
        let (ok, count) = run(pr, SHA, "1\t100", true);
        assert!(ok.is_ok());
        assert_eq!(count, 2);
        let (shifted, count) = run(pr, BASE, "1\t100", true);
        assert!(shifted.is_err());
        assert_eq!(count, 2);
    }
    let (zero_ok, count) = run("9", SHA, "0\t", false);
    assert_eq!(zero_ok.unwrap(), "No new coverable lines");
    assert_eq!(count, 2);
    let (zero_shifted, count) = run("9", BASE, "0\t", false);
    assert!(zero_shifted.is_err());
    assert_eq!(count, 2);
}
