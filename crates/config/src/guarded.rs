//! The files that hold secrets, which reagent's own file tools refuse:
//! `auth.toml`, `auth.json` and `mcp-auth.json`.
//!
//! A file is known by its device and inode, so a symlink or another spelling
//! of its path finds it too. A rename gives a file a new inode, so the writers
//! of these files call [`guard`] after each one. A file that another program
//! replaces while reagent runs is known again only at the next start.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

#[derive(Default)]
struct Known {
    /// The device and inode of each file.
    ids: Vec<(u64, u64)>,
    /// The path of each file as reagent names it, resolved only where a
    /// caller needs it, so the first check costs one stat per file.
    paths: Vec<PathBuf>,
}

fn known() -> &'static Mutex<Known> {
    static KNOWN: OnceLock<Mutex<Known>> = OnceLock::new();
    KNOWN.get_or_init(|| {
        let mut known = Known::default();
        let config = crate::global_dir().map(|dir| crate::keys::path(&dir));
        let state = crate::auth::dir_quiet();
        let files = config.into_iter().chain(
            state
                .iter()
                .flat_map(|dir| [crate::auth::path(dir), dir.join("mcp-auth.json")]),
        );
        for file in files {
            add(&mut known, &file);
        }
        Mutex::new(known)
    })
}

#[expect(
    clippy::disallowed_methods,
    reason = "runs inside a blocking job: a tool's, or the one that calls `warm`"
)]
fn add(known: &mut Known, file: &Path) {
    let Ok(metadata) = std::fs::metadata(file) else {
        return;
    };
    if let Some(id) = id_of(&metadata)
        && !known.ids.contains(&id)
    {
        known.ids.push(id);
    }
    if !known.paths.iter().any(|path| path == file) {
        known.paths.push(file.to_path_buf());
    }
}

/// The resolved path of each guarded file that is still there.
#[expect(
    clippy::disallowed_methods,
    reason = "runs inside the blocking job of a tool or before the runtime starts"
)]
fn resolved() -> Vec<PathBuf> {
    let paths = known()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .paths
        .clone();
    paths
        .iter()
        .filter_map(|path| std::fs::canonicalize(path).ok())
        .collect()
}

#[cfg(unix)]
fn id_of(metadata: &std::fs::Metadata) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn id_of(_: &std::fs::Metadata) -> Option<(u64, u64)> {
    None
}

/// Finds the guarded files now, so a later check takes only the lock. Call it
/// in a blocking job before the first check from async code.
pub fn warm() {
    known();
}

/// Adds `file` to the guarded files, as it is now on disk. Call it after each
/// write of a file that holds secrets.
pub fn guard(file: &Path) {
    add(
        &mut known().lock().unwrap_or_else(PoisonError::into_inner),
        file,
    );
}

/// Whether the file of `metadata`, from an open handle or a stat that follows
/// links, is one that holds secrets.
pub fn holds_secrets(metadata: &std::fs::Metadata) -> bool {
    id_of(metadata).is_some_and(|id| {
        known()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .ids
            .contains(&id)
    })
}

/// The guarded files whose resolved path is under `root`, which must be a
/// resolved path too, as paths relative to it. A walk that does not follow
/// links meets a guarded file only at one of these.
pub fn under(root: &Path) -> Vec<PathBuf> {
    resolved()
        .iter()
        .filter_map(|path| path.strip_prefix(root).ok().map(Path::to_path_buf))
        .collect()
}

/// Whether the last part of any of `rels` is the name of a guarded file, a
/// test with no syscall before a walk resolves its root.
pub fn any_named<'a>(mut rels: impl Iterator<Item = &'a str>) -> bool {
    let known = known().lock().unwrap_or_else(PoisonError::into_inner);
    rels.any(|rel| {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        known
            .paths
            .iter()
            .any(|path| path.file_name().is_some_and(|file| file == name))
    })
}

/// Drops each of `items` whose inode, as `ino` gives it, is the inode of a
/// guarded file. A directory entry gives its inode with no stat. A match on
/// another device only leaves a file out of a search.
pub fn retain_unguarded<T>(items: &mut Vec<T>, ino: impl Fn(&T) -> u64) {
    let known = known().lock().unwrap_or_else(PoisonError::into_inner);
    if known.ids.is_empty() {
        return;
    }
    items.retain(|item| {
        let ino = ino(item);
        !known.ids.iter().any(|&(_, guarded)| guarded == ino)
    });
}

/// The resolved path of each guarded file, for a sandbox that hides them.
pub fn files() -> Vec<PathBuf> {
    resolved()
}

/// The error a tool gives for a file that holds secrets.
pub fn refusal(path: &Path) -> String {
    format!(
        "{} holds reagent's secrets, so reagent's tools do not read or write it",
        path.display()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::disallowed_methods,
        reason = "a test makes its files before any runtime"
    )]
    #[test]
    fn guarded_finds_a_file_through_a_symlink_and_by_its_path() {
        let tmp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(tmp.path()).unwrap();
        let secret = root.join("secret.toml");
        let plain = root.join("plain.toml");
        std::fs::write(&secret, "k").unwrap();
        std::fs::write(&plain, "k").unwrap();
        guard(&secret);
        #[cfg(unix)]
        {
            let link = root.join("link");
            std::os::unix::fs::symlink(&secret, &link).unwrap();
            assert!(holds_secrets(&std::fs::metadata(&link).unwrap()));
            assert!(holds_secrets(&std::fs::metadata(&secret).unwrap()));
        }
        assert!(!holds_secrets(&std::fs::metadata(&plain).unwrap()));
        assert_eq!(under(&root), [PathBuf::from("secret.toml")]);
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "a test makes its files before any runtime"
    )]
    #[cfg(unix)]
    #[test]
    fn guarded_follows_a_rename_after_guard() {
        let tmp = tempfile::tempdir().unwrap();
        let secret = tmp.path().join("auth.json");
        std::fs::write(&secret, "old").unwrap();
        guard(&secret);
        let temp = tmp.path().join("auth.json.tmp");
        std::fs::write(&temp, "new").unwrap();
        std::fs::rename(&temp, &secret).unwrap();
        guard(&secret);
        assert!(holds_secrets(&std::fs::metadata(&secret).unwrap()));
    }
}
