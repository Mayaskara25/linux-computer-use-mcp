//! Just enough of Chrome's DevTools protocol for `desktop_tab`: the HTTP target list and a
//! WebSocket client, both to 127.0.0.1 only, plus who listens on a port. No TLS, no proxies.

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout, timeout_at};

/// Largest HTTP reply or WebSocket message taken.
const MAX_MESSAGE: usize = 32 << 20;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(2);
const CALL_TIMEOUT: Duration = Duration::from_secs(5);
const DIALOG: &str = "Page.javascriptDialogOpening";

async fn connect(port: u16) -> Result<TcpStream> {
    timeout(CONNECT_TIMEOUT, TcpStream::connect(("127.0.0.1", port)))
        .await
        .map_err(|_| anyhow!("DevTools port {port} did not answer"))?
        .with_context(|| format!("Can't connect to DevTools port {port}"))
}

/// Read up to and including the blank line that ends the headers; returns them and what followed.
async fn headers(stream: &mut TcpStream) -> Result<(String, Vec<u8>)> {
    let mut buf = Vec::new();
    loop {
        if let Some(at) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(at + 4);
            return Ok((String::from_utf8_lossy(&buf).into_owned(), rest));
        }
        if buf.len() > 16 * 1024 || stream.read_buf(&mut buf).await? == 0 {
            bail!("That port does not speak DevTools");
        }
    }
}

/// `GET path` on the port, as JSON.
pub(super) async fn get_json(port: u16, path: &str) -> Result<Value> {
    let fetch = async {
        let mut stream = connect(port).await?;
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await?;
        let (head, mut body) = headers(&mut stream).await?;
        if !head.starts_with("HTTP/1.1 200") {
            bail!("DevTools port {port} refused {path}");
        }
        let length = head.lines().find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())?
        });
        let want = length.unwrap_or(MAX_MESSAGE);
        if length.is_some_and(|n| n > MAX_MESSAGE) {
            bail!("DevTools reply is too large");
        }
        while body.len() < want {
            if stream.read_buf(&mut body).await? == 0 {
                break;
            }
            if body.len() > MAX_MESSAGE {
                bail!("DevTools reply is too large");
            }
        }
        serde_json::from_slice(&body).context("DevTools sent something else than JSON")
    };
    timeout(CALL_TIMEOUT, fetch)
        .await
        .map_err(|_| anyhow!("DevTools port {port} did not answer"))?
}

/// Unpredictable bytes for frame masks and the handshake key; loopback needs no more.
fn random() -> [u8; 4] {
    use std::hash::{BuildHasher as _, Hasher as _};
    let n = std::collections::hash_map::RandomState::new()
        .build_hasher()
        .finish();
    (n as u32).to_le_bytes()
}

/// One WebSocket connection to a page.
pub(super) struct Ws {
    stream: TcpStream,
    buf: Vec<u8>,
    next_id: u64,
}

impl Ws {
    /// Connect to `path` on 127.0.0.1:`port`.
    pub(super) async fn connect(port: u16, path: &str) -> Result<Self> {
        let mut stream = connect(port).await?;
        let key = base64::engine::general_purpose::STANDARD
            .encode([random(), random(), random(), random()].concat());
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        let buf = timeout(CALL_TIMEOUT, async {
            stream.write_all(request.as_bytes()).await?;
            let (head, rest) = headers(&mut stream).await?;
            if !head.starts_with("HTTP/1.1 101") {
                bail!("DevTools refused the WebSocket connection");
            }
            Ok(rest)
        })
        .await
        .map_err(|_| anyhow!("DevTools did not answer"))??;
        Ok(Self {
            stream,
            buf,
            next_id: 0,
        })
    }

    async fn send(&mut self, opcode: u8, payload: &[u8]) -> Result<()> {
        let mut frame = vec![0x80 | opcode];
        match payload.len() {
            n @ 0..126 => frame.push(0x80 | n as u8),
            n @ 126..65536 => {
                frame.push(0x80 | 126);
                frame.extend((n as u16).to_be_bytes());
            }
            n => {
                frame.push(0x80 | 127);
                frame.extend((n as u64).to_be_bytes());
            }
        }
        let mask = random();
        frame.extend(mask);
        frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.stream.write_all(&frame).await?;
        Ok(())
    }

