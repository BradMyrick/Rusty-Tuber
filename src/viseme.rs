//! Sound-recognition viseme classifier.
//!
//! Drains mono samples from a lock-free ring buffer (written by the realtime
//! audio callback), computes a log-mel spectrogram, and feeds a small ONNX
//! classifier that maps the current articulatory gesture onto one of the nine
//! [`Viseme`] mouth shapes. The result is posted to the state task as
//! [`StateCommand::SetViseme`].
//!
//! Everything here runs **off the audio thread** (a dedicated OS thread): the
//! realtime callback only does a lock-free `push_slice` of (downmixed) samples.
//!
//! ## Model contract
//!
//! The ONNX model (`[viseme].model`) takes a single input tensor of shape
//! `[1, context_frames, n_mels]` (float32 log-mel frames) and emits `[1,
//! classes]` logits. Class order follows [`Viseme::ALL`]:
//! `aa_ah, ee_ih, oh_ou, oo_w, mbp, fv, s_z, d_t_n, l_r` — plus an optional
//! trailing `rest` class when `[viseme].classes = 10`. When no model is
//! configured (or it fails to load), an energy fallback drives the mouth so
//! the avatar still reacts. `training/features.py` mirrors the feature
//! extraction below exactly; the two must stay in lockstep.

use crate::audio::{EffectiveRate, SampleRing};
use crate::config::VisemeSettings;
use crate::protocol::Viseme;
use crate::state::StateCommand;
use anyhow::{bail, Context, Result};
use realfft::num_complex::Complex;
use realfft::{RealFftPlanner, RealToComplex};
use ringbuf::traits::{Consumer as _, Observer as _};
use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc::UnboundedSender;
use tracing::{debug, info, warn};

// ---------------------------------------------------------------------------
// Log-mel feature extraction
// ---------------------------------------------------------------------------

/// Streaming short-time log-mel feature extractor. `process` consumes arbitrary
/// sample chunks and returns `(frame_energy, mel_frame)` per completed analysis
/// frame (every `hop` samples, over a `window` of samples).
pub struct MelFeatures {
    window_size: usize,
    hop_size: usize,
    n_mels: usize,
    fft: Arc<dyn RealToComplex<f32>>,
    window: Vec<f32>,
    mel_filters: Vec<Vec<f32>>,
    // Streaming state.
    samples: Vec<f32>,
    next_frame_start: usize,
    scratch: Vec<f32>,
    spectrum: Vec<Complex<f32>>,
}

impl MelFeatures {
    pub fn new(
        sample_rate: u32,
        window_ms: f32,
        hop_ms: f32,
        n_mels: usize,
    ) -> Self {
        // round-half-up (floor(x + 0.5)): MUST match training/features.py,
        // which uses the same convention — Python's round() is banker's
        // rounding and would disagree on exact halves (44.1 kHz × 25 ms).
        let window_size = ((sample_rate as f32 * window_ms / 1000.0 + 0.5)
            .floor() as usize)
            .max(1);
        let hop_size = ((sample_rate as f32 * hop_ms / 1000.0 + 0.5).floor()
            as usize)
            .max(1);
        let n_fft = window_size.next_power_of_two().max(2);
        let window = hann_window(window_size);
        let fft = RealFftPlanner::<f32>::new().plan_fft_forward(n_fft);
        let mel_filters = mel_filterbank(sample_rate, n_fft, n_mels);
        let scratch = vec![0.0f32; n_fft];
        let spectrum = vec![Complex::new(0.0, 0.0); n_fft / 2 + 1];
        MelFeatures {
            window_size,
            hop_size,
            n_mels,
            fft,
            window,
            mel_filters,
            samples: Vec::new(),
            next_frame_start: 0,
            scratch,
            spectrum,
        }
    }

    /// The number of mel bins per frame.
    pub fn n_mels(&self) -> usize {
        self.n_mels
    }

