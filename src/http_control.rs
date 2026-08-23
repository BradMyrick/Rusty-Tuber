//! Minimal HTTP control plane.
//!
//! A hand-rolled HTTP/1.1 server (no framework — the surface is tiny) that
//! exposes avatar state and trigger endpoints for companion tools such as a
//! stream-deck page. Everything the OSC/stdin interfaces can do is available
//! here, plus the supervisor-level actions the others can't reach:
//!
//! - `GET  /status`     — JSON snapshot: config, character, emotions, visemes,
//!   and the latest broadcast avatar state.
//! - `GET  /characters` — installable characters (dirs under
//!   `assets/characters/`).
//! - `POST /viseme`     — `{"name":"s_z"}` or `{"name":"auto"}`.
//! - `POST /mouth`      — `{"level":"closed|partial|medium|open|auto"}`.
//! - `POST /eyes`       — `{"state":"open|closed|auto"}`.
//! - `POST /emotion`    — `{"name":"happy"}` (empty = clear) or
//!   `{"default":"happy"}` to change the resting emotion.
//! - `POST /reload`     — re-read `config.toml` and rebuild the pipeline.
//! - `POST /character`  — `{"name":"baldie"}`: rewrites `[engine].asset_root`
//!   in `config.toml`, then reloads.
//! - `POST /shutdown`   — graceful exit.
//!
//! All responses carry permissive CORS headers (this is a LAN control plane
//! for an avatar, not an auth boundary); `OPTIONS` preflight returns 204.

use crate::assets::AssetCatalog;
use crate::config::ControlSettings;
use crate::protocol::{EyeState, MouthState, ServerMessage, Viseme};
use crate::state::StateCommand;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch, Notify, RwLock};
use tracing::{info, warn};

/// Upper bound on a request body (all endpoints take tiny JSON objects).
const MAX_BODY: usize = 64 * 1024;
const MAX_HEAD: usize = 8 * 1024;

/// Shared status the HTTP server reports. The `state` field is refreshed by a
/// forwarder task that subscribes to the avatar-state broadcast.
pub struct ControlStatus {
    pub started: Instant,
    pub character: String,
    pub mouth_mode: String,
    pub latest_state: RwLock<Option<ServerMessage>>,
}

impl ControlStatus {
    pub fn new(character: String, mouth_mode: String) -> Arc<Self> {
        Arc::new(ControlStatus {
            started: Instant::now(),
            character,
            mouth_mode,
            latest_state: RwLock::new(None),
        })
    }
}

/// A parsed minimal HTTP request.
struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

/// Bind and spawn the control server. Returns the bound address, or `None` if
/// the configured address could not be bound (the pipeline continues without
/// the HTTP surface).
pub async fn spawn_server(
    cmd_tx: mpsc::UnboundedSender<StateCommand>,
    reload: Arc<Notify>,
    stop: watch::Receiver<bool>,
    status: Arc<ControlStatus>,
    catalog: Arc<AssetCatalog>,
    cfg: ControlSettings,
    cfg_path: PathBuf,
) -> Option<std::net::SocketAddr> {
    let addr: std::net::SocketAddr = match cfg.http_addr.parse() {
        Ok(a) => a,
        Err(e) => {
            warn!(error = %e, addr = %cfg.http_addr, "control server disabled (bad http_addr)");
            return None;
        }
    };
    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(e) => {
            warn!(error = %e, addr = %addr, "control server disabled (bind failed)");
            return None;
        }
    };
    let bound = listener.local_addr().ok();
    if let Some(a) = &bound {
        info!(addr = %a, "HTTP control server listening");
    }
    let characters_dir = characters_dir(&cfg_path);
    tokio::spawn(async move {
        let mut stop = stop;
        loop {
            tokio::select! {
                _ = stop.changed() => {
                    if *stop.borrow() {
                        return;
                    }
                }
                accepted = listener.accept() => {
                    let Ok((socket, _)) = accepted else { continue };
                    let cmd_tx = cmd_tx.clone();
                    let reload = reload.clone();
                    let status = status.clone();
                    let catalog = catalog.clone();
                    let characters_dir = characters_dir.clone();
                    let cfg_path = cfg_path.clone();
                    tokio::spawn(async move {
                        handle_conn(
                            socket, cmd_tx, reload, status, catalog,
                            characters_dir, cfg_path.clone(),
                        )
                        .await;
                    });
                }
            }
        }
    });
    bound
}

/// `assets/characters/` inferred from the config path's directory — the usual
/// layout is `<repo>/config.toml` + `<repo>/assets/characters/<name>/`.
fn characters_dir(cfg_path: &Path) -> PathBuf {
    cfg_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("assets/characters")
}

/// Refresh [`ControlStatus::latest_state`] from the state broadcast.
pub fn spawn_state_mirror(
    mut rx: broadcast::Receiver<ServerMessage>,
    status: Arc<ControlStatus>,
) {
    tokio::spawn(async move {
        while let Ok(msg) = rx.recv().await {
            *status.latest_state.write().await = Some(msg);
        }
    });
}

