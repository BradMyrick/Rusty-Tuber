"""Dataset: audio + phone alignment → (log-mel windows, viseme labels).

Input is a JSONL manifest, one JSON object per line:

    {"audio": "path/to/utt.wav",
     "align": [["p", 0.00, 0.12], ["aa", 0.12, 0.31], ...]}

where ``align`` is a list of ``[phone, start_sec, end_sec]`` triples covering the
utterance. Frames are labelled by the phone whose interval contains the frame's
centre time, then mapped to a viseme class via ``phonemes.py``. Windows are
*causal*: a window is the last ``context`` frames ending at the labelled frame,
matching inference in ``src/viseme.rs``.
"""

from __future__ import annotations

import json
import os
from dataclasses import dataclass

import numpy as np

from features import log_mel
from phonemes import SILENCE_PHONES, phone_to_viseme, viseme_to_index


def resolve_audio(path: str, manifest_dir: str) -> str:
    """Resolve a manifest audio path.

    Absolute paths and paths that exist relative to the CWD are used as-is
    (the behaviour of every real-data producer, which writes absolute paths).
    Otherwise the path is resolved relative to the manifest's directory — so
    generators that write bare filenames next to the manifest (e.g.
    ``make_synthetic.py``) work no matter where you invoke training from.
    """
    if os.path.isabs(path) or os.path.exists(path):
        return path
    candidate = os.path.join(manifest_dir, path)
    if os.path.exists(candidate):
        return candidate
    return path  # not found anywhere: let load_audio raise the real error


def load_audio(path: str, target_sr: int) -> np.ndarray:
    """Load an audio file as mono float32, resampled to ``target_sr``."""
    try:
        import soundfile as sf

        data, sr = sf.read(path, dtype="float32", always_2d=True)
    except ImportError:
        raise ImportError("install `soundfile` (pip install soundfile)")
    mono = data.mean(axis=1).astype(np.float32)
    if sr != target_sr:
        mono = resample(mono, sr, target_sr)
    return mono


def resample(x: np.ndarray, sr: int, target_sr: int) -> np.ndarray:
    """Linear-interpolation resample (fine for speech; use sox for best quality)."""
    n = int(round(len(x) * target_sr / sr))
    return np.interp(
        np.linspace(0.0, len(x) - 1.0, n), np.arange(len(x)), x
    ).astype(np.float32)


def speed_perturb(
    samples: np.ndarray, align: list, speed: float
) -> tuple[np.ndarray, list]:
    """Time-scale `samples` by `speed` (>1 = faster) and rescale the align
    timestamps to match (a phone spanning [s, e] seconds now spans
    [s/speed, e/speed])."""
    n = int(round(len(samples) / speed))
    xs = np.linspace(0.0, len(samples) - 1.0, n)
    out = np.interp(xs, np.arange(len(samples)), samples).astype(np.float32)
    return out, [[ph, s / speed, e / speed] for ph, s, e in align]


def phone_at(align: list, t: float, margin_s: float = 0.0):
    """Phone whose interval contains ``t``, or ``None`` if ``t`` is within
    ``margin_s`` of the interval's edges (ambiguous boundary frame). Silence
    segments are exempt — their boundaries come from word-level CTC timings,
    not the evenly-spread within-word approximation."""
    for phone, start, end in align:
        if start <= t < end:
            if (
                margin_s > 0.0
                and phone not in SILENCE_PHONES
                and (t - start < margin_s or end - t < margin_s)
            ):
                return None
            return phone
    return align[-1][0]


@dataclass
class DatasetConfig:
    sample_rate: int = 44100
    window_ms: float = 25.0
    hop_ms: float = 10.0
    n_mels: int = 40
    context: int = 16
    classes: int = 10
    max_utterances: int = 0  # 0 = all
    # Speed-perturbation factors (e.g. (0.9, 1.1)) — each utterance is also
    # included time-scaled by each factor, with align timestamps scaled to
    # match. Cheap 3x data for tiny corpora.
    augment_speeds: tuple = ()
    # Drop training frames whose centre time lies within this many ms of a
    # phone-segment boundary. Force-aligned within-word phoneme timing is an
    # even split, so boundary frames are mislabelled noise; training on the
    # segment cores only improves the decision the model actually needs to
    # make live. 0 keeps all frames.
    boundary_margin_ms: float = 0.0


def load_manifest(path: str) -> list:
    items = []
    with open(path, "r", encoding="utf-8") as f:
        for line in f:
            line = line.strip()
            if line:
                items.append(json.loads(line))
    return items


def build_dataset(
    manifest_path: str, cfg: DatasetConfig
) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    """Precompute (windows, labels, utterance-ids) numpy arrays.

    Returns ``X`` of shape ``(N, context, n_mels)``, ``y`` of shape ``(N,)``,
    and ``utt`` of shape ``(N,)`` — the index of the utterance each window came
    from. Use it to split train/val *by utterance* in train.py: adjacent
    windows overlap by ~everything, so a random window-level split leaks.
    This materialises everything in RAM — for large corpora start with
    ``max_utterances`` and grow from there.
    """
    xs: list[np.ndarray] = []
    ys: list[int] = []
    utt_ids: list[int] = []

    manifest_dir = os.path.dirname(os.path.abspath(manifest_path))
    for uid, item in enumerate(load_manifest(manifest_path)):
        if cfg.max_utterances and uid >= cfg.max_utterances:
            break
        audio = load_audio(
            resolve_audio(item["audio"], manifest_dir), cfg.sample_rate
        )
        variants = [(audio, item["align"])]
        for s in cfg.augment_speeds:
            variants.append(speed_perturb(audio, item["align"], s))

        for var_audio, var_align in variants:
            frames, times = log_mel(
                var_audio,
                cfg.sample_rate,
                cfg.n_mels,
                cfg.window_ms,
                cfg.hop_ms,
            )
            if frames.shape[0] < cfg.context:
                continue

            margin_s = cfg.boundary_margin_ms / 1000.0
            labels = []
            for t in times:
                phone = phone_at(var_align, t, margin_s)
                if phone is None:  # boundary-margin frame dropped
                    labels.append(None)
                else:
                    labels.append(
                        viseme_to_index(phone_to_viseme(phone), cfg.classes)
                    )

            for i in range(cfg.context - 1, frames.shape[0]):
                y = labels[i]
                if y is None:  # boundary-margin or rest frame dropped
                    continue
                xs.append(frames[i - cfg.context + 1 : i + 1])
                ys.append(y)
                utt_ids.append(uid)

    if not xs:
        raise ValueError("no training samples produced (check manifest/audio)")
    X = np.stack(xs)
    y = np.asarray(ys, dtype=np.int64)
    utt = np.asarray(utt_ids, dtype=np.int64)
    return X, y, utt
