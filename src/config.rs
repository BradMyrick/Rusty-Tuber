//! Strongly-typed configuration loaded from `config.toml`.
//!
//! The raw structs mirror the TOML schema; [`AppConfig::validate`] enforces
//! invariants (threshold ordering, non-empty default emotion, sensible bounds).

use crate::protocol::{MouthConfig, MouthMode, MouthState};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::PathBuf;

/// Top-level application configuration.
#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub audio: AudioSettings,
    pub thresholds: ThresholdSettings,
    pub engine: EngineSettings,
    /// Mouth driver selection: RMS→levels or sound-recognition→visemes.
    #[serde(default)]
    pub mouth: MouthSettings,
    /// Sound-recognition (viseme) classifier tuning. Only used when
    /// `[mouth].mode = "visemes"`.
    #[serde(default)]
    pub viseme: VisemeSettings,
    /// HTTP control server + hot-reload tuning (see [`ControlSettings`]).
    #[serde(default)]
    pub control: ControlSettings,
    /// Emotion name -> auto-revert duration (seconds). Emotions absent from
    /// this map stick until manually cleared.
    #[serde(default)]
    pub timers: HashMap<String, f32>,
    /// Eye-blink scheduler tuning.
    #[serde(default)]
    pub blink: BlinkSettings,
    /// Idle resting overlay (the "smile after silence" feature).
    #[serde(default)]
    pub idle: IdleSettings,
    /// Virtual webcam output (Linux v4l2loopback). Ignored on non-Linux.
    #[serde(default)]
    pub webcam: WebcamSettings,
    /// OSC control surface (UDP). Inbound commands drive the avatar; an
    /// optional outbound stream mirrors avatar state to a dashboard.
    #[serde(default)]
    pub osc: OscSettings,
    /// Head motion (talk-driven bob + idle sway). Each component can be
    /// disabled/tuned independently; sway is off by default.
    #[serde(default)]
    pub motion: MotionSettings,
}

#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AudioMode {
    /// Capture from a microphone / input device.
    #[default]
    Input,
    /// Capture from a system-output monitor (loopback) device.
    Loopback,
}

/// Virtual-camera pixel format written to the v4l2loopback device.
///
/// - `Yuyv` (default): the universally-accepted webcam format — every browser,
///   Cheese, Zoom, Meet, OBS, and Discord see it. Half the bandwidth of BGR4.
///   Requires an even output width.
/// - `Bgr4`: v4l2loopback's native 32-bit BGRX. Cheapest to produce from RGBA
///   but rejected by some capture stacks (notably Chrome/Firefox), so it is an
///   opt-in for setups that need it.
#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum WebcamFormat {
    #[default]
    Yuyv,
    Bgr4,
}

impl WebcamFormat {
    /// Inverse of the V4L2 fourcc mapping (for logging negotiated formats).
    #[cfg(target_os = "linux")]
    pub fn from_u32(fourcc: u32) -> Option<Self> {
        match fourcc {
            x if x == u32::from_le_bytes(*b"YUYV") => Some(WebcamFormat::Yuyv),
            x if x == u32::from_le_bytes(*b"BGR4") => Some(WebcamFormat::Bgr4),
            _ => None,
        }
    }
}

/// Audio capture latency preset. `low` uses small buffers (~256 frames, ~6 ms
/// at 44.1 kHz) for snappy mouth response; `stable` uses larger buffers
/// (~1024, ~23 ms) for setups that glitch at small buffer sizes.
#[derive(Debug, Clone, Copy, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum LatencyMode {
    #[default]
    Low,
    Stable,
}