async fn handle_conn(
    mut socket: TcpStream,
    cmd_tx: mpsc::UnboundedSender<StateCommand>,
    reload: Arc<Notify>,
    status: Arc<ControlStatus>,
    catalog: Arc<AssetCatalog>,
    characters_dir: PathBuf,
    cfg_path: PathBuf,
) {
    let req = match read_request(&mut socket).await {
        Ok(Some(r)) => r,
        Ok(None) => return,
        Err(e) => {
            let _ = respond(
                &mut socket,
                400,
                &json!({"error": format!("bad request: {e}")}).to_string(),
            )
            .await;
            return;
        }
    };

    if req.method == "OPTIONS" {
        let _ = respond_raw(&mut socket, 204, "text/plain", b"").await;
        return;
    }

    let (code, body) = route(
        &req,
        &cmd_tx,
        &reload,
        &status,
        &catalog,
        &characters_dir,
        &cfg_path,
    )
    .await;
    let _ = respond(&mut socket, code, &body).await;
}

/// Read one HTTP/1.1 request: request line, headers, then Content-Length
/// bytes of body. `None` = connection closed before a full request.
async fn read_request(
    socket: &mut TcpStream,
) -> std::io::Result<Option<Request>> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    // Read until end of headers.
    let header_end = loop {
        if let Some(pos) = find_subsequence(&buf, b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > MAX_HEAD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "headers too large",
            ));
        }
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..n]);
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let path = parts
        .next()
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default()
        .to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    if content_length > MAX_BODY {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "body too large",
        ));
    }
    let mut body = buf[header_end + 4..].to_vec();
    while body.len() < content_length {
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            return Ok(None);
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    Ok(Some(Request { method, path, body }))
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

async fn respond(socket: &mut TcpStream, code: u16, body: &str) {
    let _ =
        respond_raw(socket, code, "application/json", body.as_bytes()).await;
}

/// Write a response with CORS headers (preflight-safe for browser clients).
async fn respond_raw(
    socket: &mut TcpStream,
    code: u16,
    content_type: &str,
    body: &[u8],
) -> std::io::Result<()> {
    let reason = match code {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "OK",
    };
    let head = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: {content_type}\r\n\
         Content-Length: {}\r\nAccess-Control-Allow-Origin: *\r\n\
         Access-Control-Allow-Methods: GET, POST, OPTIONS\r\n\
         Access-Control-Allow-Headers: Content-Type\r\nConnection: close\r\n\
         \r\n",
        body.len()
    );
    socket.write_all(head.as_bytes()).await?;
    socket.write_all(body).await?;
    socket.flush().await
}

/// Route a request to (status, JSON body).
async fn route(
    req: &Request,
    cmd_tx: &mpsc::UnboundedSender<StateCommand>,
    reload: &Arc<Notify>,
    status: &Arc<ControlStatus>,
    catalog: &Arc<AssetCatalog>,
    characters_dir: &Path,
    cfg_path: &Path,
) -> (u16, String) {
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/status") => get_status(status, catalog).await,
        ("GET", "/characters") => get_characters(characters_dir),
        ("POST", "/viseme") => {
            let name = body_str(req, "name");
            match name.as_deref() {
                Some("auto") | None => {
                    send(cmd_tx, StateCommand::ClearMouthOverride)
                }
                Some(n) => match Viseme::from_str_ci(n) {
                    Some(v) => send(cmd_tx, StateCommand::SetVisemeOverride(v)),
                    None => bad_request(&format!("unknown viseme {n:?}")),
                },
            }
        }
        ("POST", "/mouth") => {
            let level = body_str(req, "level");
            match level.as_deref() {
                Some("auto") | None => {
                    send(cmd_tx, StateCommand::ClearMouthOverride)
                }
                Some(l) => match MouthState::from_str_ci(l) {
                    Some(m) => send(cmd_tx, StateCommand::SetMouthOverride(m)),
                    None => bad_request(&format!("unknown mouth level {l:?}")),
                },
            }
        }
        ("POST", "/eyes") => {
            let state = body_str(req, "state");
            match state.as_deref() {
                Some("auto") | None => {
                    send(cmd_tx, StateCommand::SetEyesOverride(EyeState::Open));
                    send(cmd_tx, StateCommand::ClearEyesOverride)
                }
                Some(s) => match EyeState::from_str_ci(s) {
                    Some(e) => send(cmd_tx, StateCommand::SetEyesOverride(e)),
                    None => bad_request(&format!("unknown eye state {s:?}")),
                },
            }
        }
        ("POST", "/emotion") => {
            if let Some(default) = body_str(req, "default") {
                return send(cmd_tx, StateCommand::SetDefault(default));
            }
            let name = body_str(req, "name").unwrap_or_default();
            send(cmd_tx, StateCommand::TriggerEmotion(name))
        }
        ("POST", "/reload") => {
            reload.notify_waiters();
            ok(&json!({"reloading": true}))
        }
        ("POST", "/character") => {
            let name = body_str(req, "name").unwrap_or_default();
            if name.is_empty() {
                return bad_request("missing character name");
            }
            match switch_character(cfg_path, &name) {
                Ok(()) => {
                    reload.notify_waiters();
                    ok(&json!({"switching_to": name}))
                }
                Err(e) => bad_request(&format!("{e:#}")),
            }
        }
        ("POST", "/shutdown") => send(cmd_tx, StateCommand::Shutdown),
        _ => (404, json!({"error": "not found"}).to_string()),
    }
}

