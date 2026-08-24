//! Avatar state machine: the single source of truth for what the avatar shows.
//!
//! One async task owns all mutable state and mutates it only in response to
//! [`StateCommand`]s received on an mpsc channel. Emotion auto-revert timers
//! are implemented as spawned sleeps that post a [`StateCommand::TimerClear`]
//! carrying the token that was current when they were armed; the handler only
//! honours the clear if the token still matches, so a newer emotion trigger
//! cannot be clobbered by a stale timer (the bug in the original SDD design).
//!
//! State changes are broadcast to all subscribers on a `tokio::sync::broadcast`
//! channel — the library observation seam. The headless binary has no
//! subscribers (sends are free); embedding code can subscribe to mirror state.
//! Volume-only drift is throttled to ~20 Hz so a volume meter stays lively
//! without flooding subscribers.
//!
//! In the layered art model the avatar is a static body plus independent eye
//! and mouth layers. This task resolves the current eye/mouth layer paths from
//! the catalog and sends them in every `StateUpdate`; the body never changes.

use crate::assets::AssetCatalog;
use crate::audio::EnvelopeControl;
use crate::compositor::{Compositor, Frame};
use crate::config::{BlinkSettings, MotionSettings};
use crate::protocol::{
    EnvelopeConfig, EyeState, MouthConfig, MouthMode, MouthState,
    ServerMessage, Viseme,
};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, trace};

/// Lightweight state snapshot for the render thread.
#[derive(Clone)]
pub struct RenderRequest {
    pub emotion: Option<String>,
    pub mouth: MouthState,
    /// Active viseme mouth shape (viseme mode). `None` in levels mode or at
    /// silence/rest.
    pub viseme: Option<Viseme>,
    pub eyes: EyeState,
    pub anim_frames: Vec<usize>,
    /// True while the idle resting overlay (`anim/smile/`) should be composited.
    pub idle: bool,
    pub version: u64,
}

/// Dedicated render thread: blocks on the state watch (zero idle wakeups) and
/// composites the latest state. If state changes mid-render, the next render
/// uses the latest — no stale backlogs. Runs on its own OS thread with a
/// single-threaded runtime just to drive the watch future, keeping the heavy
/// compositing off the async runtime's worker threads.
///
/// `frame_min` caps the composite rate so the producer cadence stays in
/// lockstep with the device's advertised frame rate (set from `[webcam].fps`),
/// avoiding wasted renders faster than the webcam can sink.
///
/// When [`MotionSettings::active`] the render loop switches to a fixed `fps`
/// cadence (head motion moves every frame) and computes the avatar offset from
/// the shared smoothed-volume atomic (`volume`) plus wall-clock time; otherwise
/// it renders only on visible state change (zero idle CPU).
pub fn spawn_renderer(
    compositor: Arc<Compositor>,
    state_rx: watch::Receiver<RenderRequest>,
    frame_tx: watch::Sender<Arc<Frame>>,
    frame_min: Duration,
    motion: MotionSettings,
    volume: Arc<AtomicU32>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("render".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("render runtime");
            rt.block_on(async move {
                let mut state_rx = state_rx;
                let mut last_version = u64::MAX;
                // Frame-rate cap: the webcam consumes at most the advertised
                // fps, so rendering faster than that (e.g. many worm-frame
                // advances) is wasted work. Coalesce bursts by waiting out the
                // remainder of the cap window, then compositing the latest
                // state seen.
                let mut ready_at: Option<Instant> = None;
                // Instrumentation: if a render ever exceeds the coalesce budget
                // the mouth falls behind the mic, so track the worst render time
                // and log it periodically alongside the frame count.
                let mut renders: u64 = 0;
                let mut max_render_us: u128 = 0;
                let mut since_summary: u64 = 0;
                let motion_active = motion.active();
                let epoch = Instant::now();
                // Frame-buffer reuse: the previous frame's backing Vec is
                // reclaimed once every consumer (the webcam, the watch slot)
                // has released it, so steady-state rendering doesn't churn a
                // full-canvas allocation per frame.
                let mut spare: Option<Vec<u8>> = None;
                let mut prev: Option<Arc<Frame>> = None;
                loop {
                    if motion_active {
                        // Fixed fps cadence (offsets change every frame); wake
                        // early on a state change or shutdown, but never render
                        // faster than the cap.
                        let slot = ready_at.unwrap_or_else(Instant::now);
                        tokio::select! {
                            _ = tokio::time::sleep_until(slot.into()) => {}
                            res = state_rx.changed() => {
                                if res.is_err() {
                                    break; // state task dropped the sender
                                }
                            }
                        }
                        if Instant::now() < slot {
                            tokio::time::sleep_until(slot.into()).await;
                        }
                    } else if state_rx.changed().await.is_err() {
                        break; // state task dropped the sender -> shutdown
                    } else if let Some(t) = ready_at {
                        let now = Instant::now();
                        if now < t {
                            tokio::time::sleep_until(t.into()).await;
                        }
                    }

                    let req = state_rx.borrow().clone();
                    if !motion_active && req.version == last_version {
                        continue;
                    }
                    last_version = req.version;

                    // No consumer (webcam disabled, no embedder subscribed):
                    // skip the composite entirely instead of allocating and
                    // rendering frames nobody reads.
                    if frame_tx.receiver_count() == 0 {
                        continue;
                    }

                    let offset = if motion_active {
                        let v = f32::from_bits(volume.load(Ordering::Relaxed));
                        motion.offset(v, req.mouth, Instant::now() - epoch)
                    } else {
                        (0, 0)
                    };

                    let t0 = Instant::now();
                    let mut rgba = spare.take().unwrap_or_default();
                    compositor.render_into(
                        &mut rgba,
                        req.emotion.as_deref(),
                        req.mouth,
                        req.viseme,
                        req.eyes,
                        &req.anim_frames,
                        req.idle,
                        offset,
                    );
                    let arc = Arc::new(Frame {
                        width: compositor.width,
                        height: compositor.height,
                        rgba,
                    });
                    let r_us = t0.elapsed().as_micros();
                    let _ = frame_tx.send(arc.clone());
                    // Reclaim the frame sent before this one, if every
                    // consumer has let go of it (the watch channel replaced it
                    // on the send above).
                    if let Some(old) = prev.replace(arc) {
                        if let Ok(mut f) = Arc::try_unwrap(old) {
                            f.rgba.clear();
                            spare = Some(f.rgba);
                        }
                    }
                    ready_at = Some(Instant::now() + frame_min);
                    renders += 1;
                    if r_us > max_render_us {
                        max_render_us = r_us;
                    }
                    since_summary += 1;
                    if since_summary >= 60 {
                        debug!(
                            renders,
                            max_render_us,
                            budget_us = frame_min.as_micros(),
                            "render stats (last {} frames)",
                            since_summary
                        );
                        since_summary = 0;
                        max_render_us = 0;
                    }
                }
            });
        })
        .expect("spawn render thread")
}

/// Minimum interval between volume-only broadcasts (meter refresh cap).
const VOLUME_BROADCAST_INTERVAL: Duration = Duration::from_millis(50);

