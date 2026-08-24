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
//! **Exposure model.** The plane carries no authentication, so the bind
//! address *is* the access policy: loopback (the default) for same-machine
//! tools; a VPN/Meshnet interface address for remote companions (reachable
//! only by VPN peers); `0.0.0.0` exposes every device on the LAN — know what
//! you're doing. Mutating endpoints log an audit line with the peer address.
//! All responses carry permissive CORS headers (companion pages may live at
//! any origin); `OPTIONS` preflight returns 204. Requests are bounded
//! (header/body size, per-phase I/O timeouts, concurrent-connection cap).

use crate::config::ControlSettings;
use crate::control::CoreHandles;
use crate::protocol::{EyeState, MouthState, ServerMessage, Viseme};
use crate::state::StateCommand;
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, watch, Notify, RwLock};
use tracing::{debug, info, warn};

/// Upper bound on a request body (all endpoints take tiny JSON objects).
const MAX_BODY: usize = 64 * 1024;
const MAX_HEAD: usize = 8 * 1024;
/// Per-phase I/O timeout: a client that stalls mid-request (or never reads
/// the response) is dropped instead of parking a task + socket forever.
const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Maximum simultaneously-served connections (slowloris bound).
const MAX_CONNECTIONS: usize = 32;

/// Shared status the HTTP server reports. `character`/`mouth_mode`/
/// `pipeline_up` are refreshed by the supervisor whenever a core is built or
/// torn down; `latest_state` is refreshed by a forwarder task that subscribes
/// to the avatar-state broadcast.
pub struct ControlStatus {
    pub started: Instant,
    pub character: RwLock<String>,
    pub mouth_mode: RwLock<String>,
    pub pipeline_up: AtomicBool,
    pub latest_state: RwLock<Option<ServerMessage>>,
}

impl ControlStatus {
    pub fn new() -> Arc<Self> {
        Arc::new(ControlStatus {
            started: Instant::now(),
            character: RwLock::new(String::new()),
            mouth_mode: RwLock::new(String::new()),
            pipeline_up: AtomicBool::new(false),
            latest_state: RwLock::new(None),
        })
    }

    /// Record the core description at install time.
    pub async fn set_core(&self, character: String, mouth_mode: String) {
        *self.character.write().await = character;
        *self.mouth_mode.write().await = mouth_mode;
    }
}

/// mtime of the config file as last seen by the watcher / manual rewriters,
/// shared so a `POST /character` (which writes the file and reloads directly)
/// doesn't cause the watcher to fire a second, redundant reload.
#[derive(Default)]
pub struct WatchState {
    last: Mutex<Option<SystemTime>>,
}

impl WatchState {
    pub fn shared() -> Arc<Self> {
        Arc::new(WatchState {
            last: Mutex::new(None),
        })
    }

    fn record(&self, t: Option<SystemTime>) {
        *self.last.lock().unwrap() = t;
    }
}

/// A parsed minimal HTTP request.
struct Request {
    method: String,
    path: String,
    body: Vec<u8>,
}

