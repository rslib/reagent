//! Helpers that several modules of the program share: the text of a run, its
//! session, the tool results that session recorded and whether a process is
//! gone.

use std::process::Output;

use serde_json::Value;

/// The stdout or stderr of a run, as text.
pub fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

/// Every non-empty stdout line of a `--json` run, parsed as JSON.
pub fn lines(output: &Output) -> Vec<Value> {
    text(&output.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("each line is one JSON object"))
        .collect()
}

/// The id of the session the start line of `lines` names.
pub fn session(lines: &[Value]) -> String {
    lines
        .iter()
        .find(|line| line["type"] == "start")
        .and_then(|line| line["session"].as_str())
        .expect("the start line names a session")
        .to_owned()
}

/// A test's home, which runs the binary with its own config and state.
pub trait Runs {
    /// Runs the binary in the work folder, with the home's config and state.
    async fn run(&self, args: &[&str]) -> Output;

    /// The tool results the session `id` recorded, in order: the `--json`
    /// line of a result carries no text.
    async fn tool_results(&self, id: &str) -> Vec<String> {
        let output = self.run(&["session", "cat", id]).await;
        assert!(
            output.status.success(),
            "exit {} stderr {}",
            output.status,
            text(&output.stderr)
        );
        text(&output.stdout)
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|line| line["role"] == "tool_result")
            .filter_map(|line| line["content"].as_str().map(str::to_owned))
            .collect()
    }
}

/// Whether the process `pid` is still there.
#[cfg(feature = "testing")]
pub async fn alive(pid: u32) -> bool {
    tokio::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await
        .is_ok_and(|status| status.success())
}

/// Whether the process `pid` is gone before `limit` runs out.
#[cfg(feature = "testing")]
pub async fn gone(pid: u32, limit: std::time::Duration) -> bool {
    let began = std::time::Instant::now();
    while began.elapsed() < limit {
        if !alive(pid).await {
            return true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    !alive(pid).await
}