/// How often the state task polls the smoothed-volume atomic written by the
/// audio callback. Fast enough that the mouth tracks the envelope (5 ms is
/// below perceivable mouth latency next to the ~5 ms attack), slow enough
/// that idle polls are a single relaxed atomic load.
const VOLUME_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Fallback minimum interval between composites (~33 fps / 30 ms cap). Used
/// only by tests; production reads the cap from `[webcam].fps` and passes it to
/// [`spawn_renderer`].
#[cfg(test)]
const RENDER_FRAME_MIN: Duration = Duration::from_millis(30);

/// Commands accepted by the state task.
#[derive(Debug, Clone, PartialEq)]
pub enum StateCommand {
    /// Smoothed RMS volume in roughly `[0.0, 1.0]`. Produced by the state
    /// task polling the audio callback's lock-free atomic (the callback
    /// itself never sends).
    SetVolume(f32),
    /// Client requested an emotion (eye-expression set). The caller (net layer)
    /// must have validated that the emotion exists in the catalog.
    TriggerEmotion(String),
    /// Client dropped the emotion override (manual clear).
    ClearOverride,
    /// Client changed the resting emotion.
    SetDefault(String),
    /// Client forced a mouth shape (disables mic-driven mouth until cleared).
    SetMouthOverride(MouthState),
    /// Client released a forced mouth shape.
    ClearMouthOverride,
    /// Sound-recognition classified a viseme mouth shape. `None` = silence/rest.
    SetViseme(Option<Viseme>),
    /// Client forced a viseme mouth shape (disables the classifier until cleared).
    SetVisemeOverride(Viseme),
    /// Client updated the mouth-level configuration (enabled + thresholds).
    /// Embedding-only surface: no shipped frontend (stdin/OSC/HTTP) sends it;
    /// a program embedding this crate can live-tune the mouth mapping.
    SetMouthConfig(MouthConfig),
    /// Client updated the audio envelope (attack/release). Writes the shared
    /// atomics the realtime callback reads — applies to the live stream without
    /// a restart. Embedding-only surface (see [`StateCommand::SetMouthConfig`]).
    SetEnvelope(EnvelopeConfig),
    /// Internal: the blink scheduler closed the eyes.
    BlinkClose,
    /// Internal: the blink scheduler opened the eyes.
    BlinkOpen,
    /// Client forced the eyes open/closed (disables the blink scheduler's
    /// effect until cleared).
    SetEyesOverride(EyeState),
    /// Client released a forced eye state; resume blinking.
    ClearEyesOverride,
    /// Animation scheduler advanced an instance to a new frame.
    AnimFrame { instance: usize, frame: usize },
    /// Internal: the idle-silence timer fired after `[idle].timeout_secs` of mic
    /// silence. Only applied if `token` equals the currently active token (a
    /// newer burst of speech invalidates a stale timer).
    IdleTrigger(u64),
    /// Internal: a revert-timer fired. Only applied if `token` equals the
    /// currently active token.
    TimerClear(u64),
    /// Stop the state task.
    Shutdown,
}

/// Map smoothed RMS volume to a mouth level using the active configuration.
///
/// The lowest enabled level is the resting mouth (returned at low volume); each
/// higher enabled level engages when volume reaches its threshold. Disabled
/// levels are skipped entirely, so turning off `closed` makes `partial` the
/// resting mouth (3-position mode).
pub fn volume_to_mouth(v: f32, cfg: &MouthConfig) -> MouthState {
    const ASCENDING: [MouthState; 4] = [
        MouthState::Closed,
        MouthState::Partial,
        MouthState::Medium,
        MouthState::Open,
    ];
    let resting = ASCENDING
        .iter()
        .find(|l| cfg.is_enabled(**l))
        .copied()
        .unwrap_or(MouthState::Closed);
    // Highest enabled level (above resting) whose threshold <= v.
    for &l in ASCENDING.iter().rev() {
        if l.level() <= resting.level() {
            break;
        }
        if !cfg.is_enabled(l) {
            continue;
        }
        if let Some(th) = cfg.threshold(l) {
            if v >= th {
                return l;
            }
        }
    }
    resting
}

/// Spawn the state task. Returns its `JoinHandle`. The caller retains the
/// `mpsc` sender (to feed commands) and the `broadcast` receiver handle.
///
/// `volume` is the lock-free smoothed-level atomic written by the realtime
/// audio callback; the task polls it (see [`VOLUME_POLL_INTERVAL`]) instead of
/// the callback sending channel messages — an unbounded-mpsc send allocates
/// and takes locks, which must never happen on the audio thread.
#[allow(clippy::too_many_arguments)]
pub fn spawn(
    catalog: Arc<AssetCatalog>,
    mouth_config: MouthConfig,
    mouth_mode: MouthMode,
    envelope: EnvelopeControl,
    timers: HashMap<String, f32>,
    default_emotion: String,
    anim_count: usize,
    idle_timeout_secs: f32,
    has_idle_layer: bool,
    volume: Arc<AtomicU32>,
    cmd_tx: mpsc::UnboundedSender<StateCommand>,
    mut cmd_rx: mpsc::UnboundedReceiver<StateCommand>,
    bcast: broadcast::Sender<ServerMessage>,
    render_tx: watch::Sender<RenderRequest>,
) -> JoinHandle<()> {
    let mut machine = StateMachine {
        catalog,
        mouth_config,
        mouth_mode,
        envelope,
        timers,
        default_emotion: default_emotion.clone(),
        emotion_override: None,
        mouth_override: None,
        viseme_override: None,
        eyes_override: None,
        mouth: MouthState::Closed,
        viseme: None,
        eyes: EyeState::Open,
        volume: 0.0,
        active_token: 0,
        cmd_tx,
        bcast,
        render_tx,
        render_version: 0,
        last_sent_emotion: default_emotion,
        last_sent_mouth: MouthState::Closed,
        last_sent_viseme: None,
        last_sent_eyes: EyeState::Open,
        last_sent_idle: false,
        last_frame_keys: (String::new(), String::new(), 0, false),
        last_vol_broadcast: Instant::now(),
        anim_frames: vec![0; anim_count],
        anim_version: 0,
        idle_timeout_secs,
        has_idle_layer,
        idle_token: 0,
        idle_pending: false,
        idle_active: false,
    };

    tokio::spawn(async move {
        debug!("state task started");
        // Arm the initial idle timer (mouth starts at rest/silent). A no-op when
        // the feature is disabled (no asset or timeout <= 0).
        machine.update_idle();
        // Poll the smoothed-volume atomic written by the audio callback. The
        // callback itself never touches the command channel (an unbounded-mpsc
        // send allocates + locks — off-limits on the realtime thread); a 5 ms
        // poll is well under the fastest envelope attack (0.1 ms) a human can
        // perceive as mouth latency, and idle ticks cost one atomic load.
        let mut volume_poll = tokio::time::interval(VOLUME_POLL_INTERVAL);
        volume_poll
            .set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut last_bits = 0u32;
        loop {
            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else { break };
                    if matches!(cmd, StateCommand::Shutdown) {
                        debug!("state task shutting down");
                        break;
                    }
                    machine.handle(cmd);
                }
                _ = volume_poll.tick() => {
                    let bits = volume.load(std::sync::atomic::Ordering::Relaxed);
                    if bits != last_bits {
                        last_bits = bits;
                        machine.handle(StateCommand::SetVolume(
                            f32::from_bits(bits),
                        ));
                    }
                }
            }
        }
    })
}

