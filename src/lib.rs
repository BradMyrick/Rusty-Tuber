//! Rusty-Tuber library crate: configuration, asset catalog, audio analysis,
//! avatar state machine, the virtual-webcam compositor, and control surfaces
//! (stdin, OSC, HTTP). The `rusty-tuber` binary in [`src/main.rs`](../main.rs)
//! is a thin CLI wrapper over these modules.

pub mod assets;
pub mod audio;
pub mod compositor;
pub mod config;
pub mod control;
pub mod http_control;
pub mod osc;
pub mod protocol;
pub mod state;
pub mod viseme;
#[cfg(target_os = "linux")]
pub mod webcam;

use anyhow::Result;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, mpsc, watch, Notify};
use tracing::{info, warn};

/// Why a pipeline core finished. See [`run_with_path`].
enum CoreExit {
    /// A shutdown signal or the `quit` command: exit the process.
    Shutdown,
    /// A reload was requested (HTTP/OSC/stdin/config watch): rebuild.
    Reload,
}

/// Bring up the headless avatar pipeline for a validated [`config::AppConfig`],
/// locating `config.toml` at the default path. See [`run_with_path`].
pub async fn run(cfg: config::AppConfig) -> Result<()> {
    run_with_path(cfg, PathBuf::from("config.toml")).await
}

/// Bring up the headless avatar pipeline, supervised.
///
/// The pipeline core (assets, state, render, audio, viseme classifier) is
/// built by [`run_core`]. The **control surfaces** — stdin reader, HTTP
/// control plane, OSC server, config watcher — are process-lifetime and route
/// through the swappable [`control::CoreHandles`] slot, so they survive
/// reloads and keep working even while no core is running (e.g. a config that
/// fails to load), which is exactly when remote recovery matters.
///
/// When anything requests a reload — `POST /reload`, OSC `/reload`, the
/// `reload` stdin command, or a change to `config.toml` on disk (when
/// `[control].watch_config`) — the core is torn down and rebuilt from a
/// freshly re-read config, without restarting the process. A config that
/// fails to re-parse keeps the previous core running.
///
/// Bind settings of the control surfaces (`[control].http_addr`, `[osc]`
/// addresses) are read once at startup; everything else hot-reloads.
pub async fn run_with_path(
    cfg: config::AppConfig,
    cfg_path: PathBuf,
) -> Result<()> {
    let mut cfg = cfg;

    // --- Process-lifetime signals & control surfaces ------------------------
    // `reload` uses `notify_one` (permit-storing): a reload requested while a
    // core is still being built is remembered, not silently dropped.
    let reload = Arc::new(Notify::new());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let cores = control::CoreHandles::new();
    let status = http_control::ControlStatus::new();
    let watch_state = http_control::WatchState::shared();
    let watch_enabled = Arc::new(AtomicBool::new(cfg.control.watch_config));

    if cfg.control.enabled {
        http_control::spawn_server(
            cores.clone(),
            reload.clone(),
            shutdown_tx.clone(),
            status.clone(),
            cfg.control.clone(),
            cfg_path.clone(),
            watch_state.clone(),
        )
        .await;
    }
    if cfg.osc.enabled {
        osc::spawn_server(cores.clone(), cfg.osc.clone(), reload.clone()).await;
    }
    http_control::spawn_config_watcher(
        cfg_path.clone(),
        reload.clone(),
        watch_state.clone(),
        watch_enabled.clone(),
    );
    control::spawn_stdin(cores.clone(), reload.clone(), shutdown_tx.clone());

    loop {
        match run_core(
            cfg.clone(),
            reload.clone(),
            shutdown_rx.clone(),
            cores.clone(),
            status.clone(),
        )
        .await
        {
            CoreExit::Shutdown => {
                let _ = shutdown_tx.send(true);
                info!("shutdown complete");
                return Ok(());
            }
            CoreExit::Reload => {
                info!("reloading pipeline from {}", cfg_path.display());
                match config::AppConfig::from_path(&cfg_path) {
                    Ok(new) => {
                        watch_enabled
                            .store(new.control.watch_config, Ordering::Relaxed);
                        cfg = new;
                    }
                    Err(e) => warn!(
                        error = %format!("{e:#}"),
                        "config re-read failed; continuing with the previous config"
                    ),
                }
            }
        }
    }
}