/// Bind and spawn the control server (process-lifetime).
///
/// The server outlives pipeline cores: it routes through [`CoreHandles`], so
/// it keeps serving `/reload`, `/shutdown`, `/character`, and `/status` even
/// while no core is running (e.g. a config that failed to load) — which is
/// exactly when remote recovery matters. State-changing endpoints return 503
/// while the pipeline is down. Bind settings (`http_addr`, `enabled`) are read
/// once at startup; everything else hot-reloads.
///
/// Binding happens in a background task with retry: an interface-scoped
/// address (e.g. a VPN/Meshnet tunnel IP) doesn't exist until the tunnel is
/// up, and the port can be briefly held during a restart — a startup-order
/// race must never permanently disable the control plane, and it must never
/// block pipeline bring-up.
pub async fn spawn_server(
    cores: Arc<CoreHandles>,
    reload: Arc<Notify>,
    shutdown: watch::Sender<bool>,
    status: Arc<ControlStatus>,
    cfg: ControlSettings,
    cfg_path: PathBuf,
    watch_state: Arc<WatchState>,
) {
    let addr: std::net::SocketAddr = match cfg.http_addr.parse() {
        Ok(a) => a,
        Err(e) => {
            warn!(error = %e, addr = %cfg.http_addr, "control server disabled (bad http_addr)");
            return;
        }
    };
    let mut shutdown_rx = shutdown.subscribe();
    let ctx = HttpCtx {
        cores,
        reload,
        shutdown,
        status,
        characters_dir: characters_dir(&cfg_path),
        cfg_path,
        watch_state,
    };
    tokio::spawn(async move {
        let listener = match bind_with_retry(
            addr,
            &mut shutdown_rx,
            BIND_RETRY_MIN,
            BIND_RETRY_MAX,
        )
        .await
        {
            Some(l) => l,
            None => return, // process shutdown before the bind succeeded
        };
        info!(addr = %addr, "HTTP control server listening");
        let conn_slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
        loop {
            let Ok((mut socket, peer)) = listener.accept().await else {
                continue;
            };
            // Bound concurrent connections: when the pool is exhausted,
            // close immediately instead of queuing unbounded tasks.
            let Ok(permit) = conn_slots.clone().try_acquire_owned() else {
                warn!(%peer, "control server connection limit reached");
                let _ = socket.shutdown().await;
                continue;
            };
            let ctx = ctx.clone();
            tokio::spawn(async move {
                handle_conn(socket, peer, ctx).await;
                drop(permit);
            });
        }
    });
}

/// Bind-retry backoff for [`bind_with_retry`]: 500 ms doubling to a 5 s
/// ceiling between attempts.
const BIND_RETRY_MIN: Duration = Duration::from_millis(500);
const BIND_RETRY_MAX: Duration = Duration::from_secs(5);

/// Bind `addr`, retrying with exponential backoff (indefinitely — the address
/// may belong to an interface that appears later, e.g. a VPN/Meshnet tunnel at
/// boot, or the port may be held by a dying predecessor). Returns `None` only
/// when `shutdown` is signalled first. Callers run this on a spawned task so
/// the retries never block bring-up.
async fn bind_with_retry(
    addr: std::net::SocketAddr,
    shutdown: &mut watch::Receiver<bool>,
    min: Duration,
    max: Duration,
) -> Option<TcpListener> {
    let mut delay = min;
    let mut attempts: u32 = 0;
    loop {
        match TcpListener::bind(addr).await {
            Ok(l) => {
                if attempts > 0 {
                    info!(
                        %addr,
                        attempts = attempts + 1,
                        "control server bound after retrying"
                    );
                }
                return Some(l);
            }
            Err(e) => {
                if attempts == 0 {
                    warn!(
                        error = %e,
                        %addr,
                        "control server cannot bind yet — retrying in the \
                         background (the interface may not be up yet, e.g. a \
                         VPN/Meshnet tunnel, or another process holds the port)"
                    );
                } else if attempts.is_multiple_of(30) {
                    // Keep a permanent failure visible (~ every 1–2 min at
                    // the backoff ceiling) without spamming.
                    debug!(
                        %addr,
                        attempts = attempts + 1,
                        "control server bind still failing"
                    );
                }
            }
        }
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_ok() && *shutdown.borrow() {
                    return None;
                }
            }
            _ = tokio::time::sleep(delay) => {}
        }
        attempts += 1;
        delay = (delay * 2).min(max);
    }
}

/// `assets/characters/` inferred from the config path's directory — the usual
/// layout is `<repo>/config.toml` + `<repo>/assets/characters/<name>/`.
fn characters_dir(cfg_path: &Path) -> PathBuf {
    cfg_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("assets/characters")
}

/// Refresh [`ControlStatus::latest_state`] from the state broadcast. One
/// forwarder per core; it ends when the core's broadcast channel closes.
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

/// Everything a connection handler needs beyond the request itself. Cheap to
/// clone (Arcs + two paths); built once by [`spawn_server`].
#[derive(Clone)]
struct HttpCtx {
    cores: Arc<CoreHandles>,
    reload: Arc<Notify>,
    shutdown: watch::Sender<bool>,
    status: Arc<ControlStatus>,
    characters_dir: PathBuf,
    cfg_path: PathBuf,
    watch_state: Arc<WatchState>,
}

