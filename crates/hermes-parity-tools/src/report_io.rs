use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::py::{self, Py};

pub(crate) fn truth(value: &Py) -> bool {
    match value {
        Py::Null => false,
        Py::Bool(value) => *value,
        Py::Int(value) => *value != 0,
        Py::Float(value) => *value != 0.0,
        Py::Str(value) => !value.is_empty(),
        Py::List(value) => !value.is_empty(),
        Py::Dict(value) => !value.is_empty(),
    }
}

pub(crate) fn resolve_argument(path: &Path) -> Result<PathBuf, String> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let absolute = std::path::absolute(path).map_err(|error| error.to_string())?;
    let resolved = follow_links(&absolute, 40)?;
    Ok(py::resolve(&resolved))
}

fn follow_links(path: &Path, remaining_links: usize) -> Result<PathBuf, String> {
    let mut resolved = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(name) => {
                let candidate = resolved.join(name);
                if let Ok(target) = fs::read_link(&candidate) {
                    let remaining = remaining_links.checked_sub(1).ok_or_else(|| {
                        format!("{}: too many symbolic links", candidate.display())
                    })?;
                    // Read the link itself even if its target directory has
                    // not been created yet.
                    resolved = follow_links(&resolved.join(target), remaining)?;
                } else {
                    resolved = candidate;
                }
            }
            _ => resolved.push(part),
        }
    }
    Ok(resolved)
}

pub(crate) fn ensure_parent(path: &Path) -> Result<(), String> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };
    fs::create_dir_all(parent).map_err(|error| format!("{}: {error}", parent.display()))
}

pub(crate) fn py_list(value: Option<&Py>) -> Option<&[Py]> {
    match value {
        Some(Py::List(items)) => Some(items.as_slice()),
        _ => None,
    }
}

pub(crate) fn py_into_dict(value: Py) -> Option<Vec<(String, Py)>> {
    match value {
        Py::Dict(fields) => Some(fields),
        _ => None,
    }
}

pub(crate) fn py_int_val(value: Option<&Py>) -> i128 {
    match value {
        Some(Py::Int(n)) => *n,
        _ => 0,
    }
}

pub(crate) fn write_report(path: &Path, contents: String) -> Result<(), String> {
    let contents = if cfg!(windows) {
        contents.replace('\n', "\r\n")
    } else {
        contents
    };
    fs::write(path, contents).map_err(|error| format!("{}: {error}", path.display()))
}

pub(crate) fn write_reports(
    root: &Path,
    out_json: &str,
    out_md: &str,
    json: String,
    markdown: String,
) -> Result<(), String> {
    let out_json = resolve_argument(&py::join(root, out_json))?;
    let out_md = resolve_argument(&py::join(root, out_md))?;
    for path in [&out_json, &out_md] {
        ensure_parent(path)?;
    }
    write_report(&out_json, json)?;
    write_report(&out_md, markdown)?;
    println!("Wrote {}", py::path_str(&out_json));
    println!("Wrote {}", py::path_str(&out_md));
    Ok(())
}

pub(crate) fn write_coverage_reports(
    root: &Path,
    out_json: &str,
    out_md: &str,
    json: String,
    markdown: String,
) -> Result<(), String> {
    let out_json = resolve_argument(&py::join(root, out_json))?;
    let out_md = resolve_argument(&py::join(root, out_md))?;
    for (path, contents) in [(&out_json, json), (&out_md, markdown)] {
        ensure_parent(path)?;
        write_report(path, contents)?;
    }
    println!("Wrote {}", py::path_str(&out_json));
    println!("Wrote {}", py::path_str(&out_md));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_report_argument_resolves_to_the_working_directory() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            resolve_argument(Path::new("")).unwrap(),
            resolve_argument(&cwd).unwrap()
        );
        assert_eq!(ensure_parent(Path::new("bare.json")), Ok(()));
        assert_eq!(py_list(Some(&Py::List(vec![]))).map(<[Py]>::len), Some(0));
        assert_eq!(py_list(None), None);
        assert!(py_into_dict(Py::dict::<&str>([])).is_some());
        assert_eq!(py_into_dict(Py::Null), None);
        assert_eq!(py_int_val(Some(&Py::Int(3))), 3);
        assert_eq!(py_int_val(None), 0);
    }

    #[cfg(unix)]
    #[test]
    fn linked_report_paths_resolve_missing_tails_and_reject_cycles() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        symlink("pending", root.join("reports")).unwrap();
        assert_eq!(
            resolve_argument(&root.join("reports/previous/../run.json")).unwrap(),
            root.join("pending/run.json")
        );

        symlink("loop", root.join("loop")).unwrap();
        let error = resolve_argument(&root.join("loop/run.json")).unwrap_err();
        assert!(error.ends_with("too many symbolic links"), "{error}");
    }

    #[test]
    fn a_blocked_report_directory_leaves_the_existing_file_intact() {
        let root = tempfile::tempdir().unwrap();
        let blocked = root.path().join("blocked");
        fs::write(&blocked, "existing file").unwrap();

        let error = write_reports(
            root.path(),
            "reports/run.json",
            "blocked/run.md",
            "{}".into(),
            "summary".into(),
        )
        .unwrap_err();
        assert!(error.contains("blocked"), "{error}");
        assert!(!root.path().join("reports/run.json").exists());
        assert_eq!(fs::read_to_string(blocked).unwrap(), "existing file");
    }
}