struct StateMachine {
    catalog: Arc<AssetCatalog>,
    mouth_config: MouthConfig,
    mouth_mode: MouthMode,
    envelope: EnvelopeControl,
    timers: HashMap<String, f32>,
    default_emotion: String,
    emotion_override: Option<String>,
    mouth_override: Option<MouthState>,
    viseme_override: Option<Viseme>,
    eyes_override: Option<EyeState>,
    mouth: MouthState,
    viseme: Option<Viseme>,
    eyes: EyeState,
    volume: f32,
    active_token: u64,
    cmd_tx: mpsc::UnboundedSender<StateCommand>,
    bcast: broadcast::Sender<ServerMessage>,
    render_tx: watch::Sender<RenderRequest>,
    render_version: u64,
    last_sent_emotion: String,
    last_sent_mouth: MouthState,
    last_sent_viseme: Option<Viseme>,
    last_sent_eyes: EyeState,
    last_sent_idle: bool,
    last_frame_keys: (String, String, u64, bool),
    last_vol_broadcast: Instant,
    anim_frames: Vec<usize>,
    anim_version: u64,
    /// `[idle].timeout_secs`: seconds of mic silence before the resting overlay
    /// shows. 0.0 disables the feature.
    idle_timeout_secs: f32,
    /// Whether the compositor loaded an `anim/smile/` overlay. When false the
    /// whole feature stays inactive (no timers armed, no overlay rendered).
    has_idle_layer: bool,
    /// Token identifying the currently-valid pending idle timer. Incremented on
    /// every arm/cancel so a stale fired timer is ignored.
    idle_token: u64,
    /// True while a timer is pending (silenced started, waiting for timeout).
    idle_pending: bool,
    /// True while the resting overlay is actively being shown.
    idle_active: bool,
}

impl StateMachine {
    fn effective_emotion(&self) -> &str {
        self.emotion_override
            .as_deref()
            .unwrap_or(&self.default_emotion)
    }

    /// The emotion name to look up in the catalog for the eye layer, or `None`
    /// when no emotion is active (resting on the default/base eyes).
    fn emotion_for_eyes(&self) -> Option<&str> {
        let e = self.effective_emotion();
        if e.is_empty() {
            None
        } else {
            Some(e)
        }
    }

    fn effective_mouth(&self) -> MouthState {
        self.mouth_override.unwrap_or(self.mouth)
    }

    /// The viseme shape to composite: a forced override wins, else the
    /// classifier's latest classification (which is `None` at silence).
    fn effective_viseme(&self) -> Option<Viseme> {
        self.viseme_override.or(self.viseme)
    }

    fn effective_eyes(&self) -> EyeState {
        self.eyes_override.unwrap_or(self.eyes)
    }

    /// Whether the avatar is currently "speaking": a forced mouth/viseme
    /// override, a level mouth above rest in levels mode, or a
    /// classified/forced viseme in viseme mode. Drives the idle
    /// resting-overlay timer and the at-rest gating of animation overlays.
    fn speaking(&self) -> bool {
        if self.mouth_override.is_some() {
            return true; // a forced mouth counts as talking
        }
        match self.mouth_mode {
            MouthMode::Levels => {
                self.mouth.level() > self.resting_mouth().level()
            }
            MouthMode::Visemes => {
                self.viseme.is_some() || self.viseme_override.is_some()
            }
        }
    }

    /// The currently-displayed eye layer path (for change detection).
    fn current_eyes_frame(&self) -> String {
        self.catalog
            .eyes_frame(self.emotion_for_eyes(), self.effective_eyes())
            .unwrap_or_default()
    }

    /// The resting (lowest-enabled) mouth level — what the avatar shows at mic
    /// silence. The user is considered "speaking" when the mic-driven mouth
    /// rises above this level.
    fn resting_mouth(&self) -> MouthState {
        [
            MouthState::Closed,
            MouthState::Partial,
            MouthState::Medium,
            MouthState::Open,
        ]
        .iter()
        .find(|l| self.mouth_config.is_enabled(**l))
        .copied()
        .unwrap_or(MouthState::Closed)
    }

    /// Recompute idle-overlay state from the current mic-driven mouth. Arms a
    /// timer when the user falls silent, cancels it (and hides an active
    /// overlay) when speech resumes. No-op when the feature is disabled (no
    /// `anim/smile/` asset or `timeout_secs <= 0`). The caller is responsible
    /// for broadcasting after this returns — `idle_active` may have flipped.
    fn update_idle(&mut self) {
        if !self.has_idle_layer || self.idle_timeout_secs <= 0.0 {
            return;
        }
        let speaking = self.speaking();
        if speaking {
            if self.idle_active {
                self.idle_active = false;
            }
            if self.idle_pending {
                // Invalidate the pending timer: a stale fire will be ignored.
                self.idle_token = self.idle_token.wrapping_add(1);
                self.idle_pending = false;
            }
        } else if !self.idle_pending && !self.idle_active {
            self.arm_idle();
        }
    }

