//! End-to-end test: `--prompt <file>` reads the user's template at run start,
//! and a file that cannot be read stops the run before any request.
#![cfg(feature = "testing")]

use std::path::Path;

use tokio::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_reagent");

const SCRIPT: &str = r#"{"replies": [{"text": "done"}]}"#;

async fn run(tmp: &Path, prompt: &str) -> std::process::Output {
    let path = tmp.join("script.json");
    tokio::fs::write(&path, SCRIPT).await.expect("write script");
    let provider = format!("fake:{}", path.display());
    Command::new(BIN)
        // The user's real config must not change the test.
        .env("XDG_CONFIG_HOME", "/nonexistent/reagent-test-config")
        .env("XDG_STATE_HOME", tmp.join("state"))
        .args([
            "--json",
            "--provider",
            &provider,
            "--prompt",
            prompt,
            "-p",
            "hi",
        ])
        .current_dir(tmp)
        .env("ANTHROPIC_API_KEY", "test-key")
        .output()
        .await
        .expect("the binary runs")
}

#[tokio::test]
async fn a_prompt_file_runs_and_a_missing_one_exits_2() {
    let tmp = tempfile::tempdir().expect("temp dir");
    tokio::fs::write(tmp.path().join("paper.md"), "You write papers in {cwd}.")
        .await
        .expect("write prompt");
    let ok = run(tmp.path(), "./paper.md").await;
    assert!(
        ok.status.success(),
        "{}",
        String::from_utf8_lossy(&ok.stderr)
    );

    let missing = run(tmp.path(), "./none.md").await;
    assert_eq!(missing.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(stderr.contains("prompt file ./none.md"), "{stderr}");
}
