//! The key of a provider from `auth.toml`, or else from its config table.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use reagent_config::Secret;
use reagent_config::keys::{KeySource, Keys};

use crate::run::Source;

/// The longest a key command may run.
const CMD_WAIT: Duration = Duration::from_secs(10);

/// A key from a file and where it came from.
#[derive(Debug)]
pub(crate) struct FileKey {
    pub(crate) secret: Secret,
    pub(crate) source: Source,
}

/// The `auth.toml` of the global config folder; empty when there is none.
pub(crate) async fn load() -> Result<Keys, String> {
    let Some(dir) = reagent_config::global_dir() else {
        return Ok(Keys::default());
    };
    tokio::task::spawn_blocking(move || {
        reagent_config::keys::load(&reagent_config::keys::path(&dir))
    })
    .await
    .map_err(|error| error.to_string())?
}

/// The key of credential `id` from `auth.toml`, else the key of its config
/// table. Nothing is read or run when the named variable holds a key, which
/// comes first. A config key warns once per id, as it belongs in `auth.toml`.
pub(crate) async fn file_key(
    named: Option<&str>,
    id: Option<&str>,
    config: Option<&Secret>,
) -> Result<Option<FileKey>, String> {
    tokio::task::spawn_blocking(reagent_config::guarded::warm)
        .await
        .map_err(|error| error.to_string())?;
    if config.is_some() {
        warn_config_key(id.unwrap_or_default());
    }
    if named.is_some_and(|key| !key.is_empty()) {
        return Ok(None);
    }
    if let Some(id) = id {
        match load().await?.get(id) {
            Some(KeySource::Key(secret)) => {
                return Ok(Some(FileKey {
                    secret: secret.clone(),
                    source: Source::KeyFile(id.to_string()),
                }));
            }
            Some(KeySource::Cmd(argv)) => {
                return Ok(Some(FileKey {
                    secret: run_cached(id, argv).await?,
                    source: Source::KeyCmd(id.to_string()),
                }));
            }
            None => {}
        }
    }
    Ok(config.map(|secret| FileKey {
        secret: secret.clone(),
        source: Source::ConfigKey,
    }))
}

fn warn_config_key(id: &str) {
    static WARNED: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    let mut warned = WARNED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !warned.iter().any(|seen| seen == id) {
        warned.push(id.to_string());
        eprintln!(
            "reagent: the config of {id} holds an api_key; move it to [{id}] in auth.toml next to config.toml"
        );
    }
}

/// The key `argv` prints for `id`, run once per process: a provider switch
/// in a session reuses it.
async fn run_cached(id: &str, argv: &[String]) -> Result<Secret, String> {
    static RAN: OnceLock<Mutex<HashMap<String, Secret>>> = OnceLock::new();
    let ran = RAN.get_or_init(Mutex::default);
    let cached = ran
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(id)
        .cloned();
    if let Some(secret) = cached {
        return Ok(secret);
    }
    let secret = run(id, argv, CMD_WAIT).await?;
    ran.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(id.to_string(), secret.clone());
    Ok(secret)
}

/// Runs `argv` with no shell and takes its trimmed stdout as the key. Its
/// stderr is dropped and no error shows either stream, since both may hold
/// the key.
async fn run(id: &str, argv: &[String], wait: Duration) -> Result<Secret, String> {
    let fail =
        |why: &str| format!("auth.toml: [{id}]: the key command {why}; run it by hand to see why");
    let (program, rest) = argv.split_first().ok_or_else(|| fail("is empty"))?;
    let output = tokio::process::Command::new(program)
        .args(rest)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .output();
    let output = match tokio::time::timeout(wait, output).await {
        Ok(Ok(output)) => output,
        Ok(Err(error)) => return Err(fail(&format!("did not start ({})", error.kind()))),
        Err(_) => return Err(fail(&format!("ran over {} s", wait.as_secs()))),
    };
    if !output.status.success() {
        return Err(fail(&format!("failed ({})", output.status)));
    }
    let text =
        String::from_utf8(output.stdout).map_err(|_| fail("printed text that is not UTF-8"))?;
    let key = text.trim();
    if key.is_empty() {
        return Err(fail("printed nothing"));
    }
    Ok(Secret::from(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[tokio::test]
    async fn key_cmd_takes_the_trimmed_stdout() {
        let key = run("a", &argv(&["printf", "  sk-secret\\n"]), CMD_WAIT)
            .await
            .unwrap();
        assert_eq!(key.expose(), "sk-secret");
    }

    #[tokio::test]
    async fn key_cmd_runs_with_no_shell() {
        let key = run("a", &argv(&["printf", "%s", "$HOME;x"]), CMD_WAIT)
            .await
            .unwrap();
        assert_eq!(key.expose(), "$HOME;x");
    }

    #[tokio::test]
    async fn key_cmd_failures_name_the_id_and_never_the_output() {
        for (items, why) in [
            (
                &["sh", "-c", "echo sk-secret; echo sk-secret >&2; exit 3"][..],
                "failed",
            ),
            (&["sh", "-c", "echo sk-secret >&2"][..], "printed nothing"),
            (&["reagent-no-such-program"][..], "did not start"),
        ] {
            let error = run("acct", &argv(items), CMD_WAIT).await.unwrap_err();
            assert!(error.contains("[acct]") && error.contains(why), "{error}");
            assert!(!error.contains("sk-secret"), "{error}");
        }
    }

    #[tokio::test]
    async fn key_cmd_that_runs_too_long_is_stopped() {
        let started = std::time::Instant::now();
        let error = run("a", &argv(&["sleep", "20"]), Duration::from_millis(200))
            .await
            .unwrap_err();
        assert!(error.contains("ran over"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn file_key_named_variable_skips_the_file() {
        let config = Secret::from("sk-config");
        assert!(
            file_key(Some("sk-env"), Some("a"), Some(&config))
                .await
                .unwrap()
                .is_none()
        );
    }
}