async fn handle_conn(
    mut socket: TcpStream,
    peer: std::net::SocketAddr,
    ctx: HttpCtx,
) {
    // Every phase is bounded by IO_TIMEOUT so a stalling client can't park
    // this task (and its connection slot) forever.
    let req = match tokio::time::timeout(IO_TIMEOUT, read_request(&mut socket))
        .await
    {
        Ok(Ok(Some(r))) => r,
        Ok(Ok(None)) => return,
        Ok(Err(e)) => {
            let _ = tokio::time::timeout(
                IO_TIMEOUT,
                respond(
                    &mut socket,
                    400,
                    &json!({"error": format!("bad request: {e}")}).to_string(),
                ),
            )
            .await;
            return;
        }
        Err(_) => {
            debug!(%peer, "control connection timed out reading request");
            return;
        }
    };

    if req.method == "OPTIONS" {
        let _ = respond_raw(&mut socket, 204, "text/plain", b"").await;
        return;
    }

    let (code, body) = route(&req, peer, &ctx).await;
    let _ = tokio::time::timeout(IO_TIMEOUT, respond(&mut socket, code, &body))
        .await;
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
    let mut saw_transfer_encoding = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "malformed Content-Length",
                    )
                })?;
            } else if k.trim().eq_ignore_ascii_case("transfer-encoding") {
                saw_transfer_encoding = true;
            }
        }
    }
    if saw_transfer_encoding {
        // We only implement Content-Length bodies; chunked requests would be
        // silently mis-read as bodyless. Reject explicitly instead.
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "Transfer-Encoding is not supported",
        ));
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
    peer: std::net::SocketAddr,
    ctx: &HttpCtx,
) -> (u16, String) {
    let HttpCtx {
        cores,
        reload,
        shutdown,
        status,
        characters_dir,
        cfg_path,
        watch_state,
    } = ctx;
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/status") => get_status(status, cores).await,
        ("GET", "/characters") => get_characters(characters_dir),
        ("POST", "/viseme") => {
            with_core(peer, "/viseme", cores, |cmd_tx| {
                let name = body_str(req, "name");
                match name.as_deref() {
                    Some("auto") | None => {
                        send(cmd_tx, StateCommand::ClearMouthOverride)
                    }
                    Some(n) => match Viseme::from_str_ci(n) {
                        Some(v) => {
                            send(cmd_tx, StateCommand::SetVisemeOverride(v))
                        }
                        None => bad_request(&format!("unknown viseme {n:?}")),
                    },
                }
            })
            .await
        }
        ("POST", "/mouth") => {
            with_core(peer, "/mouth", cores, |cmd_tx| {
                let level = body_str(req, "level");
                match level.as_deref() {
                    Some("auto") | None => {
                        send(cmd_tx, StateCommand::ClearMouthOverride)
                    }
                    Some(l) => match MouthState::from_str_ci(l) {
                        Some(m) => {
                            send(cmd_tx, StateCommand::SetMouthOverride(m))
                        }
                        None => {
                            bad_request(&format!("unknown mouth level {l:?}"))
                        }
                    },
                }
            })
            .await
        }
        ("POST", "/eyes") => {
            with_core(peer, "/eyes", cores, |cmd_tx| {
                let state = body_str(req, "state");
                match state.as_deref() {
                    Some("auto") | None => {
                        send(cmd_tx, StateCommand::ClearEyesOverride)
                    }
                    Some(s) => match EyeState::from_str_ci(s) {
                        Some(e) => {
                            send(cmd_tx, StateCommand::SetEyesOverride(e))
                        }
                        None => {
                            bad_request(&format!("unknown eye state {s:?}"))
                        }
                    },
                }
            })
            .await
        }
        ("POST", "/emotion") => {
            with_core(peer, "/emotion", cores, |cmd_tx| {
                if let Some(default) = body_str(req, "default") {
                    return send(cmd_tx, StateCommand::SetDefault(default));
                }
                let name = body_str(req, "name");
                match name.as_deref() {
                    None | Some("") => {
                        send(cmd_tx, StateCommand::ClearOverride)
                    }
                    Some(n) => send(
                        cmd_tx,
                        StateCommand::TriggerEmotion(n.to_string()),
                    ),
                }
            })
            .await
        }
        ("POST", "/reload") => {
            info!(%peer, "reload requested via HTTP");
            reload.notify_one();
            ok(&json!({"reloading": true}))
        }
        ("POST", "/character") => {
            let name = body_str(req, "name").unwrap_or_default();
            if name.is_empty() {
                return bad_request("missing character name");
            }
            match switch_character(cfg_path, characters_dir, &name, watch_state)
            {
                Ok(()) => {
                    info!(%peer, name, character_switch = true, "config rewritten; reloading");
                    reload.notify_one();
                    ok(&json!({"switching_to": name}))
                }
                Err(e) => bad_request(&format!("{e:#}")),
            }
        }
        ("POST", "/shutdown") => {
            info!(%peer, "shutdown requested via HTTP");
            let _ = shutdown.send(true);
            ok(&json!({"ok": true}))
        }
        _ => {
            // Distinguish "unknown path" from "known path, wrong method".
            let known = matches!(
                req.path.as_str(),
                "/status"
                    | "/characters"
                    | "/viseme"
                    | "/mouth"
                    | "/eyes"
                    | "/emotion"
                    | "/reload"
                    | "/character"
                    | "/shutdown"
            );
            if known {
                (405, json!({"error": "method not allowed"}).to_string())
            } else {
                (404, json!({"error": "not found"}).to_string())
            }
        }
    }
}

