//! End-to-end tests of `bash` background jobs and the `job` tool, which a run
//! offers with `--tools +job`.
//!
//! These tests drive the binary with a scripted fake provider, so they exist
//! only when the `testing` feature is on.
#![cfg(feature = "testing")]

use std::path::PathBuf;
use std::process::Output;
use std::time::Duration;

use serde_json::Value;
use tokio::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_reagent");

/// A temporary home with a work folder, a config folder and a state folder.
struct Home {
    root: tempfile::TempDir,
}

impl Home {
    async fn new(config: &str) -> Self {
        let root = tempfile::tempdir().expect("a temp folder");
        let reagent = root.path().join("config").join("reagent");
        tokio::fs::create_dir_all(&reagent)
            .await
            .expect("the config folder");
        tokio::fs::write(reagent.join("config.toml"), config)
            .await
            .expect("the config");
        tokio::fs::create_dir_all(root.path().join("work"))
            .await
            .expect("the work folder");
        Self { root }
    }

    fn work(&self) -> PathBuf {
        self.root.path().join("work")
    }

    async fn run(&self, args: &[&str]) -> Output {
        Command::new(BIN)
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_STATE_HOME", self.root.path().join("state"))
            .env("REAGENT_MODELS_DEV_URL", "http://127.0.0.1:1")
            .env_remove("REAGENT_PROFILE")
            .args(args)
            .current_dir(self.work())
            .output()
            .await
            .expect("the binary runs")
    }

    /// Runs a `-p` run of `script` with `--tools +job` and `--json`.
    async fn run_script(&self, script: &Value) -> Output {
        let path = self.root.path().join("script.json");
        tokio::fs::write(&path, script.to_string())
            .await
            .expect("the script");
        let provider = format!("fake:{}", path.display());
        let output = self
            .run(&[
                "--json",
                "--provider",
                &provider,
                "--tools",
                "+job",
                "-p",
                "go",
            ])
            .await;
        assert!(
            output.status.success(),
            "exit {} stderr {}",
            output.status,
            text(&output.stderr)
        );
        output
    }

    /// The text of each tool result of the run `output` printed, from its
    /// journal: the `--json` line of a result carries no text.
    async fn tool_results(&self, output: &Output) -> Vec<String> {
        let id = text(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|line| line["type"] == "start")
            .and_then(|line| line["session"].as_str().map(str::to_owned))
            .expect("the session of the run");
        let log = self.run(&["session", "cat", &id]).await;
        assert!(log.status.success(), "{}", text(&log.stderr));
        text(&log.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["role"] == "tool_result")
            .filter_map(|line| line["content"].as_str().map(str::to_owned))
            .collect()
    }
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Whether `pid` is gone, asked with `kill -0` for a while.
async fn gone(pid: &str) -> bool {
    for _ in 0..200 {
        let alive = Command::new("kill")
            .args(["-0", pid])
            .output()
            .await
            .is_ok_and(|output| output.status.success());
        if !alive {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    false
}

/// The model starts a job, waits on it with `until`, and reads the line it
/// waited for in the result. With the sandbox on auto the job starts through
/// the sandbox helper where it can start.
#[tokio::test]
async fn cli_job_waits_until_a_background_line() {
    for config in ["", "[sandbox]\nmode = \"auto\"\n"] {
        let home = Home::new(config).await;
        let script = serde_json::json!({ "replies": [
            { "text": "starting", "calls": [
                { "name": "bash", "arguments": { "command": "sleep 1; echo ready", "background": true } }
            ]},
            { "text": "waiting", "calls": [
                { "name": "job", "arguments": { "id": 1, "until": "^ready$", "wait_s": 30 } }
            ]},
            { "text": "done" }
        ]});
        let output = home.run_script(&script).await;
        let results = home.tool_results(&output).await;
        assert_eq!(results.len(), 2, "{config}: {results:?}");
        assert!(
            results[0].starts_with("job 1 started (pid "),
            "{config}: {}",
            results[0]
        );
        let waited = &results[1];
        assert!(
            waited.starts_with("job 1: matched; running for ")
                || waited.starts_with("job 1: exit code 0 after "),
            "{config}: {waited}"
        );
        assert!(waited.ends_with("\nready"), "{config}: {waited}");
        assert!(!waited.contains("job started"), "{config}: {waited}");
    }
}

/// A job that still runs when the run ends is stopped with its children, and
/// the run says so.
#[tokio::test]
async fn cli_job_run_end_stops_a_live_job() {
    let home = Home::new("").await;
    let pid_file = home.work().join("pid");
    let script = serde_json::json!({ "replies": [
        { "text": "starting", "calls": [
            { "name": "bash", "arguments": {
                "command": "sleep 60 & echo $! > pid; echo started; wait",
                "background": true
            } }
        ]},
        { "text": "waiting", "calls": [
            { "name": "job", "arguments": { "id": 1, "until": "started", "wait_s": 30 } }
        ]},
        { "text": "done" }
    ]});
    let output = home.run_script(&script).await;
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("reagent: job 1 was stopped at run end"),
        "{stderr}"
    );
    let pid = tokio::fs::read_to_string(&pid_file)
        .await
        .expect("the job wrote its child's pid");
    assert!(gone(pid.trim()).await, "the job's child outlived the run");
}
