use std::path::{Path, PathBuf};

use hermes_core::AgentError;

use super::{
    normalize_optional, now_rfc3339, slugify_board_id, KanbanAttachment, KanbanBoard, KanbanTask,
    KANBAN_STATE_DIR,
};

const KANBAN_ATTACHMENTS_ENV: &str = "HERMES_KANBAN_ATTACHMENTS_ROOT";

pub fn attachments_root(board: &KanbanBoard) -> PathBuf {
    if let Ok(override_root) = std::env::var(KANBAN_ATTACHMENTS_ENV) {
        let trimmed = override_root.trim();
        if !trimmed.is_empty() {
            return expand_tilde_path(trimmed);
        }
    }
    hermes_config::hermes_home()
        .join(KANBAN_STATE_DIR)
        .join("attachments")
        .join(slugify_board_id(&board.id))
}

pub fn task_attachments_dir(board: &KanbanBoard, task_id: &str) -> PathBuf {
    attachments_root(board).join(sanitize_path_segment(task_id))
}

pub fn add_attachment_to_task(
    board: &mut KanbanBoard,
    task_ref: &str,
    source_path: impl AsRef<Path>,
    uploaded_by: Option<String>,
) -> Result<KanbanAttachment, AgentError> {
    let task_idx = board
        .tasks
        .iter()
        .position(|task| {
            task.id.eq_ignore_ascii_case(task_ref) || task.title.eq_ignore_ascii_case(task_ref)
        })
        .ok_or_else(|| AgentError::Config(format!("Task not found: {task_ref}")))?;
    let source = expand_tilde_path(source_path.as_ref().to_string_lossy().as_ref());
    let metadata = std::fs::metadata(&source).map_err(|e| {
        AgentError::Io(format!(
            "read attachment {} failed: {}",
            source.display(),
            e
        ))
    })?;
    if !metadata.is_file() {
        return Err(AgentError::Config(format!(
            "Attachment source is not a file: {}",
            source.display()
        )));
    }
    let raw_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| AgentError::Config("attachment filename is required".to_string()))?;
    let safe_name = sanitize_filename(raw_name);

    let task_id = board.tasks[task_idx].id.clone();
    let dest_dir = task_attachments_dir(board, &task_id);
    std::fs::create_dir_all(&dest_dir)
        .map_err(|e| AgentError::Io(format!("create {} failed: {}", dest_dir.display(), e)))?;
    let dest = unique_attachment_path(&dest_dir, &safe_name);
    copy_attachment(&source, &dest)?;
    let stored_path = dest.canonicalize().unwrap_or(dest);
    let stored_name = stored_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(&safe_name)
        .to_string();
    let attachment = KanbanAttachment {
        id: next_attachment_id(&board.tasks[task_idx]),
        filename: stored_name,
        stored_path: stored_path.display().to_string(),
        content_type: guess_content_type(&source),
        size: metadata.len(),
        uploaded_by: normalize_optional(uploaded_by),
        created_at: now_rfc3339(),
    };
    let now = now_rfc3339();
    board.tasks[task_idx].attachments.push(attachment.clone());
    board.tasks[task_idx].updated_at = now.clone();
    board.updated_at = now;
    Ok(attachment)
}

pub fn remove_attachment_from_task(
    board: &mut KanbanBoard,
    task_ref: &str,
    attachment_ref: &str,
) -> Result<Option<KanbanAttachment>, AgentError> {
    let Some(task_idx) = board.tasks.iter().position(|task| {
        task.id.eq_ignore_ascii_case(task_ref) || task.title.eq_ignore_ascii_case(task_ref)
    }) else {
        return Ok(None);
    };
    let Some(att_idx) = board.tasks[task_idx]
        .attachments
        .iter()
        .position(|attachment| {
            attachment.id.eq_ignore_ascii_case(attachment_ref)
                || attachment.filename.eq_ignore_ascii_case(attachment_ref)
        })
    else {
        return Ok(None);
    };
    let attachment = board.tasks[task_idx].attachments.remove(att_idx);
    let stored = PathBuf::from(&attachment.stored_path);
    if stored.is_file() {
        let _ = std::fs::remove_file(&stored);
    }
    let now = now_rfc3339();
    board.tasks[task_idx].updated_at = now.clone();
    board.updated_at = now;
    Ok(Some(attachment))
}

fn copy_attachment(source: &Path, dest: &Path) -> Result<u64, AgentError> {
    std::fs::copy(source, dest).map_err(|e| {
        AgentError::Io(format!(
            "copy attachment {} -> {} failed: {}",
            source.display(),
            dest.display(),
            e
        ))
    })
}

fn expand_tilde_path(raw: &str) -> PathBuf {
    if raw == "~" {
        return std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(raw));
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn sanitize_path_segment(raw: &str) -> String {
    let sanitized = raw
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.' {
                ch
            } else {
                '_'
            }
        })
        .collect::<String>()
        .trim_matches('.')
        .trim_matches('_')
        .to_string();
    if sanitized.is_empty() {
        "item".to_string()
    } else {
        sanitized
    }
}

fn sanitize_filename(raw: &str) -> String {
    sanitize_path_segment(
        Path::new(raw)
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(raw),
    )
}

fn unique_attachment_path(dir: &Path, filename: &str) -> PathBuf {
    unique_attachment_path_with_limit(dir, filename, 10_000)
}