/// Build and run one incarnation of the pipeline until shutdown or reload.
async fn run_core(
    cfg: config::AppConfig,
    reload: Arc<Notify>,
    shutdown_rx: watch::Receiver<bool>,
    cores: Arc<control::CoreHandles>,
    status: Arc<http_control::ControlStatus>,
) -> CoreExit {
    // Per-core stop flag: set during teardown so OS threads (audio capture,
    // viseme classifier) exit promptly instead of lingering until their next
    // event.
    let stop_flag = Arc::new(AtomicBool::new(false));

    // --- Asset catalog -----------------------------------------------------
    let catalog = match assets::AssetCatalog::load(&cfg.engine.asset_root) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            return core_failed(e, reload, shutdown_rx, &cores, &status).await
        }
    };
    info!(
        emotions = ?catalog.emotions().collect::<Vec<_>>(),
        base = ?catalog.catalog().base,
        "loaded asset catalog"
    );
    // Resolve the resting emotion: an empty value or a known emotion is used
    // as-is (empty means the base/default eyes); an unknown name falls back to
    // the default eyes with a warning.
    let default_emotion = if cfg.engine.default_emotion.is_empty()
        || catalog.has_emotion(&cfg.engine.default_emotion)
    {
        cfg.engine.default_emotion.clone()
    } else {
        warn!(
            configured = %cfg.engine.default_emotion,
            "configured default emotion is not in the catalog; using the default eyes"
        );
        String::new()
    };

    // --- Channels & state task ---------------------------------------------
    let mouth_config = match cfg.thresholds.to_mouth_config() {
        Ok(m) => m,
        Err(e) => {
            return core_failed(e, reload, shutdown_rx, &cores, &status).await
        }
    };
    let envelope =
        audio::EnvelopeControl::new(cfg.audio.attack_ms, cfg.audio.release_ms);
    let (out_w, out_h) = cfg.webcam.output_dims();
    let compositor = match compositor::Compositor::new(
        catalog.clone(),
        &cfg.engine.asset_root,
        Some((out_w, out_h)),
    ) {
        Ok(c) => Arc::new(c),
        Err(e) => {
            return core_failed(e, reload, shutdown_rx, &cores, &status).await
        }
    };
    let anim_count: usize =
        compositor.anim_config().iter().map(|c| c.instances).sum();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<state::StateCommand>();
    // Broadcast channel is the library observation seam: a program embedding
    // this crate can subscribe to mirror avatar state. The headless binary has
    // no subscribers, so sends are effectively free (immediate `Err`).
    let (bcast_tx, _) = broadcast::channel::<protocol::ServerMessage>(256);

    // Render pipeline: state task → RenderRequest (watch) → render thread →
    // Frame (watch) → webcam. The state task never blocks on compositing; the
    // render thread always works from the latest state.
    let (render_tx, render_rx) =
        tokio::sync::watch::channel(state::RenderRequest {
            emotion: None,
            mouth: protocol::MouthState::Closed,
            viseme: None,
            eyes: protocol::EyeState::Open,
            anim_frames: vec![0; anim_count],
            idle: false,
            version: 0,
        });
    let init_frame = compositor.render(
        if default_emotion.is_empty() {
            None
        } else {
            Some(&default_emotion)
        },
        protocol::MouthState::Closed,
        None,
        protocol::EyeState::Open,
        &[],
        false,
        (0, 0),
    );
    let (frame_tx, _) =
        tokio::sync::watch::channel(std::sync::Arc::new(init_frame));
    #[cfg(target_os = "linux")]
    let webcam_rx = frame_tx.subscribe();

    // Shared smoothed-volume atomic: the audio callback writes it and the
    // render thread reads it to drive head motion (lock-free, no extra hop
    // through the state task).
    let volume_atomic =
        Arc::new(std::sync::atomic::AtomicU32::new(0.0f32.to_bits()));

    // Producer cadence matches the device's advertised frame rate so renders
    // never outpace what the webcam can sink (and what it advertises via S_PARM).
    let render_frame_min =
        std::time::Duration::from_secs_f32(1.0 / cfg.webcam.fps as f32);
    let render_handle = state::spawn_renderer(
        compositor.clone(),
        render_rx,
        frame_tx.clone(),
        render_frame_min,
        cfg.motion.clone(),
        volume_atomic.clone(),
    );
    supervise_thread("render", render_handle);

    let state_handle = state::spawn(
        catalog.clone(),
        mouth_config.clone(),
        cfg.mouth.mode,
        envelope.clone(),
        cfg.timers.clone(),
        default_emotion.clone(),
        anim_count,
        cfg.idle.timeout_secs,
        compositor.has_idle_layer(),
        cmd_tx.clone(),
        cmd_rx,
        bcast_tx.clone(),
        render_tx,
    );

    state::spawn_blink_scheduler(cmd_tx.clone(), cfg.blink.clone());
    state::spawn_anim_scheduler(cmd_tx.clone(), compositor.anim_config());

    // Publish the running core to the process-lifetime control surfaces
    // (stdin/HTTP/OSC route through `cores`; the HTTP /status reflects it).
    cores.install(control::CoreControl {
        cmd_tx: cmd_tx.clone(),
        catalog: catalog.clone(),
    });
    status
        .set_core(
            cfg.engine
                .asset_root
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("")
                .to_string(),
            format!("{:?}", cfg.mouth.mode).to_lowercase(),
        )
        .await;
    status.pipeline_up.store(true, Ordering::Relaxed);
    http_control::spawn_state_mirror(bcast_tx.subscribe(), status.clone());

    // Optional outbound OSC state mirror (needs this core's broadcast).
    if cfg.osc.enabled && !cfg.osc.send_addr.is_empty() {
        match cfg.osc.send_addr.parse::<std::net::SocketAddr>() {
            Ok(addr) => osc::spawn_client(bcast_tx.subscribe(), addr),
            Err(_) => warn!(
                addr = %cfg.osc.send_addr,
                "OSC state mirror disabled (bad send_addr)"
            ),
        }
    }

    // --- Virtual webcam sink (Linux v4l2loopback) --------------------------
    #[cfg(target_os = "linux")]
    if cfg.webcam.enabled {
        match (webcam::find_device(&cfg.webcam.device), cfg.webcam.background_rgb()) {
            (Some(dev), Ok(solid)) => {
                match webcam::Background::load(
                    &cfg.webcam.background_image,
                    solid,
                    (out_w, out_h),
                ) {
                    Ok(bg) => {
                        match webcam::spawn_webcam(
                            webcam_rx,
                            dev.clone(),
                            bg,
                            cfg.webcam.format,
                            cfg.webcam.fps,
                            cfg.webcam.steady,
                        ) {
                            Ok(handle) => {
                                supervise_thread("webcam", handle)
                            }
                            Err(e) => warn!(
                                error = %format!("{e:#}"),
                                "webcam output disabled"
                            ),
                        }
                    }
                    Err(e) => warn!(
                        error = %format!("{e:#}"),
                        "webcam disabled (could not load [webcam].background_image)",
                    ),
                }
            }
            (None, _) => warn!(
                "no v4l2loopback device found; webcam disabled. \
                 install/enable with: sudo apt install v4l2loopback-dkms && sudo modprobe v4l2loopback"
            ),
            (_, Err(e)) => warn!(error = %format!("{e:#}"), "webcam disabled (bad config)"),
        }
    }
    #[cfg(not(target_os = "linux"))]
    if cfg.webcam.enabled {
        warn!("webcam output is only supported on Linux; ignoring [webcam].enabled");
    }

    // --- Audio capture (dedicated OS thread; cpal Stream lives there) -------
    // `run_capture_loop` supervises the stream for the life of the core: it
    // retries start-up failures, restarts on stream errors (e.g. a USB mic
    // unplug), and re-picks a changed default input device. It returns when
    // the core's stop flag is set (reload/shutdown teardown).
    let audio_cmd_tx = cmd_tx.clone();
    let audio_volume = volume_atomic.clone();

    // In viseme mode, the audio callback also feeds mono samples into a
    // lock-free ring buffer for the classifier thread. Levels mode needs no
    // ring buffer.
    let viseme_mode = cfg.mouth.mode == protocol::MouthMode::Visemes;
    let sample_ring: Option<audio::SampleRing> = if viseme_mode {
        // One second of samples is ample headroom for the classifier's context
        // window; a stalled consumer skips ahead to live audio (see
        // spawn_viseme) rather than accumulating latency.
        Some(Arc::new(ringbuf::HeapRb::<f32>::new(
            cfg.audio.sample_rate as usize,
        )))
    } else {
        None
    };

    // The live stream's actual sample rate, published by the audio callback
    // (a device-default fallback may differ from the configured rate). The
    // classifier rebuilds its mel filterbank when this changes.
    let effective_rate =
        Arc::new(std::sync::atomic::AtomicU32::new(cfg.audio.sample_rate));

    if let (true, Some(ring)) = (viseme_mode, sample_ring.clone()) {
        let model = viseme::build_model(&cfg.viseme);
        let viseme_handle = viseme::spawn_viseme(
            ringbuf::Cons::new(ring.clone()),
            cfg.viseme.clone(),
            cfg.audio.sample_rate,
            effective_rate.clone(),
            stop_flag.clone(),
            model,
            cmd_tx.clone(),
        );
        supervise_thread("viseme classifier", viseme_handle);
    }

    let audio_stop = stop_flag.clone();
    let audio_handle = std::thread::spawn(move || {
        audio::run_capture_loop(
            cfg.audio,
            envelope,
            audio_volume,
            audio_cmd_tx,
            sample_ring,
            effective_rate,
            audio_stop,
        );
    });
    supervise_thread("audio capture", audio_handle);

    info!(
        "rusty-tuber running headless; type `help` on stdin for commands, \
         Ctrl-C to quit"
    );

    // --- Run until shutdown / reload ----------------------------------------
    let signal = shutdown_signal();
    tokio::pin!(signal);
    let mut shutdown_rx = shutdown_rx;
    let mut state_handle = state_handle;
    let exit = tokio::select! {
        _ = &mut signal => {
            info!("received shutdown signal");
            CoreExit::Shutdown
        }
        _ = shutdown_rx.changed() => {
            info!("shutdown requested via control interface");
            CoreExit::Shutdown
        }
        _ = reload.notified() => CoreExit::Reload,
        _ = &mut state_handle => {
            info!("state task ended; shutting down");
            CoreExit::Shutdown
        }
    };

    // --- Tear down ---------------------------------------------------------
    // Retire the core's control handles first (frontends get a clean 503
    // instead of sending into a dying channel), then signal the OS threads,
    // stop the state task, and give the webcam fd a beat to close so the next
    // core can reopen the device.
    cores.clear();
    status.pipeline_up.store(false, Ordering::Relaxed);
    stop_flag.store(true, Ordering::Relaxed);
    let _ = cmd_tx.send(state::StateCommand::Shutdown);
    let _ = state_handle.await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    exit
}