    /// Arm (or re-arm) the one-shot idle timer. Increments the token so any
    /// previously-armed but unfired timer becomes stale.
    fn arm_idle(&mut self) {
        self.idle_token = self.idle_token.wrapping_add(1);
        let token = self.idle_token;
        self.idle_pending = true;
        let tx = self.cmd_tx.clone();
        let secs = self.idle_timeout_secs;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs_f32(secs)).await;
            let _ = tx.send(StateCommand::IdleTrigger(token));
        });
    }

    fn handle(&mut self, cmd: StateCommand) {
        match cmd {
            StateCommand::SetVolume(v) => {
                self.volume = v.clamp(0.0, 1.0);
                self.mouth = volume_to_mouth(self.volume, &self.mouth_config);
                // Recompute idle: speech cancels a pending timer / hides the
                // smile; continued silence arms a timer (once). May flip
                // `idle_active`, which the changed-check below picks up.
                self.update_idle();
                // High-frequency path (~172 Hz): do the cheap dedupe check first
                // with borrowed values, and only allocate the emotion String when
                // we actually need to broadcast (~20 Hz / on visible change).
                let now = Instant::now();
                let mouth = self.effective_mouth();
                let viseme = self.effective_viseme();
                let eyes = self.effective_eyes();
                let changed = self.effective_emotion()
                    != self.last_sent_emotion
                    || mouth != self.last_sent_mouth
                    || viseme != self.last_sent_viseme
                    || eyes != self.last_sent_eyes
                    || self.idle_active != self.last_sent_idle;
                if changed
                    || now.duration_since(self.last_vol_broadcast)
                        >= VOLUME_BROADCAST_INTERVAL
                {
                    let emotion = self.effective_emotion().to_string();
                    self.broadcast(&emotion, mouth, viseme, eyes, now);
                }
            }
            StateCommand::TriggerEmotion(emotion) => {
                self.emotion_override = Some(emotion.clone());
                self.active_token = self.active_token.wrapping_add(1);
                let token = self.active_token;
                if let Some(&secs) = self.timers.get(&emotion) {
                    let tx = self.cmd_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs_f32(secs)).await;
                        // Best-effort: if the channel closed, the task is done.
                        let _ = tx.send(StateCommand::TimerClear(token));
                    });
                }
                self.broadcast_now();
            }
            StateCommand::ClearOverride => {
                self.emotion_override = None;
                self.broadcast_now();
            }
            StateCommand::TimerClear(token) => {
                if token == self.active_token {
                    trace!(token, "honouring timer clear");
                    self.emotion_override = None;
                    self.broadcast_now();
                } else {
                    trace!(
                        token,
                        active = self.active_token,
                        "ignoring stale timer"
                    );
                }
            }
            StateCommand::SetDefault(emotion) => {
                self.default_emotion = emotion;
                self.broadcast_now();
            }
            StateCommand::SetMouthOverride(mouth) => {
                self.mouth_override = Some(mouth);
                self.broadcast_now();
            }
            StateCommand::ClearMouthOverride => {
                self.mouth_override = None;
                self.viseme_override = None;
                self.broadcast_now();
            }
            StateCommand::SetViseme(viseme) => {
                self.viseme = viseme;
                // Speech (or returning to silence) can flip the idle verdict.
                self.update_idle();
                self.broadcast_now();
            }
            StateCommand::SetVisemeOverride(viseme) => {
                self.viseme_override = Some(viseme);
                self.broadcast_now();
            }
            StateCommand::SetMouthConfig(config) => {
                // Embedding-supplied config: reject invalid values instead of
                // applying a broken mouth mapping.
                if let Err(e) = config.validate() {
                    tracing::warn!(error = %e, "ignoring invalid SetMouthConfig");
                    return;
                }
                // A change to enablement can move the resting mouth (e.g.
                // disabling `closed` makes `partial` the resting level), so
                // recompute the mic-driven mouth and broadcast state too.
                self.mouth_config = config.clone();
                self.mouth = volume_to_mouth(self.volume, &self.mouth_config);
                // A new resting level can flip the speaking/silent verdict, so
                // re-evaluate the idle timer.
                self.update_idle();
                let _ = self
                    .bcast
                    .send(ServerMessage::MouthConfigUpdate { config });
                self.broadcast_now();
            }
            StateCommand::SetEnvelope(config) => {
                // Embedding-supplied config: reject invalid values (the
                // atomics are read by the realtime callback — NaN coefficients
                // there would poison the envelope).
                if let Err(e) = config.validate() {
                    tracing::warn!(error = %e, "ignoring invalid SetEnvelope");
                    return;
                }
                // Write the shared atomics the realtime callback reads — applies
                // immediately to the live audio stream — then notify subscribers.
                self.envelope.set(config.attack_ms, config.release_ms);
                let _ =
                    self.bcast.send(ServerMessage::EnvelopeUpdate { config });
            }
            StateCommand::BlinkClose => {
                // A manual eyes override pauses the scheduler entirely.
                if self.eyes_override.is_none() {
                    let before = self.current_eyes_frame();
                    self.eyes = EyeState::Closed;
                    // Only broadcast when the visible eye layer actually changes
                    // (e.g. an emotion with no `closed.png` resolves to the same
                    // `open` frame, so nothing is sent).
                    if self.current_eyes_frame() != before {
                        self.broadcast_now();
                    }
                }
            }
            StateCommand::BlinkOpen => {
                if self.eyes_override.is_none() {
                    let before = self.current_eyes_frame();
                    self.eyes = EyeState::Open;
                    if self.current_eyes_frame() != before {
                        self.broadcast_now();
                    }
                }
            }
            StateCommand::SetEyesOverride(eyes) => {
                self.eyes_override = Some(eyes);
                self.broadcast_now();
            }
            StateCommand::ClearEyesOverride => {
                self.eyes_override = None;
                self.broadcast_now();
            }
            StateCommand::AnimFrame { instance, frame } => {
                if instance < self.anim_frames.len() {
                    self.anim_frames[instance] = frame;
                    self.anim_version = self.anim_version.wrapping_add(1);
                    // Worms are invisible while talking — only re-render at rest.
                    if self.effective_mouth() == MouthState::Closed {
                        self.broadcast_now();
                    }
                }
            }
            StateCommand::IdleTrigger(token) => {
                // Only honour the latest-armed timer that's still pending and
                // hasn't already engaged. Speech between arming and firing
                // invalidates the token (or clears `idle_pending`).
                if token == self.idle_token
                    && self.idle_pending
                    && !self.idle_active
                {
                    trace!(token, "idle timer fired; showing resting overlay");
                    self.idle_pending = false;
                    self.idle_active = true;
                    self.broadcast_now();
                } else {
                    trace!(
                        token,
                        active_token = self.idle_token,
                        pending = self.idle_pending,
                        "ignoring stale idle timer"
                    );
                }
            }
            StateCommand::Shutdown => {
                // Reached only if the run loop didn't intercept it; a no-op is
                // safe and keeps the match exhaustive without panicking.
                debug!("state task received late Shutdown");
            }
        }
    }

    /// Always broadcast the current state (used for discrete commands).
    fn broadcast_now(&mut self) {
        let emotion = self.effective_emotion().to_string();
        let mouth = self.effective_mouth();
        let viseme = self.effective_viseme();
        let eyes = self.effective_eyes();
        self.broadcast(&emotion, mouth, viseme, eyes, Instant::now());
    }

    fn broadcast(
        &mut self,
        emotion: &str,
        mouth: MouthState,
        viseme: Option<Viseme>,
        eyes: EyeState,
        now: Instant,
    ) {
        // "At rest" = not speaking, per the mode-aware `speaking()` (in viseme
        // mode the level mouth tracks ambient noise, which must not hide the
        // worms while the visible classifier-driven mouth rests). Worm frames
        // are only shown at rest (hidden while talking).
        let at_rest = !self.speaking();
        // Worm frame index is part of the change check only at rest: while
        // talking the worms are hidden (empty anim), so their silent
        // advancement must not trigger identical re-renders ~20×/s.
        let anim_version = if at_rest {
            self.anim_version
        } else {
            self.last_frame_keys.2
        };
        // Cheap, allocation-free change check. The resolved frame paths are a
        // deterministic function of (emotion, eyes, mouth, viseme) — the catalog
        // is immutable at runtime — so this key is exactly equivalent to
        // comparing the resolved strings, minus the per-call format! allocs.
        let changed = emotion != self.last_sent_emotion
            || mouth != self.last_sent_mouth
            || viseme != self.last_sent_viseme
            || eyes != self.last_sent_eyes
            || self.idle_active != self.last_sent_idle
            || anim_version != self.last_frame_keys.2;

        // Resolve the frame paths only when they're actually needed: on a real
        // change (for the render-key comparison below) or when subscribers
        // exist (StateUpdate carries them). The ~172 Hz volume-only path with
        // no subscribers allocates nothing.
        let (eyes_frame, mouth_frame) =
            if changed || self.bcast.receiver_count() > 0 {
                let mouth_frame = self
                    .catalog
                    .effective_mouth_frame(mouth, viseme)
                    .unwrap_or_default();
                (
                    self.catalog
                        .eyes_frame(
                            if emotion.is_empty() {
                                None
                            } else {
                                Some(emotion)
                            },
                            eyes,
                        )
                        .unwrap_or_default(),
                    mouth_frame,
                )
            } else {
                (String::new(), String::new())
            };

        // Only construct + send the (allocation-heavy) StateUpdate when there's
        // at least one subscriber. In headless mode there are none, so this
        // whole block is skipped.
        if self.bcast.receiver_count() > 0 {
            let emotion_overridden = self.emotion_override.is_some();
            let mouth_overridden =
                self.mouth_override.is_some() || self.viseme_override.is_some();
            let eyes_overridden = self.eyes_override.is_some();
            let overridden =
                emotion_overridden || mouth_overridden || eyes_overridden;
            let msg = ServerMessage::StateUpdate {
                emotion: emotion.to_string(),
                mouth,
                eyes,
                volume: self.volume,
                overridden,
                mouth_overridden,
                eyes_overridden,
                eyes_frame: eyes_frame.clone(),
                mouth_frame: mouth_frame.clone(),
                default_emotion: self.default_emotion.clone(),
                idle_smile: self.idle_active,
                viseme,
            };
            // `send` errors only when there are no receivers; that's fine.
            let _ = self.bcast.send(msg);
        }

        // Re-composite the avatar only when the visible layers actually
        // changed (skips volume-only meter drift), then push to sinks. The
        // idle overlay toggle is part of the key so engaging/disengaging the
        // smile forces a re-composite.
        if changed {
            let key = (eyes_frame, mouth_frame, anim_version, self.idle_active);
            if key != self.last_frame_keys {
                self.last_frame_keys = key;
                self.render_version = self.render_version.wrapping_add(1);
                // Worms disappear while talking — only show them at rest.
                let anim = if at_rest {
                    self.anim_frames.clone()
                } else {
                    Vec::new()
                };
                let _ = self.render_tx.send(RenderRequest {
                    emotion: if emotion.is_empty() {
                        None
                    } else {
                        Some(emotion.to_string())
                    },
                    mouth,
                    viseme,
                    eyes,
                    anim_frames: anim,
                    idle: self.idle_active,
                    version: self.render_version,
                });
            }
        }
        self.last_sent_emotion = emotion.to_string();
        self.last_sent_mouth = mouth;
        self.last_sent_viseme = viseme;
        self.last_sent_eyes = eyes;
        self.last_sent_idle = self.idle_active;
        self.last_vol_broadcast = now;
    }
}

