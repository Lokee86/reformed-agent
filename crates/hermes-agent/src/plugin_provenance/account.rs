//! How `verify` accounts for every recorded plugin.

use std::path::{Path, PathBuf};

use super::{files, fold, key, lexical, same, LoadedRecord, ProvenanceEntry};

/// How [`account`] reports one recorded plugin.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Accounted {
    /// One of the listed folders, which is checked and shown as a plugin.
    Listed,
    /// Its recorded path is not there.
    Missing,
    /// Its recorded path is there, but no scanned plugins folder listed it.
    NotListed,
    /// There, in another project's plugins folder: not checked by this run.
    OtherProject,
}

/// Every recorded plugin, each reported exactly once, so `verify` can give an
/// all-clear only when it has accounted for the whole record. `roots` are the
/// plugins folders scanned and `listed` the plugin folders listed in them.
///
/// In order: a plugin whose key is that of a listed folder is
/// [`Accounted::Listed`]; else one whose recorded path is not there, probed
/// without following a final link, is [`Accounted::Missing`], wherever it was
/// recorded; else one recorded in a `.hermes/plugins` folder that is none of
/// `roots` in any spelling is [`Accounted::OtherProject`], whose plugins this
/// run does not load; else it is [`Accounted::NotListed`]. Only `OtherProject`
/// passes `verify` unchecked. Whether a plugins folder still resolves, or how
/// it is spelt, never decides whether a plugin is reported: it can only keep
/// a plugin that is there from being taken for another project's.
pub fn account(
    record: &LoadedRecord,
    roots: &[PathBuf],
    listed: &[PathBuf],
) -> Vec<(PathBuf, ProvenanceEntry, Accounted)> {
    let Ok(record) = record else {
        return Vec::new();
    };
    let listed: Vec<String> = listed.iter().map(|folder| key(folder)).collect();
    let scanned: Vec<String> = roots
        .iter()
        .flat_map(|root| spellings(root))
        .map(|root| fold(&root.to_string_lossy()))
        .collect();
    record
        .plugins
        .iter()
        .map(|(folder, entry)| {
            let path = PathBuf::from(folder);
            let how = if listed.iter().any(|seen| same(seen, folder)) {
                Accounted::Listed
            } else if !files::present(&path) {
                Accounted::Missing
            } else if another_project(&path, &scanned) {
                Accounted::OtherProject
            } else {
                Accounted::NotListed
            };
            (path, entry.clone(), how)
        })
        .collect()
}

/// Whether `folder` is in a `.hermes/plugins` folder that is none of
/// `scanned`, folded spellings of the plugins folders scanned.
fn another_project(folder: &Path, scanned: &[String]) -> bool {
    let named = |path: Option<&Path>, name: &str| {
        path.and_then(Path::file_name)
            .is_some_and(|found| same(&found.to_string_lossy(), name))
    };
    let parent = folder.parent();
    named(parent, "plugins")
        && named(parent.and_then(Path::parent), ".hermes")
        && parent.is_some_and(|parent| {
            let parent = fold(&parent.to_string_lossy());
            !scanned
                .iter()
                .any(|root| Path::new(root) == Path::new(&parent))
        })
}

/// `root` as spelt, and spelt through each of its ancestors that resolves:
/// that ancestor resolved, then the rest of the path by name. A record key of
/// a plugin recorded in `root` starts with one of these unless a link on its
/// path has since changed; as spelt is the key where nothing resolves.
fn spellings(root: &Path) -> Vec<PathBuf> {
    let path = lexical(root);
    let resolved = path.ancestors().filter_map(|above| {
        let rest = path.strip_prefix(above).ok()?;
        let resolved = std::fs::canonicalize(above).ok()?;
        Some(if rest.as_os_str().is_empty() {
            resolved
        } else {
            resolved.join(rest)
        })
    });
    std::iter::once(path.clone()).chain(resolved).collect()
}
