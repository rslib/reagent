//! The tool list each server sent last, saved so a later run can describe the
//! server's tools before the server answers.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use reagent_config::{McpServer, McpTransport};

use crate::client::{Tool, save_tools, saved_tools};

/// The file of server `name` in `dir`.
pub(crate) fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.json"))
}

/// What the saved list must have been written for: a hash of how the server
/// is reached, so a changed URL or command never reuses an old list. Only a
/// hash is written, since an argument may hold a secret.
pub(crate) fn source(server: &McpServer) -> String {
    let mut text = String::new();
    match &server.transport {
        McpTransport::Stdio {
            command, args, cwd, ..
        } => {
            text.push_str("stdio\0");
            text.push_str(command);
            for arg in args {
                text.push('\0');
                text.push_str(arg);
            }
            text.push('\0');
            if let Some(cwd) = cwd {
                text.push_str(&cwd.to_string_lossy());
            }
        }
        McpTransport::Http { url, .. } => {
            text.push_str("http\0");
            text.push_str(url);
        }
    }
    format!("{:016x}", fnv64(text.as_bytes()))
}

/// The saved tools of the server at `path`, when the file holds a list for
/// `source`.
pub(crate) async fn read(path: &Path, source: &str) -> Option<Arc<[Tool]>> {
    let bytes = tokio::fs::read(path).await.ok()?;
    saved_tools(&bytes, source).map(Into::into)
}

/// Saves `tools` for `source` at `path`; a failure only costs the next run its
/// head start, so it is dropped.
pub(crate) async fn write(path: &Path, source: &str, tools: &[Tool]) {
    let Some(dir) = path.parent() else {
        return;
    };
    if tokio::fs::create_dir_all(dir).await.is_err() {
        return;
    }
    // A run reading the file never sees half a list.
    let temp = path.with_extension(format!("json.{}", std::process::id()));
    if tokio::fs::write(&temp, save_tools(tools, source))
        .await
        .is_err()
    {
        return;
    }
    if tokio::fs::rename(&temp, path).await.is_err() {
        let _ = tokio::fs::remove_file(&temp).await;
    }
}

/// The 64-bit FNV-1a hash of `bytes`.
fn fnv64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}