impl LatencyMode {
    /// Preferred frame count per buffer for this preset.
    pub fn buffer_size(self) -> u32 {
        match self {
            LatencyMode::Low => 256,
            LatencyMode::Stable => 1024,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AudioSettings {
    pub sample_rate: u32,
    /// Optional explicit buffer size; if omitted, the `latency` preset decides.
    #[serde(default)]
    pub buffer_size: Option<u32>,
    #[serde(default)]
    pub latency: LatencyMode,
    /// Envelope attack time constant (ms) — how fast the mouth opens when you
    /// start talking. Smaller = snappier.
    #[serde(default = "default_attack_ms")]
    pub attack_ms: f32,
    /// Envelope release time constant (ms) — how gently the mouth closes when
    /// you stop. Larger = smoother, less flutter on quiet syllables.
    #[serde(default = "default_release_ms")]
    pub release_ms: f32,
    #[serde(default)]
    pub mode: AudioMode,
    /// Empty string selects the system default device.
    #[serde(default)]
    pub device: String,
}

impl AudioSettings {
    /// The buffer size actually requested: an explicit override if given,
    /// otherwise the latency preset's default.
    pub fn effective_buffer_size(&self) -> u32 {
        self.buffer_size
            .unwrap_or_else(|| self.latency.buffer_size())
    }
}

fn default_attack_ms() -> f32 {
    6.0
}
fn default_release_ms() -> f32 {
    110.0
}

#[derive(Debug, Clone, Deserialize)]
pub struct ThresholdSettings {
    pub partial: f32,
    pub medium: f32,
    pub open: f32,
    /// Optional: which mouth levels are active, by name. Defaults to all four
    /// (`["closed", "partial", "medium", "open"]`). Disable a level (e.g.
    /// `["partial", "medium", "open"]` to drop `closed`) to make the next-lowest
    /// the resting mouth — handy for A/B-testing 3 vs 4 mouth positions.
    #[serde(default)]
    pub enabled: Vec<String>,
}

impl ThresholdSettings {
    /// Build the runtime [`MouthConfig`], validating enablement + ordering.
    pub fn to_mouth_config(&self) -> Result<MouthConfig> {
        let mut enabled = [true; 4];
        if !self.enabled.is_empty() {
            enabled = [false; 4];
            for name in &self.enabled {
                let lvl = MouthState::from_str_ci(name).ok_or_else(|| {
                    anyhow::anyhow!(
                        "unknown mouth level in [thresholds].enabled: {name:?} \
                         (expected closed|partial|medium|open)"
                    )
                })?;
                enabled[lvl.level() as usize] = true;
            }
        }
        let cfg = MouthConfig {
            enabled,
            partial: self.partial,
            medium: self.medium,
            open: self.open,
        };
        cfg.validate()
            .map_err(|e| anyhow::anyhow!("[thresholds] {e}"))?;
        Ok(cfg)
    }
}

/// Mouth driver selection. `Levels` (default) is the original behaviour — the
/// smoothed RMS volume maps onto the four mouth aperture levels. `Visemes` runs
/// the sound-recognition classifier (`[viseme]`) and picks one of the seven
/// viseme mouth shapes from `visemes/*.png` instead.
#[derive(Debug, Clone, Deserialize)]
pub struct MouthSettings {
    #[serde(default)]
    pub mode: MouthMode,
}

impl Default for MouthSettings {
    fn default() -> Self {
        Self {
            mode: MouthMode::Levels,
        }
    }
}

/// HTTP control plane + hot reload. The tiny HTTP server exposes avatar state
/// and trigger endpoints for companion tools (e.g. a stream-deck page), and a
/// `/reload` action that re-reads `config.toml` and rebuilds the whole
/// pipeline (character, model, settings) without restarting the process.
/// `watch_config` additionally reloads automatically whenever `config.toml`
/// changes on disk.
#[derive(Debug, Clone, Deserialize)]
pub struct ControlSettings {
    /// Enable the HTTP control server.
    #[serde(default = "default_control_enabled")]
    pub enabled: bool,
    /// `host:port` to bind the HTTP control server on.
    #[serde(default = "default_control_http_addr")]
    pub http_addr: String,
    /// Hot-reload `config.toml` when its mtime changes.
    #[serde(default = "default_true")]
    pub watch_config: bool,
}

fn default_control_enabled() -> bool {
    true
}
fn default_control_http_addr() -> String {
    // Loopback by default (same posture as OSC): the control plane carries no
    // authentication, so it must not be reachable from the LAN unless the
    // operator explicitly opts in with "0.0.0.0:9090" — and understands that
    // anything on the LAN (including websites via no-cors POSTs) can then
    // drive the avatar, rewrite config.toml, and shut the process down.
    "127.0.0.1:9090".into()
}

impl Default for ControlSettings {
    fn default() -> Self {
        Self {
            enabled: default_control_enabled(),
            http_addr: default_control_http_addr(),
            watch_config: true,
        }
    }
}

impl ControlSettings {
    pub fn validate(&self) -> Result<(), String> {
        if self.enabled
            && self.http_addr.parse::<std::net::SocketAddr>().is_err()
        {
            return Err(format!(
                "[control].http_addr must be host:port (got {})",
                self.http_addr
            ));
        }
        Ok(())
    }
}

/// Sound-recognition (viseme) classifier tuning. Only used when
/// `[mouth].mode = "visemes"`. `model` names an ONNX classifier; when empty or
/// unreadable the energy fallback (amplitude → shape heuristic) is used so the
/// avatar still reacts without a trained network.
#[derive(Debug, Clone, Deserialize)]
pub struct VisemeSettings {
    /// Path to the ONNX viseme classifier. Empty disables NN inference and
    /// falls back to the energy heuristic.
    #[serde(default)]
    pub model: String,
    /// Number of mel filterbank bins per frame.
    #[serde(default = "default_n_mels")]
    pub n_mels: usize,
    /// Analysis window length (ms).
    #[serde(default = "default_window_ms")]
    pub window_ms: f32,
    /// Hop between successive frames (ms); also the classifier's cadence.
    #[serde(default = "default_hop_ms")]
    pub hop_ms: f32,
    /// Mel frames fed to the model per inference (context window).
    #[serde(default = "default_context_frames")]
    pub context_frames: usize,
    /// Output classes: 9 visemes, or 10 if the model also emits a rest class.
    #[serde(default = "default_classes")]
    pub classes: usize,
    /// Classifier confidence below which the result is treated as rest.
    #[serde(default = "default_min_confidence")]
    pub min_confidence: f32,
    /// Hysteresis: keep a classification at least this long before switching.
    #[serde(default = "default_hold_ms")]
    pub hold_ms: f32,
    /// Short-time energy below which the mouth rests (silence gate).
    #[serde(default = "default_silence_threshold")]
    pub silence_threshold: f32,
}

fn default_n_mels() -> usize {
    40
}
fn default_window_ms() -> f32 {
    25.0
}
fn default_hop_ms() -> f32 {
    10.0
}
fn default_context_frames() -> usize {
    16
}
fn default_classes() -> usize {
    10
}
fn default_min_confidence() -> f32 {
    0.2
}
fn default_hold_ms() -> f32 {
    60.0
}
fn default_silence_threshold() -> f32 {
    0.005
}

impl Default for VisemeSettings {
    fn default() -> Self {
        Self {
            model: String::new(),
            n_mels: default_n_mels(),
            window_ms: default_window_ms(),
            hop_ms: default_hop_ms(),
            context_frames: default_context_frames(),
            classes: default_classes(),
            min_confidence: default_min_confidence(),
            hold_ms: default_hold_ms(),
            silence_threshold: default_silence_threshold(),
        }
    }
}

impl VisemeSettings {
    pub fn validate(&self) -> Result<(), String> {
        if !(9..=10).contains(&self.classes) {
            return Err(format!(
                "classes must be 9 or 10 (got {})",
                self.classes
            ));
        }
        if self.n_mels == 0 {
            return Err("n_mels must be >= 1".into());
        }
        if !self.window_ms.is_finite() || self.window_ms <= 0.0 {
            return Err("window_ms must be positive and finite".into());
        }
        if !self.hop_ms.is_finite()
            || self.hop_ms <= 0.0
            || self.hop_ms > self.window_ms
        {
            return Err(
                "hop_ms must be positive, finite, and <= window_ms".into()
            );
        }
        if self.context_frames == 0 {
            return Err("context_frames must be >= 1".into());
        }
        if !self.min_confidence.is_finite()
            || !(0.0..=1.0).contains(&self.min_confidence)
        {
            return Err("min_confidence must be in [0.0, 1.0]".into());
        }
        if !self.hold_ms.is_finite() || self.hold_ms < 0.0 {
            return Err("hold_ms must be non-negative and finite".into());
        }
        if !self.silence_threshold.is_finite()
            || !(0.0..=1.0).contains(&self.silence_threshold)
        {
            return Err("silence_threshold must be in [0.0, 1.0]".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct EngineSettings {
    /// Resting emotion (eye-expression set). Empty = base/default eyes. If it
    /// names an emotion not present in the catalog, the loader falls back to the
    /// default eyes and logs a warning.
    #[serde(default)]
    pub default_emotion: String,
    pub asset_root: PathBuf,
}

fn default_true() -> bool {
    true
}
fn default_blink_min() -> f32 {
    2.5
}
fn default_blink_max() -> f32 {
    6.0
}
fn default_blink_duration() -> f32 {
    0.12
}
fn default_double_chance() -> f32 {
    0.15
}

/// Eye-blink scheduler settings. The interval is randomised per cycle between
/// `min_interval` and `max_interval` so blinks feel natural rather than
/// metronomic. All fields have defaults, so a `[blink]` section (or individual
/// keys) may be omitted.
#[derive(Debug, Clone, Deserialize)]
pub struct BlinkSettings {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_blink_min")]
    pub min_interval: f32,
    #[serde(default = "default_blink_max")]
    pub max_interval: f32,
    #[serde(default = "default_blink_duration")]
    pub duration: f32,
    #[serde(default = "default_double_chance")]
    pub double_chance: f32,
}

impl Default for BlinkSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            min_interval: 2.5,
            max_interval: 6.0,
            duration: 0.12,
            double_chance: 0.15,
        }
    }
}

fn default_idle_timeout() -> f32 {
    8.0
}

/// Idle resting-overlay settings. After `[idle].timeout_secs` of mic silence,
/// the `anim/smile/` overlay (the character's "resting face", e.g. a smile) is
/// composited on top of the avatar. It disappears as soon as speech resumes.
///
/// The overlay is only active when an `anim/smile/*.png` asset exists; with no
/// such asset the feature is a silent no-op regardless of the timeout. Set
/// `timeout_secs = 0.0` to disable it.
#[derive(Debug, Clone, Deserialize)]
pub struct IdleSettings {
    /// Seconds of mic silence before the idle resting overlay is shown.
    #[serde(default = "default_idle_timeout")]
    pub timeout_secs: f32,
}

impl Default for IdleSettings {
    fn default() -> Self {
        Self { timeout_secs: 8.0 }
    }
}

/// Virtual webcam output (Linux v4l2loopback). The avatar is composited over an
/// opaque `background` colour (webcams carry no alpha) and written in `format`
/// (default YUYV). Use a chroma colour (default green) so consumers can key it
/// out for transparency. The device advertises `fps` via `VIDIOC_S_PARM` so
/// readers (OBS / ffplay / browsers) can lock pacing, and the compositor
/// coalesces renders to the same rate, so the producer and advertised device
/// rate stay in lockstep.
#[derive(Debug, Clone, Deserialize)]
pub struct WebcamSettings {
    #[serde(default)]
    pub enabled: bool,
    /// `/dev/videoN` path; empty = auto-detect the first v4l2loopback device.
    #[serde(default)]
    pub device: String,
    /// Edge length (px) of a **square** output frame — a shorthand for setting
    /// both `output_width` and `output_height`. Layers are scaled at load and
    /// the whole pipeline (composite, alpha-over blend, device write) runs at
    /// this size, so cost scales with pixels — 512² is ~16× cheaper than the
    /// typical 2048² art and is plenty for a webcam source that OBS scales
    /// anyway. Ignored when `output_width`/`output_height` are set.
    #[serde(default = "default_output_size")]
    pub output_size: u32,
    /// Output frame width in px. `0` = derive from `output_size`. Setting
    /// `output_width`/`output_height` lets you emit a non-square (e.g. 16:9)
    /// device frame; the avatar is scaled to *fit* inside it (letterboxed with
    /// transparency) rather than distorted. Must be even when `format = "yuyv"`.
    #[serde(default)]
    pub output_width: u32,
    /// Output frame height in px. `0` = derive from `output_size`.
    #[serde(default)]
    pub output_height: u32,
    /// Hex colour (e.g. `#00ff00`) used to fill transparent areas. Default green
    /// for chroma keying.
    #[serde(default = "default_background")]
    pub background: String,
    /// Pixel format: `yuyv` (default, max compatibility) or `bgr4` (opt-in).
    #[serde(default)]
    pub format: WebcamFormat,
    /// Advertised device frame rate (fps). Set via `VIDIOC_S_PARM`; also caps
    /// the compositor's render rate so the two stay in lockstep. 30 is the safe
    /// default that OBS, browsers, and conferencing apps all handle.
    #[serde(default = "default_fps")]
    pub fps: u32,
    /// Optional background image composited behind the avatar (overrides the
    /// flat `background` colour). A path relative to the working dir, e.g.
    /// `"backgrounds/studio.png"`. Use this for apps that don't support chroma
    /// keying (Google Meet, Discord background blur uses segmentation, not a
    /// colour key, so a flat green shows through as green). Empty = use the
    /// solid `background` colour (the chroma-key workflow for OBS).
    #[serde(default)]
    pub background_image: String,
    /// Emit a constant frame stream at `fps` even when the avatar is idle
    /// (default on). This makes the device behave like a real camera and is
    /// **required for OBS**: OBS paces its V4L2 source by frame timestamps, so
    /// an event-driven writer that parks during silence makes OBS stall, then
    /// backlog up to ~1 s when speech resumes. Cost at 512² is ~1–2 % CPU.
    /// Disable (`false`) to restore event-driven, zero-idle-CPU behaviour.
    #[serde(default = "default_steady")]
    pub steady: bool,
}

fn default_background() -> String {
    "#00ff00".into()
}
fn default_output_size() -> u32 {
    512
}
fn default_fps() -> u32 {
    30
}
fn default_steady() -> bool {
    true
}

impl Default for WebcamSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            device: String::new(),
            output_size: 512,
            output_width: 0,
            output_height: 0,
            background: "#00ff00".into(),
            format: WebcamFormat::Yuyv,
            fps: 30,
            background_image: String::new(),
            steady: true,
        }
    }
}

/// OSC control surface (UDP). An inbound OSC server maps messages onto the
/// avatar's command channel (the same surface the stdin reader drives); an
/// optional outbound stream mirrors avatar state to a remote `host:port`
/// (a Stream Deck display / dashboard).
///
/// Defaults to **disabled** and loopback-bound so enabling it never opens a
/// LAN-facing UDP port by accident (control messages carry no authentication).
#[derive(Debug, Clone, Deserialize)]
pub struct OscSettings {
    #[serde(default)]
    pub enabled: bool,
    /// UDP `host:port` to bind for inbound control messages.
    #[serde(default = "default_osc_listen")]
    pub listen_addr: String,
    /// Optional remote `host:port` to mirror avatar state to. Empty disables
    /// the outbound stream.
    #[serde(default)]
    pub send_addr: String,
}

fn default_osc_listen() -> String {
    "127.0.0.1:9000".into()
}

impl Default for OscSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            listen_addr: default_osc_listen(),
            send_addr: String::new(),
        }
    }
}