/// Run an endpoint handler against the running core's command channel; 503
/// with a recovery hint when no core is running. Successful mutations are
/// audit-logged with the peer address (the control plane has no auth, so the
/// log is the only record of who drove the avatar).
async fn with_core<F>(
    peer: std::net::SocketAddr,
    endpoint: &'static str,
    cores: &Arc<CoreHandles>,
    f: F,
) -> (u16, String)
where
    F: FnOnce(&mpsc::UnboundedSender<StateCommand>) -> (u16, String),
{
    match cores.current() {
        Some(core) => {
            let r = f(&core.cmd_tx);
            if r.0 == 200 {
                info!(%peer, endpoint, "avatar command accepted");
            }
            r
        }
        None => (
            503,
            json!({
                "error": "pipeline is not running (config failed to load); \
                          fix config.toml, then POST /reload"
            })
            .to_string(),
        ),
    }
}

async fn get_status(
    status: &Arc<ControlStatus>,
    cores: &Arc<CoreHandles>,
) -> (u16, String) {
    let state = status.latest_state.read().await.clone();
    let character = status.character.read().await.clone();
    let mouth_mode = status.mouth_mode.read().await.clone();
    let up = cores.current().is_some();
    let (emotions, visemes_available): (Vec<String>, Vec<String>) =
        match cores.current() {
            Some(core) => (
                core.catalog.emotions().map(str::to_string).collect(),
                core.catalog.catalog().visemes.keys().cloned().collect(),
            ),
            None => (Vec::new(), Vec::new()),
        };
    let body = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_s": status.started.elapsed().as_secs(),
        "pipeline": if up { "running" } else { "down" },
        "character": character,
        "mouth_mode": mouth_mode,
        "emotions": emotions,
        "visemes": Viseme::ALL.iter().map(|v| v.as_str()).collect::<Vec<_>>(),
        "visemes_available": visemes_available,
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
///
/// Hardening:
/// - `name` must be `[A-Za-z0-9_-]+` (no quotes/newlines/`=` that could
///   inject TOML, no path separators).
/// - the character directory must exist (a typo can't break the pipeline).
/// - only the `asset_root` line **inside the `[engine]` section** is
///   rewritten (not the first match anywhere in the file).
/// - the write is atomic (temp file + rename) so a concurrent config read
///   never sees a torn file.
/// - the watcher's last-seen mtime is bumped so the write doesn't trigger a
///   second, redundant reload.
fn switch_character(
    cfg_path: &Path,
    characters_dir: &Path,
    name: &str,
    watch_state: &WatchState,
) -> anyhow::Result<()> {
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        anyhow::bail!(
            "invalid character name {name:?} (allowed: letters, digits, `-`, `_`)"
        );
    }
    if !characters_dir.join(name).is_dir() {
        anyhow::bail!(
            "unknown character {name:?} (see GET /characters for the list)"
        );
    }
    let text = std::fs::read_to_string(cfg_path)?;
    let mut out = String::with_capacity(text.len());
    let mut replaced = false;
    let mut in_engine_section = false;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if trimmed.starts_with('[') {
            in_engine_section =
                trimmed.trim_end().eq_ignore_ascii_case("[engine]");
        } else if !replaced
            && in_engine_section
            && trimmed.starts_with("asset_root")
            && trimmed.contains('=')
        {
            let indent = &line[..line.len() - trimmed.len()];
            out.push_str(&format!(
                "{indent}asset_root = \"assets/characters/{name}\"\n"
            ));
            replaced = true;
            continue; // newline already appended
        }
        out.push_str(line);
        out.push('\n');
    }
    if !replaced {
        anyhow::bail!("no asset_root line found in {}", cfg_path.display());
    }
    // Atomic write: readers never observe a half-written config.
    let tmp = cfg_path.with_extension("toml.tmp");
    std::fs::write(&tmp, out)?;
    std::fs::rename(&tmp, cfg_path)?;
    // Record the new mtime so the config watcher doesn't fire a second
    // reload for the change we just made ourselves.
    watch_state.record(mtime(cfg_path));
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