fn unique_attachment_path_with_limit(dir: &Path, filename: &str, max_attempts: usize) -> PathBuf {
    let base = Path::new(filename);
    let stem = base
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("attachment");
    let ext = base.extension().and_then(|s| s.to_str()).unwrap_or("");
    let first = dir.join(filename);
    if !first.exists() {
        return first;
    }
    for idx in 1..max_attempts {
        let candidate_name = if ext.is_empty() {
            format!("{stem}-{idx}")
        } else {
            format!("{stem}-{idx}.{ext}")
        };
        let candidate = dir.join(candidate_name);
        if !candidate.exists() {
            return candidate;
        }
    }
    dir.join(format!("{}-{}", stem, uuid::Uuid::new_v4().simple()))
}

fn next_attachment_id(task: &KanbanTask) -> String {
    let mut max_seen = 0u64;
    for attachment in &task.attachments {
        if let Some(raw) = attachment.id.strip_prefix("A-") {
            if let Ok(value) = raw.parse::<u64>() {
                max_seen = max_seen.max(value);
            }
        }
    }
    format!("A-{:04}", max_seen.saturating_add(1))
}

fn guess_content_type(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let content_type = match ext.as_str() {
        "txt" | "md" | "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "json" | "yaml" | "yml"
        | "toml" => "text/plain",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        _ => return None,
    };
    Some(content_type.to_string())
}

#[cfg(test)]
mod tests {
    use super::{guess_content_type, unique_attachment_path};
    use std::path::Path;

    #[test]
    fn recognizes_attachment_content_types() {
        for (filename, expected) in [
            ("photo.PNG", Some("image/png")),
            ("scan.JPEG", Some("image/jpeg")),
            ("sketch.gif", Some("image/gif")),
            ("panel.webp", Some("image/webp")),
            ("series.csv", Some("text/csv")),
            ("summary.htm", Some("text/html")),
            ("opaque.bin", None),
            ("README", None),
        ] {
            assert_eq!(guess_content_type(Path::new(filename)).as_deref(), expected);
        }
    }

    #[test]
    fn skips_existing_names_for_an_attachment_without_an_extension() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("notes"), b"first").unwrap();
        std::fs::write(dir.path().join("notes-1"), b"second").unwrap();

        assert_eq!(
            unique_attachment_path(dir.path(), "notes"),
            dir.path().join("notes-2")
        );
        let fallback = super::unique_attachment_path_with_limit(dir.path(), "notes", 1);
        assert!(fallback
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("notes-")));
    }

    #[test]
    fn attachment_helpers_cover_fallbacks_and_missing_task() {
        assert_eq!(super::sanitize_path_segment("...___..."), "item");
        let missing_dir = tempfile::tempdir().unwrap();
        assert!(super::copy_attachment(
            &missing_dir.path().join("nope"),
            &missing_dir.path().join("dest")
        )
        .is_err());

        let mut board = crate::kanban::KanbanStore::default().boards.remove(0);
        assert!(
            super::remove_attachment_from_task(&mut board, "missing-task", "A-0001")
                .unwrap()
                .is_none()
        );

        let mut task = crate::kanban::add_task(
            &mut board,
            crate::kanban::NewKanbanTaskInput {
                title: "t".to_string(),
                lane: crate::kanban::KanbanLane::Todo,
                priority: 3,
                assignee: None,
                tenant: None,
                description: None,
                depends_on: vec![],
                goal_mode: false,
                goal_max_turns: None,
            },
        );
        task.attachments.push(crate::kanban::KanbanAttachment {
            id: "A-notnum".to_string(),
            filename: "f.txt".to_string(),
            stored_path: "/tmp/f.txt".to_string(),
            content_type: None,
            size: 1,
            uploaded_by: None,
            created_at: String::new(),
        });
        task.attachments.push(crate::kanban::KanbanAttachment {
            id: "X-9".to_string(),
            filename: "g.txt".to_string(),
            stored_path: "/tmp/g.txt".to_string(),
            content_type: None,
            size: 1,
            uploaded_by: None,
            created_at: String::new(),
        });
        assert_eq!(super::next_attachment_id(&task), "A-0001");
    }

    #[test]
    fn attachments_root_honors_env_override_with_tilde() {
        const CHILD: &str = "HERMES_TEST_KANBAN_ATTACHMENTS_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let board = crate::kanban::KanbanStore::default().boards.remove(0);
            let root = super::attachments_root(&board);
            assert!(root.ends_with("custom-att"));

            std::env::set_var(super::KANBAN_ATTACHMENTS_ENV, "   ");
            let fallback = super::attachments_root(&board);
            assert!(fallback.parent().unwrap().ends_with("attachments"));

            std::env::remove_var("HOME");
            assert_eq!(
                super::expand_tilde_path("~/custom-att"),
                std::path::PathBuf::from("~/custom-att")
            );
            return;
        }
        let sandbox = tempfile::tempdir().unwrap();
        let (_, module) = module_path!().split_once("::").unwrap();
        let test = format!("{module}::attachments_root_honors_env_override_with_tilde");
        let out = std::process::Command::new(std::env::current_exe().unwrap()) // nosemgrep: rust.lang.security.current-exe.current-exe
            .args(["--exact", &test])
            .env(CHILD, "1")
            .env("HOME", sandbox.path())
            .env(super::KANBAN_ATTACHMENTS_ENV, "~/custom-att")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success() && stdout.contains("1 passed; 0 failed"),
            "isolated test {test} failed ({}):\n{stdout}\n{stderr}",
            out.status
        );
    }
}