    /// Consume samples and produce `(energy, mel)` per completed frame. A
    /// frame whose FFT fails (a construction-invariant break, not an input
    /// property) is skipped rather than panicking the classifier thread.
    pub fn process(&mut self, new_samples: &[f32]) -> Vec<(f32, Vec<f32>)> {
        self.samples.extend_from_slice(new_samples);
        let mut out = Vec::new();
        while self.samples.len() >= self.next_frame_start + self.window_size {
            let start = self.next_frame_start;
            let end = start + self.window_size;
            let frame = self.samples[start..end].to_vec();
            if let Some((energy, mel)) = self.mel_frame(&frame) {
                out.push((energy, mel));
            }
            self.next_frame_start += self.hop_size;
        }
        // Samples before `next_frame_start` have been fully consumed by the
        // frames above (each already extracted); drop them and re-base.
        if self.next_frame_start > 0 {
            self.samples.drain(..self.next_frame_start);
            self.next_frame_start = 0;
        }
        out
    }

    /// Compute one log-mel frame plus its raw RMS energy. `None` only on an
    /// FFT failure, which cannot happen with correctly-sized buffers (the
    /// sizes are fixed at construction) — skip defensively instead of
    /// panicking.
    fn mel_frame(&mut self, frame: &[f32]) -> Option<(f32, Vec<f32>)> {
        // RMS energy of the raw window (silence gate).
        let energy = rms(frame);

        // Hann-window + zero-pad into `scratch` (length n_fft).
        self.scratch.fill(0.0);
        for (i, &s) in frame.iter().enumerate() {
            self.scratch[i] = s * self.window[i];
        }
        if let Err(e) = self.fft.process(&mut self.scratch, &mut self.spectrum)
        {
            tracing::warn!(
                error = %e,
                "mel FFT failed (skipping frame); this indicates an internal \
                 buffer-size bug"
            );
            return None;
        }

        let mut mel = vec![0.0f32; self.n_mels];
        for (m, filter) in self.mel_filters.iter().enumerate() {
            let mut acc = 0.0f32;
            for (k, &w) in filter.iter().enumerate() {
                let c = self.spectrum[k];
                let power = c.re * c.re + c.im * c.im;
                acc += w * power;
            }
            mel[m] = (acc + 1e-10).log10();
        }
        Some((energy, mel))
    }
}

/// Root-mean-square of a slice, in roughly `[0, 1]`.
fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum_sq: f32 = samples
        .iter()
        .map(|&s| {
            let s = s.clamp(-1.0, 1.0);
            s * s
        })
        .sum();
    (sum_sq / samples.len() as f32).sqrt()
}

fn hann_window(len: usize) -> Vec<f32> {
    if len == 1 {
        return vec![1.0];
    }
    let n = (len - 1) as f32;
    (0..len)
        .map(|i| 0.5 - 0.5 * (std::f32::consts::TAU * i as f32 / n).cos())
        .collect()
}

fn hz_to_mel(hz: f32) -> f32 {
    2595.0 * (1.0 + hz / 700.0).log10()
}

fn mel_to_hz(mel: f32) -> f32 {
    700.0 * (10f32.powf(mel / 2595.0) - 1.0)
}

/// Triangular mel filterbank, unit-area normalised: one row per mel bin, one
/// column per FFT bin (length `n_fft/2 + 1`).
fn mel_filterbank(
    sample_rate: u32,
    n_fft: usize,
    n_mels: usize,
) -> Vec<Vec<f32>> {
    let n_bins = n_fft / 2 + 1;
    let nyquist = sample_rate as f32 / 2.0;
    let mel_lo = hz_to_mel(0.0);
    let mel_hi = hz_to_mel(nyquist);
    let mel_pts: Vec<f32> = (0..n_mels + 2)
        .map(|i| mel_lo + (mel_hi - mel_lo) * i as f32 / (n_mels + 1) as f32)
        .map(mel_to_hz)
        .collect();

    let mut filters = vec![vec![0.0f32; n_bins]; n_mels];
    for m in 0..n_mels {
        let (left, center, right) =
            (mel_pts[m], mel_pts[m + 1], mel_pts[m + 2]);
        let mut sum = 0.0f32;
        for (k, slot) in filters[m].iter_mut().enumerate() {
            let f = k as f32 * sample_rate as f32 / n_fft as f32;
            let w = if f <= left || f >= right {
                0.0
            } else if f <= center {
                (f - left) / (center - left)
            } else {
                (right - f) / (right - center)
            };
            *slot = w;
            sum += w;
        }
        if sum > 0.0 {
            for slot in &mut filters[m] {
                *slot /= sum;
            }
        }
    }
    filters
}

