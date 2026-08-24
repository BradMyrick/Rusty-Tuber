"""Generate synthetic aligned audio for a smoke test of the training pipeline.

This is *not* real speech — each viseme is rendered as a stylised acoustic cue
(a formant pair for vowels, band-passed noise for fricatives/affricates, silence
for rest). It is enough to prove the whole loop end-to-end:

    make_synthetic -> train -> ONNX export -> Rusty-Tuber inference

before you point the pipeline at a real aligned corpus. The model trained on
this data will be meaningless for real voices; swap the manifest for real data
(TIMIT / LibriSpeech + MFA) to train something usable.

Writes ``<out-dir>/utt_<i>.wav`` and ``<out-dir>/manifest.jsonl``.
"""

from __future__ import annotations

import argparse
import json
import os
import wave

import numpy as np

from phonemes import REST, VISEMES

# Representative TIMIT phone used for each viseme in the synthetic manifest, so
# the phoneme -> viseme mapping path is exercised too.
PHONE_FOR_VISEME = {
    "aa_ah": "aa",
    "ee_ih": "iy",
    "oh_ou": "ao",
    "oo_w": "uw",
    "mbp": "m",
    "fv": "f",
    "s_z": "sh",
    "d_t_n": "t",
    "l_r": "r",
    REST: "sil",
}


def vowel(dur: float, sr: int, f1: float, f2: float, f0: float, amp: float) -> np.ndarray:
    t = np.arange(int(dur * sr)) / sr
    y = (
        0.5 * np.sin(2 * np.pi * f1 * t)
        + 0.5 * np.sin(2 * np.pi * f2 * t)
        + 0.15 * np.sin(2 * np.pi * f0 * t)
        + 0.08 * np.sin(2 * np.pi * 2 * f0 * t)
    )
    y *= np.hanning(len(y))
    y /= np.abs(y).max() + 1e-9
    return (y * amp).astype(np.float32)


def band_noise(dur: float, sr: int, lo: float, hi: float, amp: float, rng) -> np.ndarray:
    n = int(dur * sr)
    x = rng.standard_normal(n)
    spec = np.fft.rfft(x)
    freqs = np.fft.rfftfreq(n, 1.0 / sr)
    spec *= (freqs >= lo) & (freqs <= hi)
    x = np.fft.irfft(spec, n)
    x /= np.abs(x).max() + 1e-9
    return (x * amp).astype(np.float32)


def silence(dur: float, sr: int) -> np.ndarray:
    return np.zeros(int(dur * sr), dtype=np.float32)


def render_segment(viseme: str, dur: float, sr: int, rng) -> np.ndarray:
    def jitter(v: float) -> float:
        return v * (0.9 + 0.2 * rng.random())

    if viseme == "aa_ah":
        # wide jaw drop: high F1, mid F2
        return vowel(dur, sr, jitter(750), jitter(1200), jitter(120), 0.25)
    if viseme == "ee_ih":
        # lateral grin: low F1, very high F2
        return vowel(dur, sr, jitter(300), jitter(2300), jitter(150), 0.25)
    if viseme == "oh_ou":
        # circular O: mid F1, low-mid F2
        return vowel(dur, sr, jitter(500), jitter(850), jitter(120), 0.25)
    if viseme == "oo_w":
        # pursed tunnel: lowest formants overall
        return vowel(dur, sr, jitter(300), jitter(750), jitter(110), 0.25)
    if viseme == "mbp":
        # short low-frequency burst + closure
        burst = band_noise(dur * 0.4, sr, 100, 1500, 0.4, rng)
        return np.concatenate([burst, silence(dur * 0.6, sr)])
    if viseme == "fv":
        # voiced labiodental: low voicing + high-band friction
        n = int(dur * sr)
        t = np.arange(n) / sr
        voice = 0.3 * np.sin(2 * np.pi * jitter(120) * t)
        noise = band_noise(dur, sr, 3000, 8000, 0.2, rng)
        y = (voice + noise).astype(np.float32)
        y /= np.abs(y).max() + 1e-9
        return (y * 0.3).astype(np.float32)
    if viseme == "s_z":
        # sharp high-frequency sibilance
        return band_noise(dur, sr, 4000, 9000, 0.35, rng)
    if viseme == "d_t_n":
        # stop burst: broadband click + brief silence
        burst = band_noise(dur * 0.35, sr, 1500, 6000, 0.45, rng)
        return np.concatenate([burst, silence(dur * 0.65, sr)])
    if viseme == "l_r":
        # liquid: F3 dip approximated by a slow amplitude/f2 wobble
        n = int(dur * sr)
        t = np.arange(n) / sr
        f2 = 1100 + 400 * (0.5 + 0.5 * np.sin(2 * np.pi * 6 * t))
        y = (
            0.5 * np.sin(2 * np.pi * jitter(400) * t)
            + 0.5 * np.sin(2 * np.pi * f2 * t)
        )
        y *= np.hanning(len(y))
        y /= np.abs(y).max() + 1e-9
        return (y * 0.25).astype(np.float32)
    # rest
    return silence(dur, sr)


def render_utterance(sr: int, rng) -> tuple[np.ndarray, list]:
    n_segments = int(rng.integers(6, 18))
    parts: list[np.ndarray] = []
    align: list = []
    t = 0.0
    for _ in range(n_segments):
        # ~20% silence, else a random viseme (all visemes roughly equal).
        viseme = REST if rng.random() < 0.2 else VISEMES[int(rng.integers(0, len(VISEMES)))]
        dur = float(rng.uniform(0.05, 0.25))
        seg = render_segment(viseme, dur, sr, rng)
        parts.append(seg)
        align.append([PHONE_FOR_VISEME[viseme], t, t + dur])
        t += dur
    return np.concatenate(parts), align


def write_wav(path: str, samples: np.ndarray, sr: int) -> None:
    pcm = np.clip(samples, -1.0, 1.0)
    pcm16 = (pcm * 32767).astype(np.int16)
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(sr)
        w.writeframes(pcm16.tobytes())


def main() -> int:
    p = argparse.ArgumentParser(description="Generate synthetic viseme training data.")
    p.add_argument("--out-dir", default="data/synthetic")
    p.add_argument("--count", type=int, default=200, help="utterances to generate")
    p.add_argument("--sample-rate", type=int, default=44100)
    p.add_argument("--seed", type=int, default=0)
    args = p.parse_args()

    rng = np.random.default_rng(args.seed)
    os.makedirs(args.out_dir, exist_ok=True)
    manifest_path = os.path.join(args.out_dir, "manifest.jsonl")

    with open(manifest_path, "w", encoding="utf-8") as mf:
        for i in range(args.count):
            samples, align = render_utterance(args.sample_rate, rng)
            wav_name = f"utt_{i:04d}.wav"
            write_wav(os.path.join(args.out_dir, wav_name), samples, args.sample_rate)
            mf.write(json.dumps({"audio": wav_name, "align": align}) + "\n")

    print(f"wrote {args.count} utterances to {args.out_dir}/ and {manifest_path}")
    print(f"train with:  python train.py --manifest {manifest_path} --out viseme.onnx")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