/// A core that failed to build: log loudly, mark the pipeline down for the
/// control surfaces (they answer 503 / recovery hints), and wait for a reload
/// (someone fixes `config.toml`) or a shutdown. The process-lifetime control
/// surfaces (stdin `reload`, `POST /reload`, the config watcher) keep working
/// — this is how a broken config is recovered remotely.
async fn core_failed(
    e: anyhow::Error,
    reload: Arc<Notify>,
    shutdown_rx: watch::Receiver<bool>,
    cores: &Arc<control::CoreHandles>,
    status: &Arc<http_control::ControlStatus>,
) -> CoreExit {
    warn!(
        error = %format!("{e:#}"),
        "pipeline failed to build; not started. Fix config.toml, then \
         reload (stdin `reload`, POST /reload, or just save the file when \
         watch_config is on)."
    );
    cores.clear();
    status.pipeline_up.store(false, Ordering::Relaxed);
    let signal = shutdown_signal();
    tokio::pin!(signal);
    let mut shutdown_rx = shutdown_rx;
    tokio::select! {
        _ = &mut signal => CoreExit::Shutdown,
        _ = shutdown_rx.changed() => CoreExit::Shutdown,
        _ = reload.notified() => CoreExit::Reload,
    }
}

/// Watch a pipeline OS thread: log (once, loudly) if it dies from a panic
/// instead of exiting cleanly, so a dead subsystem is visible rather than a
/// silently half-alive pipeline. The supervisor thread exits as soon as the
/// supervised thread does.
fn supervise_thread(name: &'static str, handle: std::thread::JoinHandle<()>) {
    std::thread::spawn(move || match handle.join() {
        Ok(()) => {}
        Err(_) => tracing::error!(
            thread = name,
            "pipeline thread panicked; its subsystem is degraded until reload"
        ),
    });
}

/// Wait for Ctrl-C / SIGTERM.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("installing Ctrl-C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        tokio::signal::unix::signal(
            tokio::signal::unix::SignalKind::terminate(),
        )
        .expect("installing SIGTERM handler")
        .recv()
        .await;
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => info!("received Ctrl-C, shutting down"),
        _ = terminate => info!("received SIGTERM, shutting down"),
    }
}