    async fn fill(&mut self, n: usize) -> Result<()> {
        while self.buf.len() < n {
            if self.stream.read_buf(&mut self.buf).await? == 0 {
                bail!("DevTools closed the connection");
            }
        }
        Ok(())
    }

    /// The next data message, whole; pings are answered on the way.
    async fn message(&mut self) -> Result<Vec<u8>> {
        let mut message = Vec::new();
        loop {
            self.fill(2).await?;
            let (fin, opcode) = (self.buf[0] & 0x80 != 0, self.buf[0] & 0x0f);
            if self.buf[1] & 0x80 != 0 {
                bail!("DevTools sent a masked frame");
            }
            let (head, length) = match self.buf[1] {
                126 => {
                    self.fill(4).await?;
                    (4, u16::from_be_bytes([self.buf[2], self.buf[3]]) as u64)
                }
                127 => {
                    self.fill(10).await?;
                    let mut b = [0; 8];
                    b.copy_from_slice(&self.buf[2..10]);
                    (10, u64::from_be_bytes(b))
                }
                n => (2, u64::from(n)),
            };
            if length > (MAX_MESSAGE - message.len()) as u64 {
                bail!("DevTools reply is too large");
            }
            let end = head + length as usize;
            self.fill(end).await?;
            let payload: Vec<u8> = self.buf.drain(..end).skip(head).collect();
            match opcode {
                0..=2 => {
                    message.extend(payload);
                    if fin {
                        return Ok(message);
                    }
                }
                8 => bail!("DevTools closed the connection"),
                9 => self.send(10, &payload).await?,
                _ => {}
            }
        }
    }

    /// Call a method and return its result. A dialog the page opens meanwhile is an error: it
    /// blocks the page until the user answers.
    pub(super) async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        let until = Instant::now() + CALL_TIMEOUT;
        let request = json!({ "id": id, "method": method, "params": params }).to_string();
        let answer = async {
            self.send(1, request.as_bytes()).await?;
            loop {
                let mut reply: Value = serde_json::from_slice(&self.message().await?)?;
                if reply["id"].as_u64() == Some(id) {
                    if let Some(e) = reply["error"]["message"].as_str() {
                        bail!("DevTools {method}: {e}");
                    }
                    return Ok(reply["result"].take());
                }
                if reply["method"] == DIALOG {
                    bail!(
                        "The page opened a dialog, which stops the page until it is answered: look at the window (desktop_snapshot)"
                    );
                }
            }
        };
        timeout_at(until, answer)
            .await
            .map_err(|_| anyhow!("The page did not answer {method} (busy, or showing a dialog)"))?
    }
}

/// The socket inodes of `uid` listening where a connection to 127.0.0.1:`port` can end up.
fn listeners(port: u16, uid: u32) -> HashSet<u64> {
    const LOCAL: &[&str] = &[
        "0100007F",
        "00000000",
        "00000000000000000000000000000000",
        "0000000000000000FFFF00000100007F",
    ];
    let mut out = HashSet::new();
    for table in ["/proc/net/tcp", "/proc/net/tcp6"] {
        for line in fs::read_to_string(table)
            .unwrap_or_default()
            .lines()
            .skip(1)
        {
            let f: Vec<&str> = line.split_whitespace().collect();
            let Some((address, p)) = f.get(1).and_then(|a| a.split_once(':')) else {
                continue;
            };
            if f.get(3) == Some(&"0A")
                && LOCAL.contains(&address)
                && u16::from_str_radix(p, 16) == Ok(port)
                && f.get(7).and_then(|u| u.parse().ok()) == Some(uid)
                && let Some(inode) = f.get(9).and_then(|i| i.parse().ok())
            {
                out.insert(inode);
            }
        }
    }
    out
}

fn parent(pid: i32) -> Option<i32> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat[stat.rfind(')')? + 1..]
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

