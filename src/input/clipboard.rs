use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);
const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_millis(500);

/// Best-effort read of the current clipboard as text (`wl-paste --no-newline` on Wayland,
/// `xclip -selection clipboard -o` on X11). Returns `None` on any failure, timeout, or
/// non-UTF-8 / non-text content so callers can simply skip restoring.
pub async fn read_text() -> Option<String> {
    let (program, args): (&str, &[&str]) = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        ("wl-paste", &["--no-newline"])
    } else if std::env::var_os("DISPLAY").is_some() {
        ("xclip", &["-selection", "clipboard", "-o"])
    } else {
        ("wl-paste", &["--no-newline"])
    };
    let output = tokio::time::timeout(
        CLIPBOARD_READ_TIMEOUT,
        Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout).ok()
}

/// Copy UTF-8 text into the active desktop clipboard (`wl-copy` on Wayland, `xclip` on X11).
///
/// `wl-copy` forks a background daemon to serve Wayland selection offers; redirecting
/// stdout/stderr to `Stdio::null()` ensures we don't block waiting for the child's
/// background daemon to close inherited pipes.
pub async fn copy_text(text: &str) -> Result<()> {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        copy_with_command("wl-copy", &[], text).await
    } else if std::env::var_os("DISPLAY").is_some() {
        copy_with_command("xclip", &["-selection", "clipboard"], text).await
    } else {
        copy_with_command("wl-copy", &[], text).await
    }
}

async fn copy_with_command(program: &str, args: &[&str], text: &str) -> Result<()> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("Failed to spawn `{program}`"))?;

    let write_and_wait = async {
        if let Some(mut stdin) = child.stdin.take() {
            if let Err(err) = stdin.write_all(text.as_bytes()).await {
                let _ = child.wait().await;
                return Err(err)
                    .with_context(|| format!("Failed to write clipboard payload to `{program}`"));
            }
            let _ = stdin.shutdown().await;
        }

        let status = child
            .wait()
            .await
            .with_context(|| format!("Failed waiting for `{program}`"))?;
        if !status.success() {
            bail!("`{program}` exited with status {status}");
        }
        Ok(())
    };

    tokio::time::timeout(CLIPBOARD_TIMEOUT, write_and_wait)
        .await
        .with_context(|| format!("`{program}` timed out after {:?}", CLIPBOARD_TIMEOUT))?
}
