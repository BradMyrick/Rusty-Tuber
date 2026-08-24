//! OSC control surface (UDP).
//!
//! An inbound OSC server maps messages onto the avatar's [`StateCommand`]
//! channel — the same surface the stdin reader drives — so a Stream Deck,
//! a Companion OSC button, or any OSC client can trigger emotions, force the
//! mouth/eyes, or change the resting face. An optional outbound stream mirrors
//! avatar state back as OSC for a dashboard display.
//!
//! ## Inbound addresses
//!
//! | address        | argument              | effect                         |
//! |----------------|-----------------------|--------------------------------|
//! | `/emotion`     | string name           | trigger an eye-expression set  |
//! | `/clear`       | —                     | drop the emotion override      |
//! | `/default`     | string name           | change the resting emotion     |
//! | `/mouth`       | int 0–3 or name       | force a mouth level            |
//! | `/mouth/auto`  | —                     | resume mic-driven mouth        |
//! | `/viseme`      | int 0–8 or name       | force a viseme shape           |
//! | `/viseme/auto` | —                     | resume the viseme classifier   |
//! | `/eyes`        | int 0–1 or name       | force eyes open/closed         |
//! | `/eyes/auto`   | —                     | resume blinking                |
//! | `/reload`      | —                     | rebuild the pipeline from disk |
//!
//! ## Outbound addresses
//!
//! With `[osc].send_addr` set, every visible state change emits
//! `/state <emotion:s> <mouth:s> <eyes:s> <volume:f> <idle_smile:T/F>`.

use crate::config::OscSettings;
use crate::control::{emotion_warning, CoreHandles};
use crate::protocol::{EyeState, MouthState, ServerMessage, Viseme};
use crate::state::StateCommand;
use rosc::{OscMessage, OscPacket, OscType};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::UdpSocket;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

/// Maximum inbound datagram we accept (far larger than any control message).
const MAX_DATAGRAM: usize = 4096;

/// Translate one OSC message into a [`StateCommand`], or `None` if the address
/// isn't one we handle. Pure (no I/O) so it is unit-testable.
pub fn map_message(msg: &OscMessage) -> Option<StateCommand> {
    match msg.addr.as_str() {
        "/emotion" => msg
            .args
            .first()
            .and_then(string)
            .map(StateCommand::TriggerEmotion),
        "/clear" => Some(StateCommand::ClearOverride),
        "/default" => msg
            .args
            .first()
            .and_then(string)
            .map(StateCommand::SetDefault),
        "/mouth" => msg
            .args
            .first()
            .and_then(mouth)
            .map(StateCommand::SetMouthOverride),
        "/mouth/auto" => Some(StateCommand::ClearMouthOverride),
        "/viseme" => msg
            .args
            .first()
            .and_then(viseme)
            .map(StateCommand::SetVisemeOverride),
        "/viseme/auto" => Some(StateCommand::ClearMouthOverride),
        "/eyes" => msg
            .args
            .first()
            .and_then(eyes)
            .map(StateCommand::SetEyesOverride),
        "/eyes/auto" => Some(StateCommand::ClearEyesOverride),
        _ => None,
    }
}

fn string(t: &OscType) -> Option<String> {
    match t {
        OscType::String(s) => Some(s.clone()),
        _ => None,
    }
}

/// Accept a mouth level as a string name or an int 0–3 (closed…open).
fn mouth(t: &OscType) -> Option<MouthState> {
    match t {
        OscType::String(s) => MouthState::from_str_ci(s),
        OscType::Int(n) => match *n {
            0 => Some(MouthState::Closed),
            1 => Some(MouthState::Partial),
            2 => Some(MouthState::Medium),
            3 => Some(MouthState::Open),
            _ => None,
        },
        _ => None,
    }
}

/// Accept a viseme shape by string name (e.g. "s_z"), or by its index in
/// [`Viseme::ALL`] (0=aa_ah … 8=l_r).
fn viseme(t: &OscType) -> Option<Viseme> {
    match t {
        OscType::String(s) => Viseme::from_str_ci(s),
        OscType::Int(n) => Viseme::ALL.get(*n as usize).copied(),
        _ => None,
    }
}