// ---------------------------------------------------------------------------
// Classification models
// ---------------------------------------------------------------------------

/// A pluggable viseme classifier. Returns raw logits, one per class (length
/// `classes`; order follows [`Viseme::ALL`], with an optional trailing rest
/// class when `classes == 10`).
pub trait VisemeModel: Send + Sync {
    fn classify(
        &self,
        features: &[f32],
        frames: usize,
        mels: usize,
    ) -> Result<Vec<f32>>;
}

/// ONNX-backed classifier (via `tract-onnx`). Loaded once at startup.
pub struct TractVisemeModel {
    plan: Arc<tract_onnx::prelude::TypedRunnableModel>,
}

impl TractVisemeModel {
    /// Load and **verify** the model: runs one dummy inference of the
    /// documented shape (`[1, context_frames, n_mels]`) and checks the output
    /// length against `classes`, so a config/model mismatch fails loudly at
    /// startup instead of silently in the classifier loop.
    pub fn load(
        path: &Path,
        context_frames: usize,
        n_mels: usize,
        classes: usize,
    ) -> Result<Self> {
        use tract_onnx::prelude::{Framework, InferenceModelExt, IntoRunnable};
        let plan = tract_onnx::onnx()
            .model_for_path(path)
            .with_context(|| {
                format!("loading viseme model {}", path.display())
            })?
            .into_optimized()
            .with_context(|| "optimizing viseme model")?
            .into_runnable()
            .with_context(|| "compiling viseme model")?;
        let model = TractVisemeModel { plan };
        let dummy = model
            .classify(
                &vec![0.0f32; context_frames * n_mels],
                context_frames,
                n_mels,
            )
            .with_context(|| "verifying viseme model with a dummy inference")?;
        if dummy.len() != classes {
            bail!(
                "viseme model emits {} classes but [viseme].classes = {} — \
                 fix classes/context_frames/n_mels to match the model",
                dummy.len(),
                classes
            );
        }
        Ok(model)
    }
}

impl VisemeModel for TractVisemeModel {
    fn classify(
        &self,
        features: &[f32],
        frames: usize,
        mels: usize,
    ) -> Result<Vec<f32>> {
        use tract_onnx::prelude::{tvec, Tensor};
        let tensor = Tensor::from_shape(&[1, frames, mels], features)
            .context("shaping viseme input tensor")?;
        let result = self
            .plan
            .run(tvec!(tensor.into()))
            .context("running viseme model")?;
        let view = result[0]
            .to_plain_array_view::<f32>()
            .context("reading viseme logits")?;
        Ok(view.iter().copied().collect())
    }
}

/// Deterministic energy fallback: no network, maps short-time energy onto a
/// plausible mouth shape so the avatar reacts even without a trained model. Not
/// a real recogniser — a placeholder for when `[viseme].model` is unset.
pub struct EnergyVisemeModel;

impl VisemeModel for EnergyVisemeModel {
    fn classify(
        &self,
        features: &[f32],
        frames: usize,
        mels: usize,
    ) -> Result<Vec<f32>> {
        // Mean log-mel energy across the context window.
        let mean = if features.is_empty() {
            0.0
        } else {
            features.iter().sum::<f32>() / features.len() as f32
        };
        // Log-mel is negative; normalise a rough "loudness" in [0, 1].
        let loudness = ((mean + 4.0) / 6.0).clamp(0.0, 1.0);
        // Map loudness onto an ordered set of shapes (rest class always low).
        let idx = ((loudness * Viseme::ALL.len() as f32).round() as usize)
            .min(Viseme::ALL.len() - 1);
        let mut logits = vec![-1.0f32; Viseme::ALL.len() + 1];
        logits[idx] = 1.0;
        let _ = (frames, mels);
        Ok(logits)
    }
}

// ---------------------------------------------------------------------------
// Post-processing: argmax + confidence + hold
// ---------------------------------------------------------------------------

/// Applies the viseme coding rules from the baldie spec: argmax with a
/// confidence floor, a hold/hysteresis to reduce flapping, and a silence gate.
pub struct VisemePostProcessor {
    classes: usize,
    min_confidence: f32,
    hold: Duration,
    silence_threshold: f32,
    current: Option<Viseme>,
    held_since: Instant,
}

