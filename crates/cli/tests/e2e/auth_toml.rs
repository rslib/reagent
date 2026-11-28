//! End-to-end tests of the API keys in `auth.toml`: each run points a provider
//! at a local server that records the request headers, so the key the server
//! got shows which source won. No real API is called and no key is printed.

use std::path::{Path, PathBuf};
use std::process::Output;

use tokio::process::Command;

use crate::provider::{CHAT_REPLY, serve};

const BIN: &str = env!("CARGO_BIN_EXE_reagent");

/// A temporary home with a config folder, a state folder and a work folder.
struct Home {
    root: tempfile::TempDir,
}

impl Home {
    async fn new() -> Self {
        let root = tempfile::tempdir().expect("a temp folder");
        for dir in ["config/reagent", "state/reagent", "work"] {
            tokio::fs::create_dir_all(root.path().join(dir))
                .await
                .expect("a folder");
        }
        Self { root }
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("config/reagent")
    }

    /// Writes `name` in the config folder, readable by you only.
    async fn private(&self, dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        tokio::fs::write(&path, text).await.expect("the file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .await
                .expect("the mode");
        }
        path
    }

    async fn run(&self, args: &[&str]) -> Output {
        self.run_with(args, &[]).await
    }

    async fn run_with(&self, args: &[&str], env: &[(&str, &str)]) -> Output {
        Command::new(BIN)
            .envs(env.iter().copied())
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("REAGENT_MODELS_DEV_URL", "http://127.0.0.1:1")
            .env_remove("REAGENT_PROFILE")
            .env_remove("OPENAI_API_KEY")
            .args(args)
            .current_dir(self.root.path().join("work"))
            .output()
            .await
            .expect("the binary runs")
    }
}

/// A config with one chat provider `name` per entry, each at `base`.
fn providers(base: &str, names: &[&str], extra: &str) -> String {
    let mut config = String::new();
    for name in names {
        config.push_str(&format!(
            "[providers.{name}]\nwire = \"openai-chat\"\nbase_url = \"{base}\"\n{extra}\n"
        ));
    }
    config
}

/// Runs `--model <name>/m` against a fresh server and gives the key the
/// server got and the run's stderr.
async fn key_of(home: &Home, name: &str, config: impl Fn(&str) -> String) -> (String, String) {
    key_with(home, name, &[], config).await
}

/// [`key_of`] with `env` set for the run.
async fn key_with(
    home: &Home,
    name: &str,
    env: &[(&str, &str)],
    config: impl Fn(&str) -> String,
) -> (String, String) {
    let (base, recorded) = serve(CHAT_REPLY).await;
    home.private(&home.config(), "config.toml", &config(&base))
        .await;
    let model = format!("{name}/m");
    let output = home.run_with(&["--model", &model, "-p", "hi"], env).await;
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "exit {} stderr {stderr}",
        output.status
    );
    let recorded = recorded.await.expect("the server recorded the request");
    let key = recorded
        .header("authorization")
        .and_then(|value| value.strip_prefix("Bearer "))
        .unwrap_or_default()
        .to_string();
    for secret in [
        "sk-file-",
        "sk-cmd-",
        "sk-config-",
        "sk-home-",
        "sk-work-",
        "sk-env-",
    ] {
        assert!(!stderr.contains(secret), "{stderr}");
        assert!(!String::from_utf8_lossy(&output.stdout).contains(secret));
    }
    (key, stderr)
}

#[tokio::test]
async fn auth_toml_key_signs_in_and_names_its_source() {
    let home = Home::new().await;
    home.private(&home.config(), "auth.toml", "[work]\nkey = \"sk-file-1\"\n")
        .await;
    let (key, stderr) = key_of(&home, "work", |base| providers(base, &["work"], "")).await;
    assert_eq!(key, "sk-file-1");
    assert!(stderr.contains("auth.toml [work]"), "{stderr}");
}