fn default_bob_amplitude() -> f32 {
    4.0
}
fn default_sway_amplitude() -> f32 {
    3.0
}
fn default_sway_period() -> f32 {
    6.0
}

/// Head motion: a talk-driven vertical **bob** (tracks the smoothed volume) and
/// an idle **sway** (a slow sinusoidal drift while the mouth is at rest). Both
/// translate the whole avatar; there is no rotation. Each component is
/// independently disable-able/tunable, and the master `enabled` switch turns
/// everything off.
///
/// Bob defaults on (it's what most PNGTubers want for "alive" movement); sway
/// defaults **off** — many models read better standing still, so opt in.
#[derive(Debug, Clone, Deserialize)]
pub struct MotionSettings {
    /// Master switch for all head motion.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Talk-driven vertical bounce.
    #[serde(default = "default_true")]
    pub bob_enabled: bool,
    /// Peak vertical offset in px at full volume (the avatar rises).
    #[serde(default = "default_bob_amplitude")]
    pub bob_amplitude: f32,
    /// Idle drift (off by default).
    #[serde(default)]
    pub sway_enabled: bool,
    /// Peak horizontal drift in px while idle.
    #[serde(default = "default_sway_amplitude")]
    pub sway_amplitude: f32,
    /// Seconds per full sway cycle.
    #[serde(default = "default_sway_period")]
    pub sway_period: f32,
}