/// Spawn the config-file watcher (process-lifetime): polls `config.toml`'s
/// mtime and fires the reload signal when it changes (after a short settle
/// delay, so an editor's partial write doesn't reload twice).
///
/// `watch_state` carries the last-seen mtime, shared with [`switch_character`]
/// so a programmatic rewrite doesn't double-fire. `enabled` mirrors the
/// current config's `[control].watch_config` (updated by the supervisor on
/// each reload) — when off, the watcher idles instead of firing.
pub fn spawn_config_watcher(
    cfg_path: PathBuf,
    reload: Arc<Notify>,
    watch_state: Arc<WatchState>,
    enabled: Arc<AtomicBool>,
) {
    watch_state.record(mtime(&cfg_path));
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(2)).await;
            if !enabled.load(Ordering::Relaxed) {
                continue;
            }
            let now = mtime(&cfg_path);
            if now != *watch_state.last.lock().unwrap() {
                // Wait for the write to settle, then re-check.
                tokio::time::sleep(Duration::from_millis(400)).await;
                let settled = mtime(&cfg_path);
                if settled != *watch_state.last.lock().unwrap() {
                    watch_state.record(settled);
                    info!(
                        config = %cfg_path.display(),
                        "config.toml changed; reloading"
                    );
                    reload.notify_one();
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

    fn write_cfg(dir: &tempfile::TempDir, text: &str) -> PathBuf {
        let cfg = dir.path().join("config.toml");
        std::fs::write(&cfg, text).unwrap();
        cfg
    }

    #[test]
    fn switch_character_rewrites_asset_root() {
        let dir = tempfile::tempdir().unwrap();
        let chars = dir.path().join("assets/characters");
        std::fs::create_dir_all(chars.join("fudder")).unwrap();
        std::fs::create_dir_all(chars.join("baldie")).unwrap();
        let cfg = write_cfg(
            &dir,
            "[engine]\n# comment\ndefault_emotion = \"\"\nasset_root = \"assets/characters/baldie\"\n",
        );
        switch_character(&cfg, &chars, "fudder", &WatchState::shared())
            .unwrap();
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("asset_root = \"assets/characters/fudder\""));
        assert!(text.contains("# comment"));
        assert!(text.contains("default_emotion = \"\""));
        assert!(!text.contains("baldie"));
    }

    #[test]
    fn switch_character_rejects_traversal_and_injection() {
        let dir = tempfile::tempdir().unwrap();
        let chars = dir.path().join("assets/characters");
        std::fs::create_dir_all(&chars).unwrap();
        let cfg = write_cfg(&dir, "[engine]\nasset_root = \"x\"\n");
        for bad in [
            "../evil",
            "a/b",
            "a\\b",
            "a\"b",
            "name\nasset_root = \"evil\"",
            "x=y",
            "sp ace",
            "",
        ] {
            assert!(
                switch_character(&cfg, &chars, bad, &WatchState::shared())
                    .is_err(),
                "expected rejection: {bad:?}"
            );
        }
        // File untouched by the rejected attempts.
        assert!(std::fs::read_to_string(&cfg)
            .unwrap()
            .contains("asset_root = \"x\""));
    }

    #[test]
    fn switch_character_requires_existing_dir() {
        let dir = tempfile::tempdir().unwrap();
        let chars = dir.path().join("assets/characters");
        std::fs::create_dir_all(chars.join("real")).unwrap();
        let cfg = write_cfg(&dir, "[engine]\nasset_root = \"x\"\n");
        let err = switch_character(&cfg, &chars, "typo", &WatchState::shared());
        assert!(err.is_err());
        assert!(err.unwrap_err().to_string().contains("unknown character"));
    }

    #[test]
    fn switch_character_only_rewrites_inside_engine_section() {
        let dir = tempfile::tempdir().unwrap();
        let chars = dir.path().join("assets/characters");
        std::fs::create_dir_all(chars.join("fudder")).unwrap();
        let cfg = write_cfg(
            &dir,
            // A decoy `asset_root`-prefixed line in another section.
            "[other]\nasset_root_note = \"keep me\"\n[engine]\nasset_root = \"assets/characters/baldie\"\n",
        );
        switch_character(&cfg, &chars, "fudder", &WatchState::shared())
            .unwrap();
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("asset_root_note = \"keep me\""));
        assert!(text.contains("asset_root = \"assets/characters/fudder\""));
    }

    #[test]
    fn switch_character_atomic_write_leaves_no_temp() {
        let dir = tempfile::tempdir().unwrap();
        let chars = dir.path().join("assets/characters");
        std::fs::create_dir_all(chars.join("fudder")).unwrap();
        let cfg = write_cfg(&dir, "[engine]\nasset_root = \"x\"\n");
        switch_character(&cfg, &chars, "fudder", &WatchState::shared())
            .unwrap();
        assert!(!cfg.with_extension("toml.tmp").exists());
    }

    #[test]
    fn find_subsequence_finds_header_end() {
        assert_eq!(
            find_subsequence(b"GET /x\r\n\r\nbody", b"\r\n\r\n"),
            Some(6)
        );
        assert_eq!(find_subsequence(b"nope", b"\r\n\r\n"), None);
    }

    #[tokio::test]
    async fn bind_with_retry_waits_for_the_port_and_recovers() {
        // Hold an ephemeral port so the first binds fail, start the retrier
        // (as a task, exactly like spawn_server does), then free the port and
        // confirm it eventually binds.
        let holder = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = holder.local_addr().unwrap();
        let (_shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let retrier = tokio::spawn(async move {
            bind_with_retry(
                target,
                &mut shutdown_rx,
                Duration::from_millis(5),
                Duration::from_millis(20),
            )
            .await
        });
        // Still retrying while the port is held elsewhere.
        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(
            !retrier.is_finished(),
            "must keep retrying while the port is taken"
        );
        drop(holder);
        let listener = tokio::time::timeout(Duration::from_secs(2), retrier)
            .await
            .expect("binds soon after the port frees")
            .expect("task not cancelled")
            .expect("listener returned");
        assert_eq!(listener.local_addr().unwrap(), target);
    }

    #[tokio::test]
    async fn bind_with_retry_stops_on_shutdown() {
        // Port held for the whole test: the only way out is the shutdown
        // signal, proving shutdown cancels the retry loop.
        let holder = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = holder.local_addr().unwrap();
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
        let retrier = tokio::spawn(async move {
            bind_with_retry(
                target,
                &mut shutdown_rx,
                Duration::from_millis(5),
                Duration::from_millis(20),
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        shutdown_tx.send(true).unwrap();
        let out = tokio::time::timeout(Duration::from_secs(2), retrier)
            .await
            .expect("returns promptly on shutdown")
            .expect("task not cancelled");
        assert!(out.is_none());
        drop(holder);
    }
}
