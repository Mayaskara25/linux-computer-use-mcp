use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

const CLIPBOARD_TIMEOUT: Duration = Duration::from_secs(2);
const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_millis(500);
/// Cap clipboard text reads at 1 MiB to avoid OOM on huge binary/image selections.
const MAX_CLIPBOARD_BYTES: usize = 1024 * 1024;

fn has_non_empty_env(key: &str) -> bool {
    // A virtual screen has its own Wayland clipboard.
    (key == "WAYLAND_DISPLAY" && crate::screen::active().is_some())
        || std::env::var_os(key).is_some_and(|v| !v.is_empty())
}

/// Best-effort read of the current clipboard as text (`wl-paste --no-newline --type text/plain;charset=utf-8`
/// on Wayland, `xclip -selection clipboard -o` on X11). Returns `None` on any failure, timeout,
/// oversized payload (> 1 MiB), or non-UTF-8 / non-text content so callers can simply skip restoring.
pub async fn read_text() -> Option<String> {
    let (program, args): (&str, &[&str]) = if has_non_empty_env("WAYLAND_DISPLAY") {
        (
            "wl-paste",
            &["--no-newline", "--type", "text/plain;charset=utf-8"],
        )
    } else if has_non_empty_env("DISPLAY") {
        ("xclip", &["-selection", "clipboard", "-o"])
    } else {
        (
            "wl-paste",
            &["--no-newline", "--type", "text/plain;charset=utf-8"],
        )
    };
    read_capped_command(program, args, MAX_CLIPBOARD_BYTES, CLIPBOARD_READ_TIMEOUT).await
}

async fn read_capped_command(
    program: &str,
    args: &[&str],
    max_bytes: usize,
    timeout: Duration,
) -> Option<String> {
    let mut cmd = Command::new(program);
    crate::screen::apply_active(&mut cmd);
    let mut child = cmd
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;

    let read_fut = async {
        let stdout = child.stdout.take()?;
        let mut buf = Vec::new();
        let limit = (max_bytes as u64).saturating_add(1);
        stdout.take(limit).read_to_end(&mut buf).await.ok()?;
        if buf.len() > max_bytes {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return None;
        }
        let status = child.wait().await.ok()?;
        if !status.success() {
            return None;
        }
        String::from_utf8(buf).ok()
    };

    tokio::time::timeout(timeout, read_fut).await.ok().flatten()
}

/// Copy UTF-8 text into the active desktop clipboard (`wl-copy` on Wayland, `xclip` on X11).
///
/// `wl-copy` forks a background daemon to serve Wayland selection offers; redirecting
/// stdout/stderr to `Stdio::null()` ensures we don't block waiting for the child's
/// background daemon to close inherited pipes.
pub async fn copy_text(text: &str) -> Result<()> {
    if has_non_empty_env("WAYLAND_DISPLAY") {
        copy_with_command("wl-copy", &[], text).await
    } else if has_non_empty_env("DISPLAY") {
        copy_with_command("xclip", &["-selection", "clipboard"], text).await
    } else {
        copy_with_command("wl-copy", &[], text).await
    }
}

async fn copy_with_command(program: &str, args: &[&str], text: &str) -> Result<()> {
    let mut cmd = Command::new(program);
    crate::screen::apply_active(&mut cmd);
    let mut child = cmd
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
                // Close our write end before awaiting child exit so it cannot deadlock on stdin.
                drop(stdin);
                let _ = child.wait().await;
                return Err(err)
                    .with_context(|| format!("Failed to write clipboard payload to `{program}`"));
            }
            let _ = stdin.shutdown().await;
            drop(stdin);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn read_capped_command_reads_small_payload_and_rejects_oversized() {
        let ok = read_capped_command("printf", &["hello world"], 64, Duration::from_secs(2)).await;
        assert_eq!(ok.as_deref(), Some("hello world"));

        let too_big =
            read_capped_command("printf", &["0123456789"], 5, Duration::from_secs(2)).await;
        assert_eq!(too_big, None);
    }

    #[tokio::test]
    async fn copy_with_command_handles_broken_pipe_without_deadlock() {
        // `true` exits immediately without reading stdin; writing a large buffer exercises
        // the write-error / early-exit path cleanly without hanging.
        let big = "a".repeat(256 * 1024);
        let res = copy_with_command("false", &[], &big).await;
        assert!(res.is_err());
    }
}
