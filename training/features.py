"""Log-mel feature extraction matching ``src/viseme.rs`` exactly.

Rusty-Tuber feeds the classifier a ``[1, context_frames, n_mels]`` tensor of
log-mel frames. For the trained model to behave the same at inference time, the
training features MUST mirror the Rust code:

* window   = floor(sample_rate * window_ms / 1000 + 0.5)   (Hann, symmetric)
* hop      = floor(sample_rate * hop_ms / 1000 + 0.5)
  (round-half-up on purpose — Python's built-in round() is banker's rounding
  and would disagree with the Rust side on exact halves, e.g. 44.1 kHz x 25 ms)
* n_fft    = window_size.next_power_of_two()
* mel      = hz_to_mel 2595*log10(1 + hz/700); mel_to_hz 700*(10**(m/2595) - 1)
* mel bins = n_mels + 2 linearly-spaced mel points between 0 and Nyquist,
             triangular filters, each normalised to unit area
* value    = log10(sum(filter * power_spectrum) + 1e-10)

Only numpy is used here (no torch), so this module can be run and tested
without a GPU.
"""

from __future__ import annotations

import numpy as np


def hz_to_mel(hz: float) -> float:
    return 2595.0 * np.log10(1.0 + hz / 700.0)


def mel_to_hz(mel: float) -> float:
    return 700.0 * (10.0 ** (mel / 2595.0) - 1.0)


def mel_filterbank(sample_rate: int, n_fft: int, n_mels: int) -> np.ndarray:
    """Return a ``(n_mels, n_fft//2 + 1)`` triangular filterbank (unit area)."""
    n_bins = n_fft // 2 + 1
    nyquist = sample_rate / 2.0
    mel_pts = mel_to_hz(
        np.linspace(hz_to_mel(0.0), hz_to_mel(nyquist), n_mels + 2)
    )
    freqs = np.arange(n_bins, dtype=np.float64) * sample_rate / n_fft

    filters = []
    for m in range(n_mels):
        left, center, right = mel_pts[m], mel_pts[m + 1], mel_pts[m + 2]
        up = (freqs - left) / (center - left)
        down = (right - freqs) / (right - center)
        w = np.clip(np.minimum(up, down), 0.0, None).astype(np.float32)
        total = w.sum()
        if total > 0.0:
            w = w / total
        filters.append(w)
    return np.stack(filters)


def log_mel(
    samples: np.ndarray,
    sample_rate: int,
    n_mels: int = 40,
    window_ms: float = 25.0,
    hop_ms: float = 10.0,
) -> tuple[np.ndarray, np.ndarray]:
    """Compute log-mel frames and their centre times.

    Returns ``(frames, times)`` where ``frames`` has shape ``(T, n_mels)`` and
    ``times`` (seconds) is the centre time of each frame.
    """
    samples = np.asarray(samples, dtype=np.float32)
    if samples.ndim > 1:
        samples = samples.mean(axis=1)

    window_size = max(1, int(np.floor(sample_rate * window_ms / 1000.0 + 0.5)))
    hop = max(1, int(np.floor(sample_rate * hop_ms / 1000.0 + 0.5)))
    n_fft = 1
    while n_fft < window_size:
        n_fft *= 2
    n_fft = max(2, n_fft)

    window = np.hanning(window_size).astype(np.float32)
    filters = mel_filterbank(sample_rate, n_fft, n_mels)

    if len(samples) < window_size:
        empty = np.zeros((0, n_mels), dtype=np.float32)
        return empty, empty

    n_frames = (len(samples) - window_size) // hop + 1
    idx = np.arange(window_size)[None, :] + hop * np.arange(n_frames)[:, None]
    seg = samples[idx] * window[None, :]  # (n_frames, window_size)

    padded = np.zeros((n_frames, n_fft), dtype=np.float32)
    padded[:, :window_size] = seg
    spec = np.fft.rfft(padded, axis=1)  # (n_frames, n_fft//2 + 1)
    power = (spec.real**2 + spec.imag**2).astype(np.float32)

    frames = np.log10(power @ filters.T + 1e-10).astype(np.float32)
    times = (np.arange(n_frames) * hop + window_size / 2.0) / sample_rate
    return frames, times