/// Accept an eye state as a string name or an int 0=open/1=closed.
fn eyes(t: &OscType) -> Option<EyeState> {
    match t {
        OscType::String(s) => EyeState::from_str_ci(s),
        OscType::Int(n) => match *n {
            0 => Some(EyeState::Open),
            1 => Some(EyeState::Closed),
            _ => None,
        },
        _ => None,
    }
}

/// Spawn the inbound OSC server (process-lifetime): binds a UDP socket and
/// forwards recognised messages onto the command channel of whatever pipeline
/// core is currently running (via [`CoreHandles`]), so the surface survives
/// hot reloads. Runs as a tokio task — `UdpSocket::recv_from` is fully async
/// and cancellable, unlike the blocking stdin read that forces [`control`]
/// onto its own OS thread. Bind settings (`listen_addr`, `enabled`) are read
/// once at startup; everything else hot-reloads.
pub async fn spawn_server(
    cores: Arc<CoreHandles>,
    cfg: OscSettings,
    reload: std::sync::Arc<tokio::sync::Notify>,
) -> Option<SocketAddr> {
    let listen_addr: SocketAddr = match cfg.listen_addr.parse() {
        Ok(a) => a,
        Err(e) => {
            warn!(error = %e, addr = %cfg.listen_addr, "OSC server disabled (bad listen_addr)");
            return None;
        }
    };
    let socket = match UdpSocket::bind(listen_addr).await {
        Ok(s) => s,
        Err(e) => {
            warn!(error = %e, addr = %listen_addr, "OSC server disabled (bind failed)");
            return None;
        }
    };
    let bound = socket.local_addr().ok();
    if let Some(a) = &bound {
        info!(addr = %a, "OSC control server listening");
    }
    tokio::spawn(async move {
        let mut buf = vec![0u8; MAX_DATAGRAM];
        loop {
            let (n, _peer) = match socket.recv_from(&mut buf).await {
                Ok(r) => r,
                Err(e) => {
                    debug!(error = %e, "OSC recv error");
                    continue;
                }
            };
            let packet = match rosc::decoder::decode_udp(&buf[..n]) {
                Ok((_, p)) => p,
                Err(e) => {
                    debug!(error = %e, "OSC decode error");
                    continue;
                }
            };
            match packet {
                OscPacket::Message(m) => {
                    // Supervisor-level action: rebuild the pipeline from disk.
                    if m.addr == "/reload" {
                        info!("OSC /reload: rebuilding pipeline");
                        reload.notify_one();
                        continue;
                    }
                    let Some(cmd) = map_message(&m) else {
                        debug!(addr = %m.addr, "unrecognized OSC address");
                        continue;
                    };
                    // Route into the current core (if any). A send failure
                    // just means the core is mid-teardown; the next message
                    // re-fetches the handles.
                    if let Some(core) = cores.current() {
                        if let Some(w) = emotion_warning(&cmd, &core.catalog) {
                            warn!("{w}");
                        }
                        let _ = core.cmd_tx.send(cmd);
                    } else {
                        warn!(
                            "pipeline is not running (config failed to load); \
                             OSC command ignored"
                        );
                    }
                }
                OscPacket::Bundle(_) => {
                    debug!("OSC bundles are not supported; ignoring");
                }
            }
        }
    });
    bound
}

