//! The plugin fingerprint: SHA-256 over a plugin folder's entries.

use std::io;
use std::path::{Component, Path, PathBuf};

use sha2::{Digest, Sha256};

const FINGERPRINT_TAG: &[u8] = b"reformed-agent plugin fingerprint v1\0";
/// Files a file manager or the system leaves in any folder; they hold no code.
const LITTER: &[&str] = &[".DS_Store", "Thumbs.db", "desktop.ini"];

/// SHA-256 over a plugin folder's entries, independent of creation order,
/// platform path separators and text line endings. A link anywhere in the
/// tree, the folder itself included, is an error: what it leads to would not
/// be in the fingerprint. See the plugin docs for the exact algorithm.
pub fn fingerprint(plugin_dir: &Path) -> io::Result<String> {
    if is_link(&std::fs::symlink_metadata(plugin_dir)?) {
        return Err(linked(&format!("{:?}", plugin_dir.to_string_lossy())));
    }
    let mut entries = Vec::new();
    collect(plugin_dir, "", &mut entries)?;
    // Relative paths are unique, so this orders by path bytes.
    entries.sort_unstable();
    let mut hash = Sha256::new();
    hash.update(FINGERPRINT_TAG);
    for (relative, path, tag) in entries {
        hash.update([tag]);
        put(&mut hash, relative.as_bytes());
        match tag {
            b'F' => put(&mut hash, &normalise(std::fs::read(&path)?)),
            b'H' => put(&mut hash, head_commit(&path).as_bytes()),
            _ => {}
        }
    }
    Ok(hex::encode(hash.finalize()))
}

/// Whether `meta`, read without following links, is a link: a symbolic link,
/// and on Windows any reparse point, a junction for one.
pub(super) fn is_link(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        meta.file_type().is_symlink() || meta.file_attributes() & REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// The error for a link at `path`.
pub(super) fn linked(path: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("{path} is a link; a plugin with a link cannot be verified"),
    )
}

type Entry = (String, PathBuf, u8);

fn collect(dir: &Path, prefix: &str, out: &mut Vec<Entry>) -> io::Result<()> {
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let name = item
            .file_name()
            .into_string()
            .map_err(|_| not_utf8("file name"))?;
        let top = prefix.is_empty();
        let relative = if top {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        // An entry's own metadata: a link is a link and is never followed.
        let meta = item.metadata()?;
        if is_link(&meta) {
            return Err(linked(&format!("{relative:?}")));
        }
        let kind = meta.file_type();
        if kind.is_file() && (LITTER.contains(&name.as_str()) || (top && name == ".disabled")) {
            continue;
        }
        if top && name == ".git" && kind.is_dir() {
            // Only the commit `HEAD` names: git's own bookkeeping changes on
            // every fetch, and nothing runs git in a plugin folder. Nothing in
            // the folder is a link, so reading `HEAD` and its branch stays inside.
            refuse_links(&item.path(), ".git")?;
            out.push((".git/HEAD".into(), item.path(), b'H'));
            continue;
        }
        let tag = if kind.is_dir() {
            b'D'
        } else if kind.is_file() {
            b'F'
        } else {
            b'O'
        };
        if tag == b'D' {
            collect(&item.path(), &relative, out)?;
        }
        out.push((relative, item.path(), tag));
    }
    Ok(())
}

/// An error naming the first link under `dir`, called `prefix` in messages.
fn refuse_links(dir: &Path, prefix: &str) -> io::Result<()> {
    for item in std::fs::read_dir(dir)? {
        let item = item?;
        let relative = format!("{prefix}/{}", item.file_name().to_string_lossy());
        let meta = item.metadata()?;
        if is_link(&meta) {
            return Err(linked(&format!("{relative:?}")));
        }
        if meta.is_dir() {
            refuse_links(&item.path(), &relative)?;
        }
    }
    Ok(())
}

/// The commit `HEAD` names, read without running git: the `HEAD` text itself
/// when it names no readable branch under `refs/`, and empty without `HEAD`.
pub(super) fn head_commit(git_dir: &Path) -> String {
    let head = std::fs::read_to_string(git_dir.join("HEAD")).unwrap_or_default();
    let head = head.trim();
    let Some(branch) = head.strip_prefix("ref: ").filter(|branch| {
        branch.starts_with("refs/")
            && Path::new(branch)
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
    }) else {
        return head.to_string();
    };
    let packed = || {
        let refs = std::fs::read_to_string(git_dir.join("packed-refs")).ok()?;
        refs.lines()
            .find_map(|line| Some(line.strip_suffix(branch)?.strip_suffix(' ')?.to_string()))
    };
    std::fs::read_to_string(git_dir.join(branch))
        .ok()
        .map(|commit| commit.trim().to_string())
        .or_else(packed)
        .unwrap_or_else(|| head.to_string())
}

fn put(hash: &mut Sha256, bytes: &[u8]) {
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

/// UTF-8 text without NUL bytes has CRLF turned into LF; other bytes stay raw.
fn normalise(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.contains(&0) {
        return bytes;
    }
    match String::from_utf8(bytes) {
        Ok(text) => text.replace("\r\n", "\n").into_bytes(),
        Err(error) => error.into_bytes(),
    }
}

/// Whether `path` is a folder, read without following a link.
pub fn plain_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !is_link(&meta))
}

/// Whether `path` is a regular file, read without following a link.
pub fn plain_file(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && !is_link(&meta))
}

/// Whether anything is at `path`, a link that leads nowhere included.
pub fn present(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Mark the plugin in `plugin_dir` disabled with a `.disabled` file. A plain
/// file already there is left as it is; a link there is replaced by a new,
/// empty file (the link, not what it leads to), and the plugin folder itself
/// must not be a link: nothing is written through one.
pub fn disable(plugin_dir: &Path) -> io::Result<()> {
    let folder = std::fs::symlink_metadata(plugin_dir)?;
    if !folder.is_dir() || is_link(&folder) {
        return Err(io::Error::other(format!(
            "{} is a link or not a folder",
            plugin_dir.display()
        )));
    }
    let marker = plugin_dir.join(".disabled");
    match std::fs::symlink_metadata(&marker) {
        Ok(found) if found.is_dir() => {
            return Err(io::Error::other(format!(
                "{} is a folder",
                marker.display()
            )))
        }
        // Already disabled: removing it first could leave the plugin enabled
        // if the create below failed.
        Ok(found) if !is_link(&found) => return Ok(()),
        Ok(_) => std::fs::remove_file(&marker)?,
        // Nothing there, or nothing readable: the create below reports it.
        Err(_) => {}
    }
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&marker)
        .map(drop)
}

/// The text of a file in a plugin folder, such as its manifest; a link is
/// refused, not followed.
pub fn read_text(path: &Path) -> io::Result<String> {
    if is_link(&std::fs::symlink_metadata(path)?) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} is a link and is not read", path.display()),
        ));
    }
    std::fs::read_to_string(path)
}

fn not_utf8(what: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{what} is not UTF-8"))
}