impl VisemePostProcessor {
    pub fn new(cfg: &VisemeSettings) -> Self {
        VisemePostProcessor {
            classes: cfg.classes,
            min_confidence: cfg.min_confidence,
            hold: Duration::from_secs_f32(cfg.hold_ms / 1000.0),
            silence_threshold: cfg.silence_threshold,
            current: None,
            held_since: Instant::now(),
        }
    }

    /// Map logits + short-time energy to the viseme to display (`None` = rest).
    pub fn process(
        &mut self,
        logits: &[f32],
        energy: f32,
        now: Instant,
    ) -> Option<Viseme> {
        if energy < self.silence_threshold {
            self.current = None;
            self.held_since = now;
            return None;
        }

        let Some(pred) = self.argmax(logits) else {
            // Low confidence or an explicit rest class while still speaking:
            // hold the current shape to avoid flapping.
            return self.current;
        };

        match self.current {
            None => {
                self.current = Some(pred);
                self.held_since = now;
            }
            Some(cur) if cur != pred => {
                if now.duration_since(self.held_since) >= self.hold {
                    self.current = Some(pred);
                    self.held_since = now;
                }
                // else: keep the current shape until it's been held long enough.
            }
            Some(_) => {}
        }
        self.current
    }

    /// Softmax-argmax over the first `classes` logits, gated by confidence and
    /// (when `classes == Viseme::ALL.len() + 1`) an explicit rest class at the
    /// trailing index.
    fn argmax(&self, logits: &[f32]) -> Option<Viseme> {
        if logits.is_empty() {
            return None;
        }
        let n = logits.len().min(self.classes);
        let max = logits[..n]
            .iter()
            .copied()
            .fold(f32::NEG_INFINITY, f32::max);
        let sum: f32 = logits[..n].iter().map(|&x| (x - max).exp()).sum();
        if !sum.is_finite() || sum <= 0.0 {
            return None;
        }
        let mut best_idx = 0usize;
        let mut best_conf = 0.0f32;
        for (i, &x) in logits[..n].iter().enumerate() {
            let p = (x - max).exp() / sum;
            if p > best_conf {
                best_conf = p;
                best_idx = i;
            }
        }
        // Trailing rest class maps to silence/rest.
        if self.classes == Viseme::ALL.len() + 1
            && best_idx == Viseme::ALL.len()
        {
            return None;
        }
        if best_conf < self.min_confidence {
            return None;
        }
        Viseme::ALL.get(best_idx).copied()
    }
}

// ---------------------------------------------------------------------------
// Classifier loop
// ---------------------------------------------------------------------------

/// Build the classifier model from `[viseme]`. Empty `model` path → energy
/// fallback; a configured-but-unreadable (or shape-mismatched) model logs a
/// warning and falls back.
pub fn build_model(cfg: &VisemeSettings) -> Box<dyn VisemeModel> {
    if cfg.model.is_empty() {
        info!("no [viseme].model configured; using the energy fallback");
        return Box::new(EnergyVisemeModel);
    }
    let path = Path::new(&cfg.model);
    match TractVisemeModel::load(
        path,
        cfg.context_frames,
        cfg.n_mels,
        cfg.classes,
    ) {
        Ok(m) => {
            info!(model = %cfg.model, "loaded viseme ONNX model");
            Box::new(m)
        }
        Err(e) => {
            warn!(
                model = %cfg.model,
                error = %format!("{e:#}"),
                "failed to load viseme model; using the energy fallback"
            );
            Box::new(EnergyVisemeModel)
        }
    }
}