impl Default for MotionSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            bob_enabled: true,
            bob_amplitude: default_bob_amplitude(),
            sway_enabled: false,
            sway_amplitude: default_sway_amplitude(),
            sway_period: default_sway_period(),
        }
    }
}

impl MotionSettings {
    /// True when any motion component is live (drives continuous re-rendering).
    pub fn active(&self) -> bool {
        self.enabled && (self.bob_enabled || self.sway_enabled)
    }

    /// Compute the avatar offset `(dx, dy)` in px for the current volume and
    /// mouth, given the time since the render loop started.
    ///
    /// - **bob**: `dy = -(volume * amplitude)` — the smoothed envelope already
    ///   carries the attack/release, so the bob inherits it for free.
    /// - **sway**: a Lissajous-style drift while the mouth is at rest.
    pub fn offset(
        &self,
        volume: f32,
        mouth: MouthState,
        t: std::time::Duration,
    ) -> (i32, i32) {
        if !self.enabled {
            return (0, 0);
        }
        let mut dx = 0.0f32;
        let mut dy = 0.0f32;
        if self.bob_enabled {
            dy -= volume.clamp(0.0, 1.0) * self.bob_amplitude;
        }
        if self.sway_enabled && mouth == MouthState::Closed {
            let phase =
                t.as_secs_f32() / self.sway_period * std::f32::consts::TAU;
            dx = phase.sin() * self.sway_amplitude;
            dy += (phase * 1.5).cos() * self.sway_amplitude * 0.5;
        }
        (dx.round() as i32, dy.round() as i32)
    }
}

