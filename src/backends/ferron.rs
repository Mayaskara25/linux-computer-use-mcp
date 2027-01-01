//! Ferron's newline-delimited JSON IPC. Each connection carries one request.
use super::{CompositorBackend, hyprland::capture_with_grim};
use crate::types::{Rect, WindowInfo};
use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use image::RgbImage;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{collections::HashMap, path::PathBuf, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::UnixStream,
    time::timeout,
};

pub struct FerronBackend {
    socket: PathBuf,
}

#[derive(Deserialize)]
enum Response {
    Windows(Vec<Window>),
    Workspaces(Vec<Workspace>),
    Outputs(HashMap<String, Output>),
    Handled,
}
#[derive(Deserialize)]
struct Output {
    logical: Option<Rect>,
}
#[derive(Deserialize)]
struct Workspace {
    id: u64,
    output: Option<String>,
    is_active: bool,
}
#[derive(Deserialize)]
struct Window {
    id: u64,
    app_id: Option<String>,
    title: Option<String>,
    pid: Option<i32>,
    workspace_id: Option<u64>,
    is_focused: bool,
    is_minimized: bool,
    layout: Layout,
}
#[derive(Deserialize)]
struct Layout {
    window_size: (u32, u32),
    tile_pos_in_workspace_view: Option<(f64, f64)>,
    window_offset_in_tile: (f64, f64),
}

impl Window {
    fn info(self, origins: &HashMap<u64, Rect>) -> WindowInfo {
        let layout = self.layout;
        let rect = match (
            self.workspace_id.and_then(|id| origins.get(&id)),
            layout.tile_pos_in_workspace_view,
        ) {
            (Some(output), Some((x, y))) if !self.is_minimized => {
                let (dx, dy) = layout.window_offset_in_tile;
                let (w, h) = layout.window_size;
                Rect::new(
                    output.x.saturating_add((x + dx).round() as i32),
                    output.y.saturating_add((y + dy).round() as i32),
                    w,
                    h,
                )
            }
            _ => Rect::default(),
        };
        WindowInfo {
            id: self.id.to_string(),
            class: self.app_id.unwrap_or_default(),
            title: self.title.unwrap_or_default(),
            workspace: self
                .workspace_id
                .map(|id| format!("id:{id}"))
                .unwrap_or_default(),
            rect,
            focused: self.is_focused,
            pid: self.pid,
        }
    }
}

impl FerronBackend {
    pub fn from_env() -> Result<Self> {
        let socket = std::env::var_os("NIRI_SOCKET")
            .filter(|s| !s.is_empty())
            .context("Ferron requires NIRI_SOCKET")?;
        Ok(Self {
            socket: socket.into(),
        })
    }
    async fn request(&self, request: Value) -> Result<Response> {
        timeout(Duration::from_secs(2), async {
            let mut stream = UnixStream::connect(&self.socket)
                .await
                .context("Connecting to Ferron IPC")?;
            stream.write_all(format!("{request}\n").as_bytes()).await?;
            stream.shutdown().await?;
            let mut line = Vec::new();
            BufReader::new(stream)
                .take(8 * 1024 * 1024)
                .read_until(b'\n', &mut line)
                .await?;
            let reply: Result<Response, String> =
                serde_json::from_slice(&line).context("Invalid Ferron IPC response")?;
            reply.map_err(|err| anyhow::anyhow!("Ferron: {err}"))
        })
        .await
        .context("Ferron IPC timed out")?
    }
    async fn outputs(&self) -> Result<HashMap<String, Output>> {
        let Response::Outputs(o) = self.request(json!("Outputs")).await? else {
            anyhow::bail!("Expected Ferron outputs")
        };
        Ok(o)
    }
    async fn workspaces(&self) -> Result<Vec<Workspace>> {
        let Response::Workspaces(w) = self.request(json!("Workspaces")).await? else {
            anyhow::bail!("Expected Ferron workspaces")
        };
        Ok(w)
    }
    async fn action(&self, action: Value) -> Result<()> {
        ensure!(
            matches!(
                self.request(json!({"Action":action})).await?,
                Response::Handled
            ),
            "Unexpected Ferron action reply"
        );
        Ok(())
    }
}