#[tokio::test]
async fn auth_toml_cmd_prints_the_key() {
    let home = Home::new().await;
    home.private(
        &home.config(),
        "auth.toml",
        "[work]\ncmd = [\"printf\", \"%s\\n\", \"sk-cmd-1\"]\n",
    )
    .await;
    let (key, stderr) = key_of(&home, "work", |base| providers(base, &["work"], "")).await;
    assert_eq!(key, "sk-cmd-1");
    assert!(stderr.contains("auth.toml cmd [work]"), "{stderr}");
}

#[tokio::test]
async fn auth_toml_two_accounts_keep_their_own_keys() {
    let home = Home::new().await;
    home.private(
        &home.config(),
        "auth.toml",
        "[acct-home]\nkey = \"sk-home-1\"\n[acct-work]\nkey = \"sk-work-1\"\n",
    )
    .await;
    let both = |base: &str| providers(base, &["acct-home", "acct-work"], "");
    assert_eq!(key_of(&home, "acct-home", both).await.0, "sk-home-1");
    assert_eq!(key_of(&home, "acct-work", both).await.0, "sk-work-1");
}

#[tokio::test]
async fn auth_toml_key_beats_a_config_key_which_warns() {
    let home = Home::new().await;
    home.private(&home.config(), "auth.toml", "[work]\nkey = \"sk-file-2\"\n")
        .await;
    let (key, stderr) = key_of(&home, "work", |base| {
        providers(base, &["work"], "api_key = \"sk-config-2\"\n")
    })
    .await;
    assert_eq!(key, "sk-file-2");
    assert!(stderr.contains("holds an api_key"), "{stderr}");
}

/// The variable a table names wins, and the config key still warns.
#[tokio::test]
async fn auth_toml_config_key_warns_when_a_variable_wins() {
    let home = Home::new().await;
    let (key, stderr) = key_with(
        &home,
        "work",
        &[("REAGENT_TEST_AUTH_KEY", "sk-env-1")],
        |base| {
            providers(
                base,
                &["work"],
                "api_key_env = \"REAGENT_TEST_AUTH_KEY\"\napi_key = \"sk-config-3\"\n",
            )
        },
    )
    .await;
    assert_eq!(key, "sk-env-1");
    assert!(stderr.contains("holds an api_key"), "{stderr}");
}

#[tokio::test]
async fn auth_toml_key_beats_a_saved_session() {
    let home = Home::new().await;
    home.private(&home.config(), "auth.toml", "[work]\nkey = \"sk-file-3\"\n")
        .await;
    let session = concat!(
        "{\"work\":{\"type\":\"device\",\"provider\":\"radius\",\"client_id\":\"c\",",
        "\"token_url\":\"http://127.0.0.1:1/token\",\"access\":\"access-1\",",
        "\"refresh\":\"refresh-1\",\"expires_at\":1800000000}}"
    );
    home.private(
        &home.root.path().join("state/reagent"),
        "auth.json",
        session,
    )
    .await;
    let (key, stderr) = key_of(&home, "work", |base| providers(base, &["work"], "")).await;
    assert_eq!(key, "sk-file-3");
    assert!(stderr.contains("auth.toml [work]"), "{stderr}");
}

/// The `read` tool refuses `auth.toml` through a link in the work folder.
#[cfg(all(unix, feature = "testing"))]
#[tokio::test]
async fn auth_toml_read_through_a_link_is_refused() {
    let home = Home::new().await;
    let secret = home
        .private(&home.config(), "auth.toml", "[work]\nkey = \"sk-file-4\"\n")
        .await;
    let work = home.root.path().join("work");
    tokio::fs::symlink(&secret, work.join("link"))
        .await
        .expect("the link");
    let script = serde_json::json!({ "replies": [
        { "text": "reading", "calls": [ { "name": "read", "arguments": { "path": "link" } } ] },
        { "text": "done" }
    ]});
    let path = home.root.path().join("script.json");
    tokio::fs::write(&path, script.to_string())
        .await
        .expect("the script");
    let provider = format!("fake:{}", path.display());
    let output = home
        .run(&["--json", "--provider", &provider, "-p", "go"])
        .await;
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("holds reagent's secrets"), "{stdout}");
    assert!(!stdout.contains("sk-file-4"), "{stdout}");
}