impl WebcamSettings {
    /// The effective output frame dimensions: `output_width`/`output_height`
    /// when set (non-zero), otherwise the square `output_size` for both.
    pub fn output_dims(&self) -> (u32, u32) {
        let w = if self.output_width > 0 {
            self.output_width
        } else {
            self.output_size
        };
        let h = if self.output_height > 0 {
            self.output_height
        } else {
            self.output_size
        };
        (w, h)
    }

    /// Parse `background` (a CSS-style `#rrggbb` hex string) into RGB.
    pub fn background_rgb(&self) -> Result<[u8; 3]> {
        let hex = self.background.trim_start_matches('#');
        if hex.len() != 6 {
            anyhow::bail!(
                "[webcam].background must be #rrggbb (got {:?})",
                self.background
            );
        }
        let r = u8::from_str_radix(&hex[0..2], 16)?;
        let g = u8::from_str_radix(&hex[2..4], 16)?;
        let b = u8::from_str_radix(&hex[4..6], 16)?;
        Ok([r, g, b])
    }
}

impl AppConfig {
    /// Parse a TOML string into validated configuration.
    pub fn from_toml_str(raw: &str) -> Result<Self> {
        let cfg: AppConfig =
            toml::from_str(raw).context("parsing config.toml")?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Load and validate configuration from a file on disk.
    pub fn from_path(path: &std::path::Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("reading config at {}", path.display()))?;
        Self::from_toml_str(&raw)
    }

    /// Enforce structural invariants. Does not check that the asset catalog
    /// exists on disk (that happens later, non-fatally).
    ///
    /// This is the **single gate**: everything a config could get wrong is
    /// rejected here (at startup and on every hot reload), so no deferred
    /// validation can fail later inside `run_core` and wedge the pipeline.
    pub fn validate(&self) -> Result<()> {
        let t = &self.thresholds;
        if !(t.partial < t.medium && t.medium < t.open) {
            bail!(
                "[thresholds] must satisfy partial < medium < open (got partial={}, medium={}, open={})",
                t.partial,
                t.medium,
                t.open
            );
        }
        for v in [t.partial, t.medium, t.open] {
            if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                bail!(
                    "[thresholds] values must be RMS levels in [0.0, 1.0] \
                     (got {v})"
                );
            }
        }
        // Cross-check the derived mouth config (enabled-levels set etc.) — the
        // same call `run_core` uses, so a config accepted here can never fail
        // there.
        self.thresholds.to_mouth_config()?;

        for ms in [self.audio.attack_ms, self.audio.release_ms] {
            if !ms.is_finite() || !(0.1..=2000.0).contains(&ms) {
                bail!(
                    "[audio] attack_ms/release_ms must be finite and in [0.1, 2000] ms (got {ms})"
                );
            }
        }

        if self.audio.sample_rate == 0 {
            bail!("[audio].sample_rate must be non-zero");
        }
        if self.audio.effective_buffer_size() == 0 {
            bail!("[audio].buffer_size must be non-zero");
        }

        let (out_w, out_h) = self.webcam.output_dims();
        for (name, v) in [
            ("[webcam].output_size", self.webcam.output_size),
            ("[webcam].output_width", self.webcam.output_width),
            ("[webcam].output_height", self.webcam.output_height),
        ] {
            if !(0..=8192).contains(&v) {
                bail!("{name} must be in [0, 8192] (got {v})");
            }
        }
        if !(16..=8192).contains(&out_w) || !(16..=8192).contains(&out_h) {
            bail!(
                "[webcam] effective output dimensions must be in [16, 8192] \
                 (got {out_w}x{out_h})"
            );
        }
        if self.webcam.format == WebcamFormat::Yuyv && !out_w.is_multiple_of(2)
        {
            bail!(
                "[webcam] effective output width must be even when \
                 [webcam].format = \"yuyv\" (got {out_w}; use an even value or \
                 format = \"bgr4\")"
            );
        }
        if !(1..=120).contains(&self.webcam.fps) {
            bail!("[webcam].fps must be in [1, 120] (got {})", self.webcam.fps);
        }
        // The chroma fill must parse wherever the webcam path eventually uses
        // it — reject at the gate, not at webcam spawn.
        self.webcam.background_rgb().map_err(|e| {
            anyhow::anyhow!("[webcam].background: {}", format!("{e:#}").trim())
        })?;

        for (name, secs) in &self.timers {
            if !secs.is_finite() || *secs <= 0.0 {
                bail!("[timers].{name} must be a positive finite number (got {secs})");
            }
        }

        let b = &self.blink;
        if b.min_interval <= 0.0 || !b.min_interval.is_finite() {
            bail!("[blink].min_interval must be positive and finite");
        }
        if !b.max_interval.is_finite() || b.max_interval < b.min_interval {
            bail!(
                "[blink].max_interval ({}) must be finite and >= \
                 min_interval ({})",
                b.max_interval,
                b.min_interval
            );
        }
        if b.duration <= 0.0 || !b.duration.is_finite() {
            bail!("[blink].duration must be positive and finite");
        }
        if !(0.0..=1.0).contains(&b.double_chance) {
            bail!("[blink].double_chance must be in [0.0, 1.0]");
        }