#[async_trait]
impl CompositorBackend for FerronBackend {
    fn name(&self) -> &'static str {
        "ferron"
    }
    async fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let (reply, spaces, outputs) = tokio::try_join!(
            self.request(json!("Windows")),
            self.workspaces(),
            self.outputs()
        )?;
        let Response::Windows(windows) = reply else {
            anyhow::bail!("Expected Ferron windows")
        };
        let origins = spaces
            .into_iter()
            .filter_map(|ws| Some((ws.id, outputs.get(ws.output.as_ref()?)?.logical?)))
            .collect();
        Ok(windows.into_iter().map(|w| w.info(&origins)).collect())
    }
    async fn visible_workspaces(&self) -> Result<Option<Vec<String>>> {
        Ok(Some(
            self.workspaces()
                .await?
                .into_iter()
                .filter(|ws| ws.is_active)
                .map(|ws| format!("id:{}", ws.id))
                .collect(),
        ))
    }
    async fn focus_window(&self, id: &str) -> Result<()> {
        let id = id.parse::<u64>()?;
        self.action(json!({"FocusWindow":{"id":id}})).await
    }
    async fn move_window_to_workspace(&self, id: &str, workspace: &str) -> Result<bool> {
        let id = id.parse::<u64>()?;
        let reference = if let Some(id) = workspace.strip_prefix("id:") {
            json!({"Id":id.parse::<u64>()?})
        } else if let Ok(index) = workspace.parse::<u8>() {
            json!({"Index":index})
        } else {
            json!({"Name":workspace})
        };
        self.action(
            json!({"MoveWindowToWorkspace":{"window_id":id,"reference":reference,"focus":false}}),
        )
        .await?;
        Ok(true)
    }
    async fn capture_screen(&self, region: Option<Rect>) -> Result<RgbImage> {
        capture_with_grim(region, None).await
    }
    async fn capture_screen_scaled(
        &self,
        region: Option<Rect>,
        scale: Option<f64>,
    ) -> Result<RgbImage> {
        capture_with_grim(region, scale).await
    }
    async fn desktop_bounds(&self) -> Result<Rect> {
        let outputs = self.outputs().await?;
        let mut rects = outputs
            .values()
            .filter_map(|o| o.logical)
            .filter(Rect::is_non_empty);
        let first = rects.next().context("No active Ferron outputs")?;
        let mut bounds = first;
        for r in rects {
            let x = bounds.x.min(r.x);
            let y = bounds.y.min(r.y);
            let right = (i64::from(bounds.x) + i64::from(bounds.width))
                .max(i64::from(r.x) + i64::from(r.width));
            let bottom = (i64::from(bounds.y) + i64::from(bounds.height))
                .max(i64::from(r.y) + i64::from(r.height));
            bounds = Rect::new(
                x,
                y,
                (right - i64::from(x)).try_into()?,
                (bottom - i64::from(y)).try_into()?,
            );
        }
        Ok(bounds)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;

    #[tokio::test]
    async fn ferron_ipc() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("ldm-ferron-{}", std::process::id()));
        std::fs::create_dir(&dir)?;
        let socket = dir.join("ipc");
        let listener = UnixListener::bind(&socket)?;
        let backend = FerronBackend {
            socket: socket.clone(),
        };
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = String::new();
                stream.read_to_string(&mut buf).await.unwrap();
                let request: Value = serde_json::from_str(&buf).unwrap();
                let response = match request.as_str() {
                    Some("Outputs") => {
                        json!({"Outputs":{"left":{"logical":{"x":-800,"y":10,"width":800,"height":600}},"right":{"logical":{"x":0,"y":0,"width":900,"height":650}},"off":{"logical":null}}})
                    }
                    Some("Workspaces") => {
                        json!({"Workspaces":[{"id":42,"output":"left","is_active":true},{"id":1,"output":"right","is_active":false}]})
                    }
                    Some("Windows") => {
                        json!({"Windows":[{"id":7,"workspace_id":42,"is_focused":true,"is_minimized":false,"layout":{"window_size":[400,200],"tile_pos_in_workspace_view":[10.5,14],"window_offset_in_tile":[2,3]}}]})
                    }
                    _ if request == json!({"Action":{"FocusWindow":{"id":7}}})
                        || request
                            == json!({"Action":{"MoveWindowToWorkspace":{"window_id":7,"reference":{"Id":42},"focus":false}}}) =>
                    {
                        json!("Handled")
                    }
                    _ => {
                        stream
                            .write_all(b"{\"Err\":\"bad request\"}\n")
                            .await
                            .unwrap();
                        break;
                    }
                };
                stream
                    .write_all(format!("{}\n", json!({"Ok":response})).as_bytes())
                    .await
                    .unwrap();
            }
        });
        let windows = backend.list_windows().await?;
        assert_eq!(windows[0].rect, Rect::new(-787, 27, 400, 200));
        assert_eq!(
            backend.visible_workspaces().await?.unwrap(),
            [windows[0].workspace.as_str()]
        );
        assert_eq!(
            backend.desktop_bounds().await?,
            Rect::new(-800, 0, 1700, 650)
        );
        backend.focus_window("7").await?;
        assert!(backend.move_window_to_workspace("7", "id:42").await?);
        assert!(backend.focus_window("8").await.is_err());
        server.await?;
        std::fs::remove_file(socket)?;
        std::fs::remove_dir(dir)?;
        Ok(())
    }
}