/// Spawn the outbound state mirror: subscribes to the `ServerMessage` broadcast
/// and re-sends each `StateUpdate` as `/state` to `send_addr`. A slow/lagged
/// subscriber just skips intermediate states (best-effort display).
pub fn spawn_client(
    mut rx: broadcast::Receiver<ServerMessage>,
    send_addr: SocketAddr,
) {
    tokio::spawn(async move {
        let socket = match UdpSocket::bind("0.0.0.0:0").await {
            Ok(s) => s,
            Err(e) => {
                warn!(error = %e, "OSC state mirror disabled (bind failed)");
                return;
            }
        };
        info!(addr = %send_addr, "OSC state mirror started");
        loop {
            match rx.recv().await {
                Ok(ServerMessage::StateUpdate {
                    emotion,
                    mouth,
                    eyes,
                    volume,
                    idle_smile,
                    viseme,
                    ..
                }) => {
                    let msg = OscMessage {
                        addr: "/state".to_string(),
                        args: vec![
                            OscType::String(emotion),
                            OscType::String(mouth.as_str().to_string()),
                            OscType::String(eyes.as_str().to_string()),
                            OscType::Float(volume),
                            OscType::Bool(idle_smile),
                            OscType::String(
                                viseme
                                    .map(|v| v.as_str().to_string())
                                    .unwrap_or_default(),
                            ),
                        ],
                    };
                    let bytes =
                        match rosc::encoder::encode(&OscPacket::Message(msg)) {
                            Ok(b) => b,
                            Err(e) => {
                                debug!(error = %e, "OSC encode error");
                                continue;
                            }
                        };
                    if let Err(e) = socket.send_to(&bytes, send_addr).await {
                        debug!(error = %e, "OSC send error");
                    }
                }
                Ok(_) => {} // config-update messages are not mirrored
                Err(broadcast::error::RecvError::Lagged(_)) => {
                    debug!("OSC state mirror lagged; skipping ahead");
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(addr: &str, args: Vec<OscType>) -> OscMessage {
        OscMessage {
            addr: addr.to_string(),
            args,
        }
    }

    #[test]
    fn maps_emotion_and_clear() {
        assert_eq!(
            map_message(&msg(
                "/emotion",
                vec![OscType::String("happy".into())]
            )),
            Some(StateCommand::TriggerEmotion("happy".into()))
        );
        assert_eq!(
            map_message(&msg("/clear", vec![])),
            Some(StateCommand::ClearOverride)
        );
        assert_eq!(
            map_message(&msg("/default", vec![OscType::String("calm".into())])),
            Some(StateCommand::SetDefault("calm".into()))
        );
    }

    #[test]
    fn maps_mouth_by_string_and_int() {
        assert_eq!(
            map_message(&msg("/mouth", vec![OscType::String("open".into())])),
            Some(StateCommand::SetMouthOverride(MouthState::Open))
        );
        assert_eq!(
            map_message(&msg("/mouth", vec![OscType::Int(2)])),
            Some(StateCommand::SetMouthOverride(MouthState::Medium))
        );
        assert_eq!(
            map_message(&msg("/mouth/auto", vec![])),
            Some(StateCommand::ClearMouthOverride)
        );
        // out-of-range int → no command
        assert_eq!(map_message(&msg("/mouth", vec![OscType::Int(9)])), None);
    }

    #[test]
    fn maps_viseme_by_string_and_int() {
        assert_eq!(
            map_message(&msg("/viseme", vec![OscType::String("s_z".into())])),
            Some(StateCommand::SetVisemeOverride(Viseme::Sz))
        );
        assert_eq!(
            map_message(&msg("/viseme", vec![OscType::Int(8)])),
            Some(StateCommand::SetVisemeOverride(Viseme::LR))
        );
        assert_eq!(
            map_message(&msg("/viseme/auto", vec![])),
            Some(StateCommand::ClearMouthOverride)
        );
        // out-of-range int → no command
        assert_eq!(map_message(&msg("/viseme", vec![OscType::Int(9)])), None);
    }

    #[test]
    fn maps_eyes_by_string_and_int() {
        assert_eq!(
            map_message(&msg("/eyes", vec![OscType::String("closed".into())])),
            Some(StateCommand::SetEyesOverride(EyeState::Closed))
        );
        assert_eq!(
            map_message(&msg("/eyes", vec![OscType::Int(0)])),
            Some(StateCommand::SetEyesOverride(EyeState::Open))
        );
        assert_eq!(
            map_message(&msg("/eyes/auto", vec![])),
            Some(StateCommand::ClearEyesOverride)
        );
    }

    #[test]
    fn unknown_addresses_and_bad_args_are_ignored() {
        assert_eq!(map_message(&msg("/bogus", vec![])), None);
        assert_eq!(map_message(&msg("/emotion", vec![])), None);
        assert_eq!(
            map_message(&msg("/mouth", vec![OscType::Float(1.5)])),
            None
        );
    }

    // --- End-to-end: real UDP round-trips through the decode/encode path -----

    /// A minimal real catalog on a temp dir (one base body + a mouth set).
    fn temp_catalog() -> Arc<crate::assets::AssetCatalog> {
        let d = tempfile::tempdir().unwrap();
        let root = d.path().to_path_buf();
        std::fs::create_dir_all(root.join("base")).unwrap();
        std::fs::create_dir_all(root.join("mouths")).unwrap();
        std::fs::write(root.join("base/body.png"), b"png").unwrap();
        std::fs::write(root.join("mouths/closed.png"), b"png").unwrap();
        std::fs::write(root.join("mouths/open.png"), b"png").unwrap();
        // Keep the tempdir alive for the catalog's lifetime by leaking it
        // (test-only; the OS reclaims at process exit).
        std::mem::forget(d);
        Arc::new(crate::assets::AssetCatalog::load(&root).unwrap())
    }

    #[tokio::test]
    async fn server_receives_and_forwards_osc_command() {
        use crate::control::{CoreControl, CoreHandles};

        let (cmd_tx, mut cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<StateCommand>();
        let cores = CoreHandles::new();
        cores.install(CoreControl {
            cmd_tx,
            catalog: temp_catalog(),
        });
        let cfg = OscSettings {
            enabled: true,
            listen_addr: "127.0.0.1:0".to_string(),
            send_addr: String::new(),
        };
        let bound = spawn_server(
            cores.clone(),
            cfg,
            Arc::new(tokio::sync::Notify::new()),
        )
        .await
        .expect("server bound");

        let msg = OscMessage {
            addr: "/mouth".to_string(),
            args: vec![OscType::Int(3)],
        };
        let bytes = rosc::encoder::encode(&OscPacket::Message(msg)).unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.send_to(&bytes, bound).await.unwrap();

        let cmd = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            cmd_rx.recv(),
        )
        .await
        .expect("command arrived in time")
        .expect("channel open");
        assert_eq!(cmd, StateCommand::SetMouthOverride(MouthState::Open));
    }

    #[tokio::test]
    async fn osc_reload_fires_the_shared_reload_signal() {
        use crate::control::{CoreControl, CoreHandles};

        let (cmd_tx, _cmd_rx) =
            tokio::sync::mpsc::unbounded_channel::<StateCommand>();
        let cores = CoreHandles::new();
        cores.install(CoreControl {
            cmd_tx,
            catalog: temp_catalog(),
        });
        let cfg = OscSettings {
            enabled: true,
            listen_addr: "127.0.0.1:0".to_string(),
            send_addr: String::new(),
        };
        let reload = Arc::new(tokio::sync::Notify::new());
        let waiter = reload.notified();
        tokio::pin!(waiter);
        let bound = spawn_server(cores, cfg, reload.clone())
            .await
            .expect("server bound");

        let msg = OscMessage {
            addr: "/reload".to_string(),
            args: vec![],
        };
        let bytes = rosc::encoder::encode(&OscPacket::Message(msg)).unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.send_to(&bytes, bound).await.unwrap();

        tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("reload signal fired");
    }

    #[tokio::test]
    async fn client_mirrors_state_update_as_osc() {
        let (bcast_tx, _) = broadcast::channel::<ServerMessage>(8);
        let rx = bcast_tx.subscribe();

        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        spawn_client(rx, addr);

        let _ = bcast_tx.send(ServerMessage::StateUpdate {
            emotion: "happy".into(),
            mouth: MouthState::Open,
            eyes: EyeState::Closed,
            volume: 0.42,
            overridden: true,
            mouth_overridden: false,
            eyes_overridden: true,
            eyes_frame: "/frames/eyes/happy/closed.png".into(),
            mouth_frame: "/frames/mouths/open.png".into(),
            default_emotion: String::new(),
            idle_smile: true,
            viseme: Some(Viseme::Sz),
        });

        let mut buf = vec![0u8; 512];
        let (n, _) = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            listener.recv_from(&mut buf),
        )
        .await
        .expect("state mirrored in time")
        .expect("recv ok");

        let (_, packet) = rosc::decoder::decode_udp(&buf[..n]).unwrap();
        let OscPacket::Message(m) = packet else {
            panic!("expected an OSC message");
        };
        assert_eq!(m.addr, "/state");
        assert_eq!(
            m.args,
            vec![
                OscType::String("happy".into()),
                OscType::String("open".into()),
                OscType::String("closed".into()),
                OscType::Float(0.42),
                OscType::Bool(true),
                OscType::String("s_z".into()),
            ]
        );
    }
}