        if !self.idle.timeout_secs.is_finite() || self.idle.timeout_secs < 0.0 {
            bail!(
                "[idle].timeout_secs must be a non-negative finite number (got {})",
                self.idle.timeout_secs
            );
        }

        if self.osc.enabled {
            self.osc
                .listen_addr
                .parse::<std::net::SocketAddr>()
                .map_err(|e| {
                    anyhow::anyhow!(
                        "[osc].listen_addr must be a host:port (got {:?}): {e}",
                        self.osc.listen_addr
                    )
                })?;
            if !self.osc.send_addr.is_empty() {
                self.osc
                    .send_addr
                    .parse::<std::net::SocketAddr>()
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "[osc].send_addr must be a host:port (got {:?}): {e}",
                            self.osc.send_addr
                        )
                    })?;
            }
        }

        let m = &self.motion;
        for (name, v) in [
            ("[motion].bob_amplitude", m.bob_amplitude),
            ("[motion].sway_amplitude", m.sway_amplitude),
        ] {
            if !v.is_finite() || !(0.0..=512.0).contains(&v) {
                bail!("{name} must be finite and in [0, 512] px (got {v})");
            }
        }
        if !m.sway_period.is_finite() || !(0.1..=60.0).contains(&m.sway_period)
        {
            bail!(
                "[motion].sway_period must be finite and in [0.1, 60] s (got {})",
                m.sway_period
            );
        }

        self.viseme
            .validate()
            .map_err(|e| anyhow::anyhow!("[viseme] {e}"))?;

        self.control
            .validate()
            .map_err(|e| anyhow::anyhow!("[control] {e}"))?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"
[audio]
sample_rate = 44100
latency = "low"

[thresholds]
partial = 0.02
medium = 0.08
open = 0.18