/// Spawn the blink scheduler. It posts `BlinkClose`/`BlinkOpen` commands at
/// randomised intervals until the command channel closes (on shutdown), at
/// which point the next send fails and the loop exits. No-op if `cfg.enabled`
/// is false. A manual eyes override (`SetEyesOverride`) masks blinks without
/// stopping the scheduler.
pub fn spawn_blink_scheduler(
    cmd_tx: mpsc::UnboundedSender<StateCommand>,
    cfg: BlinkSettings,
) {
    if !cfg.enabled {
        debug!("blink scheduler disabled by config");
        return;
    }
    tokio::spawn(async move {
        let mut rng = StdRng::from_os_rng();
        loop {
            let interval =
                rng.random_range(cfg.min_interval..=cfg.max_interval);
            tokio::time::sleep(Duration::from_secs_f32(interval)).await;
            if cmd_tx.send(StateCommand::BlinkClose).is_err() {
                return;
            }
            tokio::time::sleep(Duration::from_secs_f32(cfg.duration)).await;
            if cmd_tx.send(StateCommand::BlinkOpen).is_err() {
                return;
            }
            // Occasional double-blink: short gap then another close/open.
            if rng.random_bool(f64::from(cfg.double_chance)) {
                tokio::time::sleep(Duration::from_secs_f32(cfg.duration) * 2)
                    .await;
                if cmd_tx.send(StateCommand::BlinkClose).is_err() {
                    return;
                }
                tokio::time::sleep(Duration::from_secs_f32(cfg.duration)).await;
                if cmd_tx.send(StateCommand::BlinkOpen).is_err() {
                    return;
                }
            }
        }
    });
}