/// A `--header` flag replaces a config header of the same name.
#[tokio::test]
async fn auth_toml_header_flag_beats_a_config_header() {
    let home = Home::new().await;
    let (base, recorded) = serve(CHAT_REPLY).await;
    let config = providers(
        &base,
        &["work"],
        "api_key_env = \"REAGENT_TEST_AUTH_KEY\"\n[providers.work.headers]\nx-team = \"config\"\n",
    );
    home.private(&home.config(), "config.toml", &config).await;
    let output = home
        .run_with(
            &["--model", "work/m", "--header", "x-team:flag", "-p", "hi"],
            &[("REAGENT_TEST_AUTH_KEY", "sk-env-2")],
        )
        .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let recorded = recorded.await.expect("the server recorded the request");
    assert_eq!(recorded.header("x-team"), Some("flag"));
}

/// Headers from `auth.toml`, as text and from a command, reach the server.
/// They beat a config header of the same name and lose to a flag.
#[tokio::test]
async fn auth_toml_headers_reach_the_server() {
    let home = Home::new().await;
    home.private(
        &home.config(),
        "auth.toml",
        concat!(
            "[work]\nkey = \"sk-file-5\"\n",
            "[work.headers]\n",
            "x-goog-api-key = \"sk-header-1\"\n",
            "x-cmd-token = { cmd = [\"printf\", \"%s\", \"sk-header-2\"] }\n",
            "x-team = \"file\"\n",
            "x-flag = \"file\"\n",
        ),
    )
    .await;
    let (base, recorded) = serve(CHAT_REPLY).await;
    let config = providers(
        &base,
        &["work"],
        "[providers.work.headers]\nx-team = \"config\"\n",
    );
    home.private(&home.config(), "config.toml", &config).await;
    let output = home
        .run(&["--model", "work/m", "--header", "x-flag:flag", "-p", "hi"])
        .await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("sk-header-"), "{stderr}");
    let recorded = recorded.await.expect("the server recorded the request");
    assert_eq!(recorded.header("authorization"), Some("Bearer sk-file-5"));
    assert_eq!(recorded.header("x-goog-api-key"), Some("sk-header-1"));
    assert_eq!(recorded.header("x-cmd-token"), Some("sk-header-2"));
    assert_eq!(recorded.header("x-team"), Some("file"));
    assert_eq!(recorded.header("x-flag"), Some("flag"));
}

/// When the named variable holds the key, the key command of `auth.toml`
/// does not run, and a reserved header name fails before its command runs.
#[tokio::test]
async fn auth_toml_commands_that_must_not_run() {
    let home = Home::new().await;
    let marker = home.root.path().join("ran");
    let touch = format!("[\"touch\", \"{}\"]", marker.display());
    home.private(
        &home.config(),
        "auth.toml",
        &format!("[work]\ncmd = {touch}\n"),
    )
    .await;
    let (key, _) = key_with(
        &home,
        "work",
        &[("REAGENT_TEST_AUTH_KEY", "sk-env-3")],
        |base| providers(base, &["work"], "api_key_env = \"REAGENT_TEST_AUTH_KEY\"\n"),
    )
    .await;
    assert_eq!(key, "sk-env-3");
    assert!(!tokio::fs::try_exists(&marker).await.unwrap());

    home.private(
        &home.config(),
        "auth.toml",
        &format!(
            "[work]\nkey = \"sk-file-6\"\n[work.headers]\nauthorization = {{ cmd = {touch} }}\n"
        ),
    )
    .await;
    let output = home.run(&["--model", "work/m", "-p", "hi"]).await;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success());
    assert!(stderr.contains("reserved header name"), "{stderr}");
    assert!(!tokio::fs::try_exists(&marker).await.unwrap());
}
