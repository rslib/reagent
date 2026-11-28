//! `auth.toml`: the API keys of the providers, kept apart from `config.toml`
//! so a tool that reads the settings does not see them.
//!
//! One table per credential id, the provider's `login` or else its name:
//!
//! ```toml
//! [openai-work]
//! key = "sk-..."
//!
//! [anthropic]
//! cmd = ["doot", "decrypt-entries", "-q", "anthropic"]
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::{Secret, Text, parse_error, read_text};

/// Where one credential comes from.
#[derive(Debug, Clone, PartialEq)]
pub enum KeySource {
    /// The key as written.
    Key(Secret),
    /// A program and its arguments, run with no shell, that print the key.
    Cmd(Vec<String>),
}

/// The credentials of `auth.toml`, by id.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Keys {
    by_id: BTreeMap<String, KeySource>,
}

impl Keys {
    /// The credential saved under `id`.
    pub fn get(&self, id: &str) -> Option<&KeySource> {
        self.by_id.get(id)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    key: Option<Secret>,
    cmd: Option<Vec<String>>,
}

/// The `auth.toml` of the config folder `dir`.
pub fn path(dir: &Path) -> PathBuf {
    dir.join("auth.toml")
}

/// Reads `path`; a missing file holds no credential. A file that group or
/// others may read is refused, and no error shows a key.
pub fn load(path: &Path) -> Result<Keys, String> {
    let Some(Text { text, shared }) = read_text(path)? else {
        return Ok(Keys::default());
    };
    // A file made after the start is a secret file from its first read on.
    crate::guarded::guard(path);
    if shared {
        return Err(format!(
            "{0}: holds API keys, so only you may read it; run chmod 600 {0}",
            path.display()
        ));
    }
    let entries: BTreeMap<String, Entry> =
        toml::from_str(&text).map_err(|error| parse_error(path, &text, &error))?;
    let mut by_id = BTreeMap::new();
    for (id, entry) in entries {
        let source = match (entry.key, entry.cmd) {
            (Some(key), None) => KeySource::Key(key),
            (None, Some(cmd)) if cmd.first().is_some_and(|program| !program.is_empty()) => {
                KeySource::Cmd(cmd)
            }
            (None, Some(_)) => {
                return Err(format!(
                    "{}: [{id}]: cmd needs a program as its first item",
                    path.display()
                ));
            }
            _ => {
                return Err(format!(
                    "{}: [{id}]: needs one of key or cmd",
                    path.display()
                ));
            }
        };
        by_id.insert(id, source);
    }
    Ok(Keys { by_id })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        clippy::disallowed_methods,
        reason = "a test writes its file before any runtime"
    )]
    fn write(dir: &Path, text: &str, mode: u32) -> PathBuf {
        let path = path(dir);
        std::fs::write(&path, text).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = mode;
        path
    }

    #[test]
    fn keys_reads_a_key_and_a_command_by_id() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write(
            tmp.path(),
            "[openai-work]\nkey = \"sk-work\"\n\n[anthropic]\ncmd = [\"doot\", \"x\"]\n",
            0o600,
        );
        let keys = load(&path).unwrap();
        assert_eq!(
            keys.get("openai-work"),
            Some(&KeySource::Key(Secret::from("sk-work")))
        );
        assert_eq!(
            keys.get("anthropic"),
            Some(&KeySource::Cmd(vec!["doot".into(), "x".into()]))
        );
        assert_eq!(keys.get("openai-home"), None);
    }

    /// A file made while reagent runs is guarded from its first read on.
    #[expect(
        clippy::disallowed_methods,
        reason = "a test reads its file before any runtime"
    )]
    #[test]
    fn keys_file_is_guarded_once_read() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write(tmp.path(), "[a]\nkey = \"sk-secret\"\n", 0o600);
        load(&path).unwrap();
        assert!(crate::guarded::holds_secrets(
            &std::fs::metadata(&path).unwrap()
        ));
    }

    #[test]
    fn keys_missing_file_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        assert_eq!(load(&path(tmp.path())).unwrap(), Keys::default());
    }

    #[cfg(unix)]
    #[test]
    fn keys_file_others_may_read_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write(tmp.path(), "[a]\nkey = \"sk-secret\"\n", 0o644);
        let error = load(&path).unwrap_err();
        assert!(error.contains("chmod 600"), "{error}");
        assert!(!error.contains("sk-secret"), "{error}");
    }

    #[test]
    fn keys_entry_needs_exactly_one_source() {
        let tmp = tempfile::tempdir().unwrap();
        for text in [
            "[a]\nkey = \"sk-secret\"\ncmd = [\"x\"]\n",
            "[a]\n",
            "[a]\ncmd = []\n",
            "[a]\ncmd = [\"\"]\n",
        ] {
            let path = write(tmp.path(), text, 0o600);
            let error = load(&path).unwrap_err();
            assert!(error.contains("[a]"), "{error}");
            assert!(!error.contains("sk-secret"), "{error}");
        }
    }

    #[test]
    fn keys_errors_never_show_a_value() {
        let tmp = tempfile::tempdir().unwrap();
        for text in [
            "[a]\nkey = \"sk-secret\"\ntoken = \"sk-secret\"\n",
            "[a]\nkey = [\"sk-secret\"]\n",
            "[a]\nkey = \"sk-secret\n",
            "[a]\ncmd = \"x, expected sk-secret\"\n",
        ] {
            let path = write(tmp.path(), text, 0o600);
            let error = load(&path).unwrap_err();
            assert!(!error.contains("sk-secret"), "{text}: {error}");
        }
    }

    #[test]
    fn keys_debug_hides_the_key() {
        let source = KeySource::Key(Secret::from("sk-secret"));
        assert!(!format!("{source:?}").contains("sk-secret"));
    }
}