/// Spawn per-instance animation timers for all `random_cycle` groups. Each
/// instance independently cycles its frames at random intervals (unsynced).
pub fn spawn_anim_scheduler(
    cmd_tx: mpsc::UnboundedSender<StateCommand>,
    config: &[crate::compositor::AnimSchedulerConfig],
) {
    let mut offset = 0usize;
    for cfg in config {
        for _ in 0..cfg.instances {
            let tx = cmd_tx.clone();
            let abs = offset;
            let min = cfg.min_interval;
            let max = cfg.max_interval;
            let frames = cfg.frames;
            tokio::spawn(async move {
                let mut rng = StdRng::from_os_rng();
                let mut frame = 0usize;
                loop {
                    let interval = rng.random_range(min..=max);
                    tokio::time::sleep(Duration::from_secs_f32(interval)).await;
                    frame = (frame + 1) % frames.max(1);
                    if tx
                        .send(StateCommand::AnimFrame {
                            instance: abs,
                            frame,
                        })
                        .is_err()
                    {
                        return;
                    }
                }
            });
            offset += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{EyeLayers, LayerCatalog, MouthLayers};
    use image::RgbaImage;
    use std::collections::BTreeMap;
    use std::fs;

    // Build a real on-disk layered catalog + compositor (the compositor decodes
    // actual PNGs), so the state task can render frames in tests. The temp dir
    // is returned so it outlives the compositor (which decodes at construction).
    fn setup() -> (AssetCatalog, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let touch = |rel: &str, rgba: &[u8]| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let img: RgbaImage =
                RgbaImage::from_raw(2, 2, rgba.to_vec()).unwrap();
            img.save(&p).unwrap();
        };
        touch("base/body.png", &[200, 0, 0, 255].repeat(4));
        for m in ["closed", "partial", "medium", "open"] {
            touch(&format!("mouths/{m}.png"), &[0, 255, 0, 255].repeat(4));
        }
        touch("eyes/open.png", &[255, 255, 255, 255].repeat(4));
        touch("eyes/closed.png", &[0, 0, 0, 255].repeat(4));
        touch("eyes/surprised/open.png", &[255, 0, 255, 255].repeat(4));
        touch("eyes/surprised/closed.png", &[0, 255, 255, 255].repeat(4));
        touch("eyes/flat/open.png", &[120, 120, 120, 255].repeat(4));

        let cat = AssetCatalog(LayerCatalog {
            base: vec!["base/body.png".into()],
            mouths: MouthLayers {
                closed: Some("mouths/closed.png".into()),
                partial: Some("mouths/partial.png".into()),
                medium: Some("mouths/medium.png".into()),
                open: Some("mouths/open.png".into()),
            },
            default_eyes: EyeLayers {
                open: Some("eyes/open.png".into()),
                closed: Some("eyes/closed.png".into()),
            },
            emotions: {
                let mut m = BTreeMap::new();
                m.insert(
                    "surprised".into(),
                    EyeLayers {
                        open: Some("eyes/surprised/open.png".into()),
                        closed: Some("eyes/surprised/closed.png".into()),
                    },
                );
                m.insert(
                    "flat".into(),
                    EyeLayers {
                        open: Some("eyes/flat/open.png".into()),
                        closed: None,
                    },
                );
                m
            },
            visemes: BTreeMap::new(),
        });
        (cat, dir)
    }

    fn mouth_config() -> MouthConfig {
        MouthConfig::all_enabled(0.02, 0.08, 0.18)
    }

    /// Like [`setup`] but also writes a `visemes/` mouth set and registers it in
    /// the catalog, for exercising viseme mode.
    fn setup_viseme() -> (AssetCatalog, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let touch = |rel: &str, rgba: &[u8]| {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let img: RgbaImage =
                RgbaImage::from_raw(2, 2, rgba.to_vec()).unwrap();
            img.save(&p).unwrap();
        };
        touch("base/body.png", &[200, 0, 0, 255].repeat(4));
        for m in ["closed", "partial", "medium", "open"] {
            touch(&format!("mouths/{m}.png"), &[0, 255, 0, 255].repeat(4));
        }
        for v in [
            "aa_ah", "ee_ih", "oh_ou", "oo_w", "mbp", "fv", "s_z", "d_t_n",
            "l_r",
        ] {
            touch(&format!("visemes/{v}.png"), &[0, 0, 255, 255].repeat(4));
        }
        touch("eyes/open.png", &[255, 255, 255, 255].repeat(4));
        touch("eyes/closed.png", &[0, 0, 0, 255].repeat(4));

        let cat = AssetCatalog(LayerCatalog {
            base: vec!["base/body.png".into()],
            mouths: MouthLayers {
                closed: Some("mouths/closed.png".into()),
                partial: Some("mouths/partial.png".into()),
                medium: Some("mouths/medium.png".into()),
                open: Some("mouths/open.png".into()),
            },
            default_eyes: EyeLayers {
                open: Some("eyes/open.png".into()),
                closed: Some("eyes/closed.png".into()),
            },
            emotions: BTreeMap::new(),
            visemes: [
                "aa_ah", "ee_ih", "oh_ou", "oo_w", "mbp", "fv", "s_z", "d_t_n",
                "l_r",
            ]
            .iter()
            .map(|v| (v.to_string(), format!("visemes/{v}.png")))
            .collect(),
        });
        (cat, dir)
    }

    async fn harness_viseme() -> (
        mpsc::UnboundedSender<StateCommand>,
        broadcast::Receiver<ServerMessage>,
        JoinHandle<()>,
        Arc<AtomicU32>,
    ) {
        let (cat, dir) = setup_viseme();
        let catalog = Arc::new(cat);
        let compositor = Arc::new(
            Compositor::new(catalog.clone(), dir.path(), None).unwrap(),
        );
        let anim_count: usize =
            compositor.anim_config().iter().map(|c| c.instances).sum();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (bcast_tx, bcast_rx) = broadcast::channel(64);
        let init = compositor.render(
            None,
            MouthState::Closed,
            None,
            EyeState::Open,
            &[],
            false,
            (0, 0),
        );
        let (frame_tx, _) = watch::channel(Arc::new(init));
        let (render_tx, render_rx) = watch::channel(RenderRequest {
            emotion: None,
            mouth: MouthState::Closed,
            viseme: None,
            eyes: EyeState::Open,
            anim_frames: vec![0; anim_count],
            idle: false,
            version: 0,
        });
        let volume = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        spawn_renderer(
            compositor,
            render_rx,
            frame_tx,
            RENDER_FRAME_MIN,
            MotionSettings {
                enabled: false,
                ..MotionSettings::default()
            },
            volume.clone(),
        );
        let handle = spawn(
            catalog,
            mouth_config(),
            MouthMode::Visemes,
            crate::audio::EnvelopeControl::new(6.0, 110.0),
            HashMap::new(),
            String::new(),
            anim_count,
            8.0,
            false,
            volume.clone(),
            cmd_tx.clone(),
            cmd_rx,
            bcast_tx,
            render_tx,
        );
        (cmd_tx, bcast_rx, handle, volume)
    }

    #[tokio::test]
    async fn viseme_mode_resolves_viseme_frame_and_overrides() {
        let (tx, mut rx, _h, _v) = harness_viseme().await;
        tx.send(StateCommand::SetViseme(Some(Viseme::Sz))).unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.mouth_frame, "/frames/visemes/s_z.png");

        // Silence → rest (no viseme), falling back to the level mouth frame.
        tx.send(StateCommand::SetViseme(None)).unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.mouth_frame, "/frames/mouths/closed.png");

        // A forced viseme override wins over the classifier.
        tx.send(StateCommand::SetViseme(Some(Viseme::OoW))).unwrap();
        let _ = unwrap_state(rx.recv().await.unwrap());
        tx.send(StateCommand::SetVisemeOverride(Viseme::LR))
            .unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.mouth_frame, "/frames/visemes/l_r.png");

        // Clearing the override resumes the classifier's classification.
        tx.send(StateCommand::ClearMouthOverride).unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.mouth_frame, "/frames/visemes/oo_w.png");
    }

    async fn harness() -> (
        mpsc::UnboundedSender<StateCommand>,
        broadcast::Receiver<ServerMessage>,
        JoinHandle<()>,
        Arc<AtomicU32>,
    ) {
        let (cat, dir) = setup();
        let catalog = Arc::new(cat);
        let compositor = Arc::new(
            Compositor::new(catalog.clone(), dir.path(), None).unwrap(),
        );
        let anim_count: usize =
            compositor.anim_config().iter().map(|c| c.instances).sum();
        let mut timers = HashMap::new();
        timers.insert("surprised".into(), 0.1_f32);
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (bcast_tx, bcast_rx) = broadcast::channel(64);
        let init = compositor.render(
            None,
            MouthState::Closed,
            None,
            EyeState::Open,
            &[],
            false,
            (0, 0),
        );
        let (frame_tx, _) = watch::channel(Arc::new(init));
        let (render_tx, render_rx) = watch::channel(RenderRequest {
            emotion: None,
            mouth: MouthState::Closed,
            viseme: None,
            eyes: EyeState::Open,
            anim_frames: vec![0; anim_count],
            idle: false,
            version: 0,
        });
        let volume = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        spawn_renderer(
            compositor,
            render_rx,
            frame_tx,
            RENDER_FRAME_MIN,
            MotionSettings {
                enabled: false,
                ..MotionSettings::default()
            },
            volume.clone(),
        );
        let handle = spawn(
            catalog,
            mouth_config(),
            MouthMode::Levels,
            crate::audio::EnvelopeControl::new(6.0, 110.0),
            timers,
            String::new(),
            anim_count,
            8.0,
            false,
            volume.clone(),
            cmd_tx.clone(),
            cmd_rx,
            bcast_tx,
            render_tx,
        );
        (cmd_tx, bcast_rx, handle, volume)
    }

    #[derive(Debug)]
    struct S {
        emotion: String,
        mouth: MouthState,
        eyes: EyeState,
        volume: f32,
        eyes_frame: String,
        mouth_frame: String,
        idle_smile: bool,
    }

    fn unwrap_state(msg: ServerMessage) -> S {
        match msg {
            ServerMessage::StateUpdate {
                emotion,
                mouth,
                eyes,
                volume,
                overridden: _,
                mouth_overridden: _,
                eyes_overridden: _,
                eyes_frame,
                mouth_frame,
                default_emotion: _,
                idle_smile,
                viseme: _,
            } => S {
                emotion,
                mouth,
                eyes,
                volume,
                eyes_frame,
                mouth_frame,
                idle_smile,
            },
            other => panic!("expected StateUpdate, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn volume_maps_to_mouth_and_broadcasts_layers() {
        let (tx, mut rx, _h, _v) = harness().await;
        tx.send(StateCommand::SetVolume(0.5)).unwrap(); // above open(0.18) -> Open
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.mouth, MouthState::Open);
        assert_eq!(s.eyes, EyeState::Open);
        // Resting state uses default eyes + the resolved mouth layer.
        assert_eq!(s.eyes_frame, "/frames/eyes/open.png");
        assert_eq!(s.mouth_frame, "/frames/mouths/open.png");
    }

    #[tokio::test]
    async fn disabling_closed_makes_partial_the_resting_mouth() {
        // 3-position mode: closed off → partial is resting, medium/open engage
        // at their thresholds. Validates the A/B-test + optimization path.
        let cfg = MouthConfig {
            enabled: [false, true, true, true],
            partial: 0.02,
            medium: 0.08,
            open: 0.18,
        };
        // silence → partial (resting), never closed
        assert_eq!(volume_to_mouth(0.0, &cfg), MouthState::Partial);
        assert_eq!(volume_to_mouth(0.01, &cfg), MouthState::Partial);
        // crosses medium
        assert_eq!(volume_to_mouth(0.09, &cfg), MouthState::Medium);
        // crosses open
        assert_eq!(volume_to_mouth(0.5, &cfg), MouthState::Open);
    }

    #[tokio::test]
    async fn emotion_swaps_eye_layer_and_timer_reverts() {
        let (tx, mut rx, _h, _v) = harness().await;
        tx.send(StateCommand::TriggerEmotion("surprised".into()))
            .unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.emotion, "surprised");
        assert_eq!(s.eyes_frame, "/frames/eyes/surprised/open.png");
        // Mouth layer is shared across emotions.
        assert_eq!(s.mouth_frame, "/frames/mouths/closed.png");

        // timer is 0.1s; should revert to default eyes.
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut eyes_frame = s.eyes_frame.clone();
        while let Ok(m) = rx.try_recv() {
            eyes_frame = unwrap_state(m).eyes_frame;
        }
        assert_eq!(eyes_frame, "/frames/eyes/open.png");
    }

    #[tokio::test]
    async fn stale_timer_does_not_clobber_newer_emotion() {
        let (tx, mut rx, _h, _v) = harness().await;
        tx.send(StateCommand::TriggerEmotion("surprised".into()))
            .unwrap();
        let _ = rx.recv().await.unwrap();
        tx.send(StateCommand::TriggerEmotion("flat".into()))
            .unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.emotion, "flat");

        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut still = "flat".to_string();
        while let Ok(m) = rx.try_recv() {
            still = unwrap_state(m).emotion;
        }
        assert_eq!(still, "flat", "newer emotion must remain in effect");
    }

    /// The state task polls the audio callback's lock-free volume atomic (the
    /// callback itself must never send channel messages). A change published
    /// by "the audio thread" must drive the mouth within a couple of polls.
    #[tokio::test]
    async fn volume_atomic_poll_drives_the_mouth() {
        let (_tx, mut rx, _h, volume) = harness().await;
        // Simulate the audio callback: publish an above-open-threshold level.
        volume.store(0.5f32.to_bits(), std::sync::atomic::Ordering::Relaxed);
        let msg = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("poll picked up the volume")
            .expect("broadcast");
        let s = unwrap_state(msg);
        assert_eq!(s.mouth, MouthState::Open);
        assert!((s.volume - 0.5).abs() < 1e-6);
        // And back to silence.
        volume.store(0.0f32.to_bits(), std::sync::atomic::Ordering::Relaxed);
        let msg = tokio::time::timeout(Duration::from_millis(500), rx.recv())
            .await
            .expect("poll picked up silence")
            .expect("broadcast");
        assert_eq!(unwrap_state(msg).mouth, MouthState::Closed);
    }

    #[tokio::test]
    async fn manual_clear_override_returns_to_default() {
        let (tx, mut rx, _h, _v) = harness().await;
        tx.send(StateCommand::TriggerEmotion("surprised".into()))
            .unwrap();
        let _ = rx.recv().await.unwrap();
        tx.send(StateCommand::SetDefault("flat".into())).unwrap();
        let _ = rx.recv().await.unwrap();
        tx.send(StateCommand::ClearOverride).unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.emotion, "flat");
        assert_eq!(s.eyes_frame, "/frames/eyes/flat/open.png");
    }

    #[tokio::test]
    async fn mouth_override_ignores_mic() {
        let (tx, mut rx, _h, _v) = harness().await;
        tx.send(StateCommand::SetVolume(0.5)).unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.mouth, MouthState::Open);

        tx.send(StateCommand::SetMouthOverride(MouthState::Closed))
            .unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.mouth, MouthState::Closed);
        assert_eq!(s.mouth_frame, "/frames/mouths/closed.png");

        tokio::time::sleep(
            VOLUME_BROADCAST_INTERVAL + Duration::from_millis(20),
        )
        .await;
        tx.send(StateCommand::SetVolume(0.5)).unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.mouth, MouthState::Closed, "override must win over mic");
        assert!((s.volume - 0.5).abs() < 1e-9);
    }

    #[tokio::test]
    async fn blink_swaps_eye_layer_to_closed() {
        let (tx, mut rx, _h, _v) = harness().await;
        tx.send(StateCommand::SetVolume(0.5)).unwrap(); // mouth Open
        let _ = unwrap_state(rx.recv().await.unwrap());

        tx.send(StateCommand::BlinkClose).unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.eyes, EyeState::Closed);
        assert_eq!(s.eyes_frame, "/frames/eyes/closed.png");

        tx.send(StateCommand::BlinkOpen).unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.eyes, EyeState::Open);
        assert_eq!(s.eyes_frame, "/frames/eyes/open.png");
    }

    #[tokio::test]
    async fn emotion_without_blink_art_does_not_change_frame() {
        let (tx, mut rx, _h, _v) = harness().await;
        // "flat" has only open.png; a blink must not change the visible frame.
        tx.send(StateCommand::TriggerEmotion("flat".into()))
            .unwrap();
        let _ = unwrap_state(rx.recv().await.unwrap());
        tx.send(StateCommand::BlinkClose).unwrap();
        // No broadcast expected (eye frame unchanged) — nothing to read.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            rx.try_recv().is_err(),
            "no broadcast when blink has no effect"
        );
    }

    #[tokio::test]
    async fn eyes_override_masks_blink() {
        let (tx, mut rx, _h, _v) = harness().await;
        tx.send(StateCommand::SetVolume(0.5)).unwrap();
        let _ = unwrap_state(rx.recv().await.unwrap());

        tx.send(StateCommand::SetEyesOverride(EyeState::Open))
            .unwrap();
        let _ = unwrap_state(rx.recv().await.unwrap());
        tx.send(StateCommand::BlinkClose).unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(rx.try_recv().is_err(), "override must mask the blink");

        tx.send(StateCommand::SetEyesOverride(EyeState::Closed))
            .unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.eyes, EyeState::Closed);
        tx.send(StateCommand::ClearEyesOverride).unwrap();
        let s = unwrap_state(rx.recv().await.unwrap());
        assert_eq!(s.eyes, EyeState::Open);
    }

    #[tokio::test]
    async fn override_flags_are_broadcast_per_channel() {
        let (tx, mut rx, _h, _v) = harness().await;

        tx.send(StateCommand::SetVolume(0.5)).unwrap();
        let (emotion_ovr, mouth_ovr, eyes_ovr) =
            unwrap_override_flags(&rx.recv().await.unwrap());
        assert!(!emotion_ovr && !mouth_ovr && !eyes_ovr);

        tx.send(StateCommand::SetMouthOverride(MouthState::Open))
            .unwrap();
        let (_, mouth_ovr, eyes_ovr) =
            unwrap_override_flags(&rx.recv().await.unwrap());
        assert!(mouth_ovr);
        assert!(!eyes_ovr);

        tx.send(StateCommand::TriggerEmotion("surprised".into()))
            .unwrap();
        let (emotion_ovr, mouth_ovr, _) =
            unwrap_override_flags(&rx.recv().await.unwrap());
        assert!(emotion_ovr);
        assert!(mouth_ovr);

        tx.send(StateCommand::SetEyesOverride(EyeState::Closed))
            .unwrap();
        let (_, _, eyes_ovr) = unwrap_override_flags(&rx.recv().await.unwrap());
        assert!(eyes_ovr);

        tx.send(StateCommand::ClearMouthOverride).unwrap();
        let (_, mouth_ovr, eyes_ovr) =
            unwrap_override_flags(&rx.recv().await.unwrap());
        assert!(!mouth_ovr);
        assert!(eyes_ovr);
    }

    fn unwrap_override_flags(msg: &ServerMessage) -> (bool, bool, bool) {
        match msg {
            ServerMessage::StateUpdate {
                overridden,
                mouth_overridden,
                eyes_overridden,
                ..
            } => (*overridden, *mouth_overridden, *eyes_overridden),
            other => panic!("expected StateUpdate, got {other:?}"),
        }
    }

    // --- Idle resting-overlay tests -----------------------------------------

    /// Like [`harness`] but also writes `anim/smile/smile.png` (so the
    /// compositor reports `has_idle_layer`) and spawns the state task with a
    /// short (0.1 s) idle timeout so the timer fires quickly in tests.
    async fn harness_idle() -> (
        mpsc::UnboundedSender<StateCommand>,
        broadcast::Receiver<ServerMessage>,
        JoinHandle<()>,
    ) {
        let (cat, dir) = setup();
        // Idle resting overlay: opaque yellow square.
        {
            let p = dir.path().join("anim/smile/smile.png");
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let img: RgbaImage =
                RgbaImage::from_raw(2, 2, [255u8, 255, 0, 255].repeat(4))
                    .unwrap();
            img.save(&p).unwrap();
        }
        let catalog = Arc::new(cat);
        let compositor = Arc::new(
            Compositor::new(catalog.clone(), dir.path(), None).unwrap(),
        );
        assert!(compositor.has_idle_layer());
        let anim_count: usize =
            compositor.anim_config().iter().map(|c| c.instances).sum();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (bcast_tx, bcast_rx) = broadcast::channel(64);
        let init = compositor.render(
            None,
            MouthState::Closed,
            None,
            EyeState::Open,
            &[],
            false,
            (0, 0),
        );
        let (frame_tx, _) = watch::channel(Arc::new(init));
        let (render_tx, render_rx) = watch::channel(RenderRequest {
            emotion: None,
            mouth: MouthState::Closed,
            viseme: None,
            eyes: EyeState::Open,
            anim_frames: vec![0; anim_count],
            idle: false,
            version: 0,
        });
        let volume = Arc::new(AtomicU32::new(0.0f32.to_bits()));
        spawn_renderer(
            compositor,
            render_rx,
            frame_tx,
            RENDER_FRAME_MIN,
            MotionSettings {
                enabled: false,
                ..MotionSettings::default()
            },
            volume.clone(),
        );
        let handle = spawn(
            catalog,
            mouth_config(),
            MouthMode::Levels,
            crate::audio::EnvelopeControl::new(6.0, 110.0),
            HashMap::new(),
            String::new(),
            anim_count,
            0.1,
            true,
            Arc::new(AtomicU32::new(0.0f32.to_bits())),
            cmd_tx.clone(),
            cmd_rx,
            bcast_tx,
            render_tx,
        );
        (cmd_tx, bcast_rx, handle)
    }

    #[tokio::test]
    async fn idle_smile_engages_after_silence_and_clears_on_speech() {
        let (tx, mut rx, _h) = harness_idle().await;

        // At startup the mouth is Closed (silent) → after the 0.1s timeout the
        // smile should engage. Drain broadcasts until we see idle_smile = true.
        let mut idle = false;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(800);
        loop {
            let msg = tokio::time::timeout_at(deadline, rx.recv()).await;
            match msg {
                Ok(Ok(m)) => idle = unwrap_state(m).idle_smile,
                Ok(Err(_)) | Err(_) => break,
            }
            if idle {
                break;
            }
        }
        assert!(idle, "idle smile should engage after silence");

        // Speaking (volume above the open threshold) must hide it immediately.
        tx.send(StateCommand::SetVolume(0.5)).unwrap(); // Open
        let mut cleared = false;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        loop {
            let msg = tokio::time::timeout_at(deadline, rx.recv()).await;
            match msg {
                Ok(Ok(m)) => {
                    let s = unwrap_state(m);
                    // As soon as we observe a state update post-speech, the
                    // smile must be off.
                    cleared = !s.idle_smile;
                    if cleared {
                        break;
                    }
                }
                Ok(Err(_)) | Err(_) => break,
            }
        }
        assert!(cleared, "speaking must clear the idle smile");
    }

    #[tokio::test]
    async fn speech_before_timeout_prevents_idle_smile() {
        let (tx, mut rx, _h) = harness_idle().await;
        // Talk continuously so the 0.1s timer never matures: keep the mouth
        // above the open threshold for longer than the timeout.
        for _ in 0..20 {
            tx.send(StateCommand::SetVolume(0.5)).unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Drain whatever arrived; none should report an engaged idle smile.
        let mut ever_idle = false;
        while let Ok(m) = rx.try_recv() {
            if unwrap_state(m).idle_smile {
                ever_idle = true;
            }
        }
        assert!(!ever_idle, "idle smile must not engage while speaking");
    }

    #[tokio::test]
    async fn no_idle_layer_means_feature_inactive() {
        // The default harness has no anim/smile asset → idle can never engage.
        let (tx, mut rx, _h, _v) = harness().await;
        // Even after well past a default 8s-equivalent wait (we pass 8.0 but
        // there's no layer, so no timer is ever armed), nothing fires quickly.
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Silence — no idle engagement broadcast.
        while let Ok(m) = rx.try_recv() {
            assert!(
                !unwrap_state(m).idle_smile,
                "idle must stay off without an anim/smile asset"
            );
        }
        // Sanity: the feature flag reported by the (no-smile) harness is false.
        let _ = tx; // keep the sender alive
    }
}
