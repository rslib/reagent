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
//!
//! [gemini.headers]
//! x-goog-api-key = { cmd = ["doot", "decrypt-entries", "-q", "gemini"] }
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
    by_id: BTreeMap<String, Credential>,
}

/// One table of `auth.toml`.
#[derive(Debug, Default, Clone, PartialEq)]
struct Credential {
    key: Option<KeySource>,
    /// Request headers by name, in name order.
    headers: Vec<(String, KeySource)>,
}

impl Keys {
    /// The key saved under `id`.
    pub fn get(&self, id: &str) -> Option<&KeySource> {
        self.by_id.get(id)?.key.as_ref()
    }

    /// The request headers saved under `id`, by name.
    pub fn headers(&self, id: &str) -> &[(String, KeySource)] {
        self.by_id
            .get(id)
            .map_or(&[], |credential| credential.headers.as_slice())
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    key: Option<Secret>,
    cmd: Option<Vec<String>>,
    headers: Option<BTreeMap<String, Header>>,
}

/// A header value: the text, or a command that prints it.
#[derive(Deserialize)]
#[serde(untagged, expecting = "a text or { cmd = [...] }")]
enum Header {
    Text(Secret),
    Cmd {
        #[serde(rename = "cmd")]
        argv: Vec<String>,
    },
}

/// `argv` when its first item names a program.
fn program(argv: Vec<String>) -> Option<Vec<String>> {
    argv.first()
        .is_some_and(|program| !program.is_empty())
        .then_some(argv)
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
    let no_program = |id: &str, what: &str| {
        format!(
            "{}: [{id}]: {what} needs a program as its first item",
            path.display()
        )
    };
    for (id, entry) in entries {
        let key = match (entry.key, entry.cmd) {
            (Some(key), None) => Some(KeySource::Key(key)),
            (None, Some(cmd)) => Some(KeySource::Cmd(
                program(cmd).ok_or_else(|| no_program(&id, "cmd"))?,
            )),
            (None, None) if entry.headers.is_some() => None,
            _ => {
                return Err(format!(
                    "{}: [{id}]: needs one of key or cmd, or headers",
                    path.display()
                ));
            }
        };
        let mut headers = Vec::new();
        for (name, header) in entry.headers.unwrap_or_default() {
            let source = match header {
                Header::Text(text) => KeySource::Key(text),
                Header::Cmd { argv } => KeySource::Cmd(
                    program(argv).ok_or_else(|| no_program(&id, &format!("header {name}")))?,
                ),
            };
            headers.push((name, source));
        }
        by_id.insert(id, Credential { key, headers });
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
    fn keys_reads_headers_as_text_or_a_command() {
        let tmp = tempfile::tempdir().unwrap();
        let path = write(
            tmp.path(),
            concat!(
                "[gemini.headers]\n",
                "x-goog-api-key = \"sk-header\"\n",
                "x-team = { cmd = [\"doot\", \"team\"] }\n",
                "[work]\nkey = \"sk-work\"\n",
            ),
            0o600,
        );
        let keys = load(&path).unwrap();
        assert_eq!(keys.get("gemini"), None);
        assert_eq!(
            keys.headers("gemini"),
            [
                (
                    "x-goog-api-key".to_string(),
                    KeySource::Key(Secret::from("sk-header"))
                ),
                (
                    "x-team".to_string(),
                    KeySource::Cmd(vec!["doot".into(), "team".into()])
                ),
            ]
        );
        assert!(keys.headers("work").is_empty());
        assert!(keys.headers("none").is_empty());
    }

    #[test]
    fn keys_header_errors_name_the_header_and_never_a_value() {
        let tmp = tempfile::tempdir().unwrap();
        for text in [
            "[a.headers]\nx-k = { cmd = [] }\n",
            "[a.headers]\nx-k = { cmd = [\"\"] }\n",
            "[a.headers]\nx-k = [\"sk-secret\"]\n",
            "[a.headers]\nx-k = { key = \"sk-secret\" }\n",
        ] {
            let path = write(tmp.path(), text, 0o600);
            let error = load(&path).unwrap_err();
            assert!(
                error.contains("[a]") || error.contains("auth.toml:2:"),
                "{text}: {error}"
            );
            assert!(!error.contains("sk-secret"), "{text}: {error}");
        }
    }

    #[test]
    fn keys_debug_hides_the_key() {
        let source = KeySource::Key(Secret::from("sk-secret"));
        assert!(!format!("{source:?}").contains("sk-secret"));
    }
}