/// Whether `a` is `b` or one of its ancestors (init does not count).
fn ancestor_or_self(a: i32, b: i32) -> bool {
    let mut at = b;
    for _ in 0..64 {
        if at == a {
            return true;
        }
        match parent(at) {
            Some(p) if p > 1 => at = p,
            _ => return false,
        }
    }
    false
}

/// Whether everything listening on `port` is the process `pid`, its ancestor or its descendant.
pub(super) fn port_belongs_to(port: u16, pid: i32) -> bool {
    let Ok(me) = fs::metadata("/proc/self").map(|m| m.uid()) else {
        return false;
    };
    let wanted = listeners(port, me);
    if wanted.is_empty() || pid <= 1 {
        return false;
    }
    let mut ours = HashSet::new();
    for entry in fs::read_dir("/proc").into_iter().flatten().flatten() {
        let Some(holder) = entry
            .file_name()
            .to_str()
            .and_then(|n| n.parse::<i32>().ok())
        else {
            continue;
        };
        for fd in fs::read_dir(entry.path().join("fd"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let inode = fs::read_link(fd.path()).ok().and_then(|l| {
                l.to_str()?
                    .strip_prefix("socket:[")?
                    .strip_suffix(']')?
                    .parse::<u64>()
                    .ok()
            });
            if let Some(inode) = inode.filter(|i| wanted.contains(i))
                && (ancestor_or_self(holder, pid) || ancestor_or_self(pid, holder))
            {
                ours.insert(inode);
            }
        }
    }
    ours.len() == wanted.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_port_belongs_to_the_process_that_listens_and_its_family() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let me = std::process::id() as i32;
        assert!(port_belongs_to(port, me));
        assert!(port_belongs_to(port, parent(me).unwrap()) || parent(me).unwrap() <= 1);
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .spawn()
            .unwrap();
        assert!(port_belongs_to(port, child.id() as i32));
        child.kill().unwrap();
        child.wait().unwrap();
        for other in [0, 1, i32::MAX] {
            assert!(!port_belongs_to(port, other), "{other}");
        }
        drop(listener);
        // Programs other tests start hold a copy until they have replaced themselves.
        let closed = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            !port_belongs_to(port, me)
        });
        assert!(closed);
    }

    #[tokio::test]
    async fn frames_are_masked_reassembled_and_pings_answered() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            headers(&mut s).await.unwrap();
            s.write_all(b"HTTP/1.1 101 Switching Protocols\r\n\r\n")
                .await
                .unwrap();
            let mut head = [0; 2];
            s.read_exact(&mut head).await.unwrap();
            assert_eq!(head[0], 0x81);
            assert!(head[1] & 0x80 != 0, "client frames are masked");
            let mut rest = vec![0; 4 + usize::from(head[1] & 0x7f)];
            s.read_exact(&mut rest).await.unwrap();
            // A ping, an event, then the reply in two fragments.
            s.write_all(&[0x89, 0]).await.unwrap();
            let event = br#"{"method":"x"}"#;
            s.write_all(&[0x81, event.len() as u8]).await.unwrap();
            s.write_all(event).await.unwrap();
            let (a, b) = (br#"{"id":1,"res"#, br#"ult":{"ok":true}}"#);
            s.write_all(&[0x01, a.len() as u8]).await.unwrap();
            s.write_all(a).await.unwrap();
            s.write_all(&[0x80, b.len() as u8]).await.unwrap();
            s.write_all(b).await.unwrap();
            let mut pong = [0; 6];
            s.read_exact(&mut pong).await.unwrap();
            assert_eq!(pong[0], 0x8a);
            // Larger than the limit.
            let mut huge = vec![0x81, 127];
            huge.extend(u64::MAX.to_be_bytes());
            s.write_all(&huge).await.unwrap();
            let _ = s.read(&mut [0; 64]).await;
        });
        let mut ws = Ws::connect(port, "/devtools/page/A").await.unwrap();
        assert_eq!(
            ws.call("Page.enable", json!({})).await.unwrap(),
            json!({ "ok": true })
        );
        let e = ws.call("Page.enable", json!({})).await.unwrap_err();
        assert!(format!("{e:#}").contains("too large"), "{e:#}");
        drop(ws);
        server.await.unwrap();
    }
}