[engine]
default_emotion = "calm"
asset_root = "./assets"
"#;

    #[test]
    fn parses_minimal_config() {
        let cfg = AppConfig::from_toml_str(MINIMAL).expect("valid config");
        assert_eq!(cfg.engine.default_emotion, "calm");
        assert_eq!(cfg.audio.mode, AudioMode::Input);
        assert_eq!(cfg.audio.latency, LatencyMode::Low);
        assert_eq!(cfg.audio.effective_buffer_size(), 256);
        assert!((cfg.audio.attack_ms - 6.0).abs() < 1e-6); // default applied
        assert!(cfg.audio.device.is_empty());
        assert!(cfg.timers.is_empty()); // default empty
    }

    #[test]
    fn rejects_non_monotonic_thresholds() {
        let raw = MINIMAL.replacen("open = 0.18", "open = 0.05", 1);
        let err = AppConfig::from_toml_str(&raw).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("partial < medium < open"), "{msg}");
    }

    #[test]
    fn rejects_bad_envelope() {
        let raw = MINIMAL.replacen("[audio]", "[audio]\nattack_ms = 0.0", 1);
        let err = AppConfig::from_toml_str(&raw).unwrap_err();
        assert!(format!("{err:#}").contains("attack_ms"));
    }

    #[test]
    fn rejects_nonpositive_timer() {
        let raw = format!("{MINIMAL}\n[timers]\nsurprised = 0\n");
        let err = AppConfig::from_toml_str(&raw).unwrap_err();
        assert!(format!("{err:#}").contains("surprised"));
    }

    #[test]
    fn parses_loopback_mode_and_timers() {
        let raw = r#"
[audio]
sample_rate = 48000
latency = "stable"
attack_ms = 4.0
release_ms = 90.0
mode = "loopback"
device = "alsa_output.pci-0000_00_1b.0.analog-stereo.monitor"

[thresholds]
partial = 0.01
medium = 0.05
open = 0.12

[engine]
default_emotion = ""
asset_root = "./assets"

[timers]
surprised = 2.5
"#;
        let cfg = AppConfig::from_toml_str(raw).expect("valid");
        assert_eq!(cfg.audio.mode, AudioMode::Loopback);
        assert_eq!(cfg.audio.sample_rate, 48000);
        assert_eq!(cfg.audio.latency, LatencyMode::Stable);
        assert_eq!(cfg.audio.effective_buffer_size(), 1024);
        assert_eq!(cfg.timers.get("surprised"), Some(&2.5_f32));
    }

    #[test]
    fn blink_defaults_when_section_absent() {
        let cfg = AppConfig::from_toml_str(MINIMAL).unwrap();
        assert!(cfg.blink.enabled);
        assert_eq!(cfg.blink.min_interval, 2.5);
        assert_eq!(cfg.blink.max_interval, 6.0);
        assert!((cfg.blink.duration - 0.12).abs() < 1e-6);
    }

    #[test]
    fn blink_partial_section_uses_field_defaults() {
        let raw = format!(
            "{MINIMAL}\n[blink]\nenabled = false\nmin_interval = 3.0\n"
        );
        let cfg = AppConfig::from_toml_str(&raw).unwrap();
        assert!(!cfg.blink.enabled);
        assert_eq!(cfg.blink.min_interval, 3.0);
        // omitted fields keep defaults
        assert_eq!(cfg.blink.max_interval, 6.0);
        assert!((cfg.blink.duration - 0.12).abs() < 1e-6);
    }

    #[test]
    fn blink_rejects_bad_ranges() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        assert!(
            mk("[blink]\nmin_interval = 5.0\nmax_interval = 2.0\n").is_err()
        );
        assert!(mk("[blink]\nduration = 0.0\n").is_err());
        assert!(mk("[blink]\ndouble_chance = 2.0\n").is_err());
    }

    #[test]
    fn webcam_defaults_to_yuyv_and_30fps() {
        let cfg = AppConfig::from_toml_str(MINIMAL).unwrap();
        assert_eq!(cfg.webcam.format, WebcamFormat::Yuyv);
        assert_eq!(cfg.webcam.fps, 30);
    }

    #[test]
    fn webcam_parses_bgr4_format_and_custom_fps() {
        let raw = format!(
            "{MINIMAL}\n[webcam]\nenabled = true\nformat = \"bgr4\"\nfps = 24\n"
        );
        let cfg = AppConfig::from_toml_str(&raw).unwrap();
        assert!(cfg.webcam.enabled);
        assert_eq!(cfg.webcam.format, WebcamFormat::Bgr4);
        assert_eq!(cfg.webcam.fps, 24);
    }

    #[test]
    fn webcam_rejects_odd_size_for_yuyv() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        // YUYV (default format) needs an even edge length.
        assert!(mk("[webcam]\noutput_size = 513\n").is_err());
        // Odd size is fine with BGR4.
        assert!(mk("[webcam]\noutput_size = 513\nformat = \"bgr4\"\n").is_ok());
        // Non-square: width must be even for YUYV, height may be odd.
        assert!(
            mk("[webcam]\noutput_width = 1280\noutput_height = 720\n").is_ok()
        );
        assert!(
            mk("[webcam]\noutput_width = 1281\noutput_height = 720\n").is_err()
        );
        assert!(mk(
            "[webcam]\noutput_width = 1281\noutput_height = 720\nformat = \"bgr4\"\n"
        )
        .is_ok());
    }

    #[test]
    fn webcam_output_dims_square_default_and_override() {
        let cfg = AppConfig::from_toml_str(MINIMAL).unwrap();
        assert_eq!(cfg.webcam.output_dims(), (512, 512));

        let raw = format!(
            "{MINIMAL}\n[webcam]\noutput_width = 1280\noutput_height = 720\n"
        );
        let cfg = AppConfig::from_toml_str(&raw).unwrap();
        assert_eq!(cfg.webcam.output_dims(), (1280, 720));

        // Width only overrides the width; height falls back to output_size.
        let raw = format!("{MINIMAL}\n[webcam]\noutput_width = 1024\n");
        let cfg = AppConfig::from_toml_str(&raw).unwrap();
        assert_eq!(cfg.webcam.output_dims(), (1024, 512));
    }

    #[test]
    fn webcam_rejects_bad_fps() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        assert!(mk("[webcam]\nfps = 0\n").is_err());
        assert!(mk("[webcam]\nfps = 121\n").is_err());
        assert!(mk("[webcam]\nfps = 60\n").is_ok());
    }

    #[test]
    fn webcam_rejects_bad_chroma_color() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        assert!(mk("[webcam]\nbackground = \"#ff\"\n").is_err());
        assert!(mk("[webcam]\nbackground = \"notacolor\"\n").is_err());
        assert!(mk("[webcam]\nbackground = \"00ff00\"\n").is_ok());
        assert!(mk("[webcam]\nbackground = \"#00FF7F\"\n").is_ok());
    }

    #[test]
    fn thresholds_are_rms_levels_in_unit_range() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        // Out-of-range values are rejected at the config gate (not later,
        // inside the pipeline).
        assert!(mk("[thresholds]\nopen = 2.0\n").is_err());
        assert!(mk("[thresholds]\npartial = -0.1\n").is_err());
        assert!(mk("[thresholds]\nmedium = nan\n").is_err());
    }

    #[test]
    fn blink_max_interval_must_be_finite() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        assert!(mk("[blink]\nmax_interval = inf\n").is_err());
        assert!(mk("[blink]\nmax_interval = -1\n").is_err());
        assert!(mk("[blink]\nmin_interval = 2.0\nmax_interval = 2.0\n").is_ok());
    }

    #[test]
    fn webcam_defaults_steady_and_no_bg_image() {
        let cfg = AppConfig::from_toml_str(MINIMAL).unwrap();
        assert!(cfg.webcam.steady);
        assert!(cfg.webcam.background_image.is_empty());
    }

    #[test]
    fn webcam_parses_bg_image_and_steady_off() {
        let raw = format!(
            "{MINIMAL}\n[webcam]\nbackground_image = \"backgrounds/office.png\"\nsteady = false\n"
        );
        let cfg = AppConfig::from_toml_str(&raw).unwrap();
        assert_eq!(cfg.webcam.background_image, "backgrounds/office.png");
        assert!(!cfg.webcam.steady);
    }

    #[test]
    fn idle_defaults_to_8_seconds() {
        let cfg = AppConfig::from_toml_str(MINIMAL).unwrap();
        assert!((cfg.idle.timeout_secs - 8.0).abs() < 1e-6);
    }

    #[test]
    fn idle_timeout_is_configurable() {
        let raw = format!("{MINIMAL}\n[idle]\ntimeout_secs = 3.5\n");
        let cfg = AppConfig::from_toml_str(&raw).unwrap();
        assert!((cfg.idle.timeout_secs - 3.5).abs() < 1e-6);
    }

    #[test]
    fn idle_rejects_negative_or_non_finite() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        assert!(mk("[idle]\ntimeout_secs = -1.0\n").is_err());
        assert!(mk("[idle]\ntimeout_secs = 0.0\n").is_ok()); // 0 disables
    }

    #[test]
    fn osc_defaults_to_disabled_loopback() {
        let cfg = AppConfig::from_toml_str(MINIMAL).unwrap();
        assert!(!cfg.osc.enabled);
        assert_eq!(cfg.osc.listen_addr, "127.0.0.1:9000");
        assert!(cfg.osc.send_addr.is_empty());
    }

    #[test]
    fn osc_parses_enabled_with_send_addr() {
        let raw = format!(
            "{MINIMAL}\n[osc]\nenabled = true\nlisten_addr = \"0.0.0.0:9000\"\nsend_addr = \"127.0.0.1:9001\"\n"
        );
        let cfg = AppConfig::from_toml_str(&raw).unwrap();
        assert!(cfg.osc.enabled);
        assert_eq!(cfg.osc.listen_addr, "0.0.0.0:9000");
        assert_eq!(cfg.osc.send_addr, "127.0.0.1:9001");
    }

    #[test]
    fn osc_rejects_bad_addresses_when_enabled() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        assert!(mk("[osc]\nenabled = true\nlisten_addr = \"not-an-addr\"\n")
            .is_err());
        assert!(mk(
            "[osc]\nenabled = true\nlisten_addr = \"127.0.0.1:9000\"\nsend_addr = \"bad\"\n"
        )
        .is_err());
        // A bad address is ignored while disabled (never parsed).
        assert!(mk("[osc]\nlisten_addr = \"not-an-addr\"\n").is_ok());
    }

    #[test]
    fn motion_defaults_bob_on_sway_off() {
        let cfg = AppConfig::from_toml_str(MINIMAL).unwrap();
        assert!(cfg.motion.enabled);
        assert!(cfg.motion.bob_enabled);
        assert!(!cfg.motion.sway_enabled);
        assert_eq!(cfg.motion.bob_amplitude, 4.0);
        assert_eq!(cfg.motion.sway_period, 6.0);
        assert!(cfg.motion.active());
    }

    #[test]
    fn motion_offset_bob_and_sway() {
        let m = MotionSettings::default();
        let t = std::time::Duration::ZERO;
        // At full volume the bob raises the avatar by `bob_amplitude` px.
        let (dx, dy) = m.offset(1.0, MouthState::Open, t);
        assert_eq!(dx, 0);
        assert_eq!(dy, -(m.bob_amplitude.round() as i32));
        // Silence → no bob.
        assert_eq!(m.offset(0.0, MouthState::Closed, t), (0, 0));
        // Sway off by default → no drift while idle.
        assert_eq!(m.offset(0.0, MouthState::Closed, t), (0, 0));

        // With sway on, idle produces a drift (bob stays at rest). At
        // phase π/2 both sin and cos terms are non-zero.
        let s = MotionSettings {
            sway_enabled: true,
            ..MotionSettings::default()
        };
        let tq = std::time::Duration::from_secs_f32(s.sway_period / 4.0);
        let (dx, dy) = s.offset(0.0, MouthState::Closed, tq);
        assert_ne!(dx, 0);
        assert_ne!(dy, 0);
        // Talking (mouth open) suppresses sway.
        let (dx, dy) = s.offset(0.0, MouthState::Open, tq);
        assert_eq!((dx, dy), (0, 0));

        // Master disable kills everything.
        let off = MotionSettings {
            enabled: false,
            ..MotionSettings::default()
        };
        assert!(!off.active());
        assert_eq!(off.offset(1.0, MouthState::Open, t), (0, 0));
    }

    #[test]
    fn motion_rejects_bad_ranges() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        assert!(mk("[motion]\nbob_amplitude = -1.0\n").is_err());
        assert!(mk("[motion]\nsway_amplitude = 1000.0\n").is_err());
        assert!(mk("[motion]\nsway_period = 0.0\n").is_err());
        assert!(
            mk("[motion]\nbob_amplitude = 8.0\nsway_period = 3.0\n").is_ok()
        );
    }

    #[test]
    fn mouth_mode_defaults_to_levels() {
        let cfg = AppConfig::from_toml_str(MINIMAL).unwrap();
        assert_eq!(cfg.mouth.mode, MouthMode::Levels);
        assert_eq!(cfg.viseme.n_mels, 40);
        assert_eq!(cfg.viseme.classes, 10);
        assert_eq!(cfg.viseme.model, "");
    }

    #[test]
    fn mouth_mode_and_viseme_parse() {
        let raw = format!(
            "{MINIMAL}\n[mouth]\nmode = \"visemes\"\n[viseme]\nmodel = \"baldie.onnx\"\nclasses = 10\n"
        );
        let cfg = AppConfig::from_toml_str(&raw).unwrap();
        assert_eq!(cfg.mouth.mode, MouthMode::Visemes);
        assert_eq!(cfg.viseme.model, "baldie.onnx");
        assert_eq!(cfg.viseme.classes, 10);
    }

    #[test]
    fn viseme_rejects_bad_ranges() {
        let mk = |toml: &str| {
            AppConfig::from_toml_str(&format!("{MINIMAL}\n{toml}"))
        };
        assert!(mk("[viseme]\nclasses = 8\n").is_err());
        assert!(mk("[viseme]\nn_mels = 0\n").is_err());
        assert!(mk("[viseme]\nhop_ms = 30.0\nwindow_ms = 25.0\n").is_err());
        assert!(mk("[viseme]\nmin_confidence = 2.0\n").is_err());
        assert!(mk("[viseme]\nhold_ms = 100.0\n").is_ok());
    }
}