async fn get_status(
    status: &Arc<ControlStatus>,
    catalog: &Arc<AssetCatalog>,
) -> (u16, String) {
    let state = status.latest_state.read().await.clone();
    let body = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_s": status.started.elapsed().as_secs(),
        "character": status.character,
        "mouth_mode": status.mouth_mode,
        "emotions": catalog.emotions().collect::<Vec<_>>(),
        "visemes": Viseme::ALL.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
        "visemes_available": catalog
            .catalog()
            .visemes
            .keys()
            .cloned()
            .collect::<Vec<_>>(),
        "state": state,
    });
    ok(&body)
}

fn get_characters(characters_dir: &Path) -> (u16, String) {
    let mut names: Vec<String> = std::fs::read_dir(characters_dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    ok(&json!({ "characters": names }))
}

/// Rewrite `[engine].asset_root` in `config.toml` to the given character.
fn switch_character(cfg_path: &Path, name: &str) -> anyhow::Result<()> {
    if name.contains('/') || name.contains('\\') || name.contains("..") {
        anyhow::bail!("invalid character name {name:?}");
    }
    let text = std::fs::read_to_string(cfg_path)?;
    let mut out = String::with_capacity(text.len());
    let mut replaced = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if !replaced
            && trimmed.starts_with("asset_root")
            && trimmed.contains('=')
        {
            let indent = &line[..line.len() - trimmed.len()];
            out.push_str(&format!(
                "{indent}asset_root = \"assets/characters/{name}\""
            ));
            replaced = true;
        } else {
            out.push_str(line);
        }
        out.push('\n');
    }
    if !replaced {
        anyhow::bail!("no asset_root line found in {}", cfg_path.display());
    }
    std::fs::write(cfg_path, out)?;
    Ok(())
}

/// Best-effort JSON string field from a body (`""` if absent/malformed).
fn body_str(req: &Request, key: &str) -> Option<String> {
    serde_json::from_slice::<serde_json::Value>(&req.body)
        .ok()?
        .get(key)?
        .as_str()
        .map(str::to_string)
}

fn send(
    cmd_tx: &mpsc::UnboundedSender<StateCommand>,
    cmd: StateCommand,
) -> (u16, String) {
    if cmd_tx.send(cmd).is_ok() {
        ok(&json!({"ok": true}))
    } else {
        (
            500,
            json!({"error": "pipeline is shutting down"}).to_string(),
        )
    }
}

fn ok(body: &serde_json::Value) -> (u16, String) {
    (200, body.to_string())
}

fn bad_request(msg: &str) -> (u16, String) {
    (400, json!({"error": msg}).to_string())
}

/// Spawn the config-file watcher: polls `config.toml`'s mtime and fires the
/// reload signal when it changes (after a short settle delay, so an editor's
/// partial write doesn't reload twice).
pub fn spawn_config_watcher(
    cfg_path: PathBuf,
    reload: Arc<Notify>,
    stop: watch::Receiver<bool>,
) {
    let initial = mtime(&cfg_path);
    tokio::spawn(async move {
        let mut stop = stop;
        let mut last = initial;
        loop {
            tokio::select! {
                _ = stop.changed() => {
                    if *stop.borrow() {
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(2)) => {
                    let now = mtime(&cfg_path);
                    if now != last {
                        // Wait for the write to settle, then re-check.
                        tokio::time::sleep(Duration::from_millis(400)).await;
                        let settled = mtime(&cfg_path);
                        if settled != last {
                            last = settled;
                            info!(
                                config = %cfg_path.display(),
                                "config.toml changed; reloading"
                            );
                            reload.notify_waiters();
                        }
                    }
                }
            }
        }
    });
}

fn mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path).ok().and_then(|m| m.modified().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switch_character_rewrites_asset_root() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = dir.path().join("config.toml");
        std::fs::write(
            &cfg,
            "[engine]\n# comment\ndefault_emotion = \"\"\nasset_root = \"assets/characters/baldie\"\n",
        )
        .unwrap();
        switch_character(&cfg, "fudder").unwrap();
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("asset_root = \"assets/characters/fudder\""));
        assert!(text.contains("# comment"));
        assert!(text.contains("default_emotion = \"\""));
        assert!(!text.contains("baldie"));
    }

    #[test]
    fn switch_character_rejects_traversal() {
        let err = switch_character(Path::new("x.toml"), "../evil");
        assert!(err.is_err());
    }

    #[test]
    fn find_subsequence_finds_header_end() {
        assert_eq!(
            find_subsequence(b"GET /x\r\n\r\nbody", b"\r\n\r\n"),
            Some(6)
        );
        assert_eq!(find_subsequence(b"nope", b"\r\n\r\n"), None);
    }
}