/// Spawn the classifier on its own OS thread. Drains `consumer`, computes mel
/// features, runs the model every `[viseme].hop_ms`, and posts
/// [`StateCommand::SetViseme`] whenever the displayed shape changes.
///
/// `effective_rate` mirrors the live stream's sample rate: if capture falls
/// back to a device-default rate that differs from the configured one, the mel
/// filterbank is rebuilt and the context flushed (features are rate-dependent).
pub fn spawn_viseme(
    consumer: ringbuf::Cons<SampleRing>,
    cfg: VisemeSettings,
    sample_rate: u32,
    effective_rate: EffectiveRate,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    model: Box<dyn VisemeModel>,
    cmd_tx: UnboundedSender<StateCommand>,
) -> std::thread::JoinHandle<()> {
    std::thread::Builder::new()
        .name("viseme".into())
        .spawn(move || {
            info!("viseme classifier thread started");
            let mut feats = MelFeatures::new(
                sample_rate,
                cfg.window_ms,
                cfg.hop_ms,
                cfg.n_mels,
            );
            let mut post = VisemePostProcessor::new(&cfg);
            let mut consumer = consumer;
            let mut scratch = vec![0.0f32; 4096];
            let mut context: VecDeque<Vec<f32>> =
                VecDeque::with_capacity(cfg.context_frames);
            let mut feature_buf =
                Vec::with_capacity(cfg.context_frames * cfg.n_mels);
            let mut last_sent: Option<Viseme> = None;
            let mut rate = sample_rate;
            // Idle poll backoff: starts at 1 ms, doubles to 8 ms while no
            // audio is arriving, resets on data.
            let mut idle_sleep = Duration::from_millis(1);
            // The context window needs ~(context_frames × hop_ms) of audio;
            // anything much beyond that is backlog — drop it and jump to live.
            let keep_samples = sample_rate as usize
                * (cfg.context_frames * cfg.hop_ms as usize + 250)
                / 1000;
            // Rate-limit anchor for inference-error logging. `checked_sub`
            // (not `-`): on a machine with <10 s of monotonic uptime the
            // plain subtraction would panic; fall back to "long ago" so the
            // first error logs immediately.
            let mut last_err_log = Instant::now()
                .checked_sub(Duration::from_secs(10))
                .unwrap_or_else(|| Instant::now() - Duration::from_millis(1));
            loop {
                // Core teardown (hot reload / shutdown).
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    info!("viseme classifier thread stopped (core teardown)");
                    return;
                }
                // Follow the live stream rate (device-default fallbacks).
                let live = effective_rate.load(Ordering::Relaxed);
                if live != 0 && live != rate {
                    warn!(
                        from_hz = rate,
                        to_hz = live,
                        "audio sample rate changed; rebuilding mel filterbank"
                    );
                    rate = live;
                    feats = MelFeatures::new(
                        rate,
                        cfg.window_ms,
                        cfg.hop_ms,
                        cfg.n_mels,
                    );
                    context.clear();
                }
                // Skip-ahead: if the producer has overflowed (or we stalled),
                // discard all but the last `keep_samples` so the mouth tracks
                // live audio instead of accumulating latency.
                let occupied = consumer.occupied_len();
                if occupied > keep_samples {
                    consumer.skip(occupied - keep_samples);
                }
                let n = consumer.pop_slice(&mut scratch);
                if n == 0 {
                    // No data: brief park to avoid a busy-wait, backing off
                    // while idle (data arrives at buffer cadence, ~6 ms, so a
                    // 1 ms fixed poll just burns wakeups; the backoff resets
                    // on the next buffer and stays well under one hop).
                    std::thread::sleep(idle_sleep);
                    idle_sleep = (idle_sleep * 2).min(Duration::from_millis(8));
                    continue;
                }
                idle_sleep = Duration::from_millis(1);
                if stop.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                for (energy, frame) in feats.process(&scratch[..n]) {
                    context.push_back(frame);
                    while context.len() > cfg.context_frames {
                        context.pop_front();
                    }
                    if context.len() < cfg.context_frames {
                        continue;
                    }
                    feature_buf.clear();
                    for f in &context {
                        feature_buf.extend_from_slice(f);
                    }
                    let logits = match model.classify(
                        &feature_buf,
                        cfg.context_frames,
                        cfg.n_mels,
                    ) {
                        Ok(l) => l,
                        Err(e) => {
                            // Rate-limited: a permanent mismatch logs at
                            // startup (build_model); this catches runtime
                            // regressions without flooding the log at 100 Hz.
                            if last_err_log.elapsed() >= Duration::from_secs(10)
                            {
                                warn!(
                                    error = %format!("{e:#}"),
                                    "viseme inference failed (logging at most \
                                     every 10s)"
                                );
                                last_err_log = Instant::now();
                            }
                            Vec::new()
                        }
                    };
                    let now = Instant::now();
                    let viseme = post.process(&logits, energy, now);
                    if viseme != last_sent {
                        debug!(
                            energy,
                            viseme = ?viseme.map(|v| v.as_str()),
                            "viseme classified"
                        );
                        if cmd_tx.send(StateCommand::SetViseme(viseme)).is_err()
                        {
                            return; // state task dropped the sender → shutdown
                        }
                        last_sent = viseme;
                    }
                }
            }
        })
        .expect("spawn viseme thread")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hann_window_symmetric_and_unit_peak() {
        let w = hann_window(5);
        assert_eq!(w[0], 0.0);
        assert_eq!(w[2], 1.0);
        assert_eq!(w[4], 0.0);
        // middle of a 4-sample window is symmetric
        let w = hann_window(4);
        assert!((w[1] - w[2]).abs() < 1e-6);
    }

    #[test]
    fn mel_filterbank_has_expected_shape_and_unit_area() {
        let filters = mel_filterbank(16000, 512, 40);
        assert_eq!(filters.len(), 40);
        assert_eq!(filters[0].len(), 512 / 2 + 1);
        for f in filters.iter().take(5) {
            let sum: f32 = f.iter().sum();
            if sum > 0.0 {
                assert!((sum - 1.0).abs() < 1e-3, "sum = {sum}");
            }
        }
    }

    #[test]
    fn mel_features_stream_overlapping_frames() {
        let mut feats = MelFeatures::new(1000, 20.0, 10.0, 8);
        // window = 20 samples, hop = 10 samples at 1 kHz.
        let signal: Vec<f32> = (0..40).map(|i| i as f32).collect();
        let frames = feats.process(&signal);
        // starts at 0, 10, 20 → three full frames in 40 samples.
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].1.len(), 8);
        // Energy of an all-positive ramp is non-zero.
        assert!(frames[0].0 > 0.0);
    }

    #[test]
    fn post_processor_silence_gate() {
        let cfg = VisemeSettings::default();
        let mut p = VisemePostProcessor::new(&cfg);
        let now = Instant::now();
        assert_eq!(
            p.process(
                &[1.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0, 0.0],
                0.0,
                now
            ),
            None
        );
    }

    #[test]
    fn post_processor_argmax_and_hold() {
        // First frame after silence goes straight to the argmax (no lead).
        let cfg = VisemeSettings {
            hold_ms: 0.0,
            ..VisemeSettings::default()
        };
        let mut p = VisemePostProcessor::new(&cfg);
        let t0 = Instant::now();
        // Logits favouring EeIh (index 1), above the silence gate.
        let logits = vec![0.1, 1.0, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1];
        assert_eq!(p.process(&logits, 0.5, t0), Some(Viseme::EeIh));
        // A different argmax switches immediately with hold_ms = 0.
        let logits2 = vec![1.0, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1, 0.1];
        assert_eq!(p.process(&logits2, 0.5, t0), Some(Viseme::AaAh));
    }

    #[test]
    fn post_processor_hold_hysteresis() {
        let cfg = VisemeSettings {
            hold_ms: 50.0,
            ..VisemeSettings::default()
        };
        let mut p = VisemePostProcessor::new(&cfg);
        let t0 = Instant::now();
        let logits = |idx: usize| {
            let mut v = vec![0.1f32; 10];
            v[idx] = 1.0;
            v
        };
        assert_eq!(p.process(&logits(1), 0.5, t0), Some(Viseme::EeIh));
        // A conflicting classification within the hold window is ignored.
        assert_eq!(
            p.process(&logits(2), 0.5, t0 + Duration::from_millis(20)),
            Some(Viseme::EeIh)
        );
        // After the hold elapses, the new shape wins.
        assert_eq!(
            p.process(&logits(2), 0.5, t0 + Duration::from_millis(60)),
            Some(Viseme::OhOu)
        );
    }

    #[test]
    fn post_processor_rest_class() {
        let cfg = VisemeSettings {
            classes: 10,
            ..VisemeSettings::default()
        };
        let mut p = VisemePostProcessor::new(&cfg);
        let t0 = Instant::now();
        let mut logits = vec![0.1f32; 10];
        logits[9] = 1.0; // rest class wins
        assert_eq!(p.process(&logits, 0.5, t0), None);
    }
}
