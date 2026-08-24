"""Turn previous stream recordings into a force-alignable corpus.

Previous stream videos are the cheapest large source of *your own voice*.
This tool:

1. extracts the audio track with ``ffmpeg`` (16 kHz mono wav),
2. chunks it on silence (a simple energy VAD — no dependencies beyond numpy),
3. transcribes each chunk with ``faster-whisper`` (local, GPU optional),
4. writes ``<out>/<stem>_<NNNN>.wav`` (44.1 kHz mono, matching the training
   feature rate) + ``.txt`` pairs ready for ``force_align.py``.

Usage (in the training venv):

    pip install faster-whisper
    python training/stream_to_corpus.py ~/Videos/streams/*.mkv --out data/stream

    # then, as usual:
    python training/force_align.py data/stream --out data/stream_manifest.jsonl
    python training/train.py --manifest data/stream_manifest.jsonl \\
        --epochs 100 --classes 10 --balance --augment --margin-ms 20 \\
        --out viseme.onnx

Requires: ffmpeg on PATH, faster-whisper installed.

Notes:
- Chunks with no recognised speech are dropped; very short chunks (< 0.8 s)
  are merged into neighbours when possible, else dropped — Wav2Vec2 force
  alignment needs a few seconds of context to be reliable.
- Whisper's transcription is punctuated/cased; it is normalised to plain
  lowercase words, which is what ``force_align.py`` expects.
- Everything runs locally; nothing is uploaded.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import wave

import numpy as np

# Rusty-Tuber's training feature rate (see training/README.md).
TARGET_SR = 44100
# faster-whisper decodes at 16 kHz; we re-encode the chunk to 44.1 kHz on write.
WHISPER_SR = 16000


def sh(cmd: list[str]) -> subprocess.CompletedProcess:
    return subprocess.run(cmd, capture_output=True, text=True)


def check_ffmpeg() -> None:
    if sh(["ffmpeg", "-version"]).returncode != 0:
        sys.exit("ffmpeg not found on PATH — install it (apt install ffmpeg)")


def extract_audio(video: str, tmp_dir: str) -> str:
    """Extract mono 16 kHz PCM from any container ffmpeg can read."""
    out = os.path.join(tmp_dir, os.path.splitext(os.path.basename(video))[0] + ".wav")
    r = sh(
        [
            "ffmpeg", "-y", "-i", video,
            "-vn", "-ac", "1", "-ar", str(WHISPER_SR),
            "-f", "wav", out,
        ]
    )
    if r.returncode != 0 or not os.path.exists(out):
        print(f"  SKIP {video}: ffmpeg failed\n{r.stderr[-400:]}")
        return ""
    return out


def read_wav(path: str) -> tuple[np.ndarray, int]:
    with wave.open(path, "rb") as w:
        sr = w.getframerate()
        n = w.getnframes()
        raw = w.readframes(n)
    return (
        np.frombuffer(raw, dtype=np.int16).astype(np.float32) / 32768.0, sr
    )


def write_wav(path: str, samples: np.ndarray, sr: int) -> None:
    pcm = np.clip(samples, -1.0, 1.0)
    with wave.open(path, "wb") as w:
        w.setnchannels(1)
        w.setsampwidth(2)
        w.setframerate(sr)
        w.writeframes((pcm * 32767).astype(np.int16).tobytes())


def resample_linear(x: np.ndarray, sr: int, target: int) -> np.ndarray:
    if sr == target:
        return x
    n = int(round(len(x) * target / sr))
    return np.interp(
        np.linspace(0.0, len(x) - 1.0, n), np.arange(len(x)), x
    ).astype(np.float32)


def vad_chunks(
    x: np.ndarray,
    sr: int,
    frame_ms: float = 30,
    hangover_s: float = 0.35,
    min_speech_s: float = 1.5,
    max_chunk_s: float = 25.0,
    energy_db: float = 32.0,
) -> list[tuple[int, int]]:
    """Energy VAD → [start, end) sample ranges of speech regions, merged and
    clamped into chunks suitable for transcription/alignment."""
    frame = max(1, int(sr * frame_ms / 1000))
    n_frames = len(x) // frame
    if n_frames == 0:
        return []
    rms = np.sqrt(
        np.mean(
            np.square(x[: n_frames * frame].reshape(n_frames, frame)), axis=1
        )
    )
    db = 20 * np.log10(rms + 1e-9)
    threshold = np.percentile(db, 15) + energy_db  # above noise floor
    voiced = db > threshold

    # Hangover: keep `hangover_s` of context on both sides of voiced frames.
    pad = int(hangover_s * 1000 / frame_ms)
    keep = np.copy(voiced)
    for i in np.where(voiced)[0]:
        keep[max(0, i - pad) : i + pad + 1] = True

    # Runs of kept frames → chunks.
    chunks: list[tuple[int, int]] = []
    start = None
    for i, k in enumerate(keep):
        if k and start is None:
            start = i
        elif not k and start is not None:
            chunks.append((start * frame, i * frame))
            start = None
    if start is not None:
        chunks.append((start * frame, len(x)))

    # Merge short gaps; split overlong chunks; drop the too-short.
    min_len = int(min_speech_s * sr)
    max_len = int(max_chunk_s * sr)
    merged: list[tuple[int, int]] = []
    for s, e in chunks:
        if merged and (s - merged[-1][1]) < min_len:
            merged[-1] = (merged[-1][0], e)
        else:
            merged.append((s, e))
    out: list[tuple[int, int]] = []
    for s, e in merged:
        if e - s < min_len:
            continue
        while e - s > max_len:
            out.append((s, s + max_len))
            s += max_len
        out.append((s, e))
    return out


def normalise_text(text: str) -> str:
    text = text.lower()
    text = re.sub(r"[^a-z'\s]", " ", text)
    return " ".join(text.split())


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("videos", nargs="+", help="stream recording files")
    p.add_argument("--out", default="data/stream", help="output corpus dir")
    p.add_argument(
        "--model", default="small.en",
        help="faster-whisper model (tiny.en … large-v3; small.en is a good "
             "speed/accuracy balance for clean stream audio)",
    )
    p.add_argument(
        "--device", default="auto",
        help="auto | cuda | cpu (faster-whisper device)",
    )
    p.add_argument("--min-chunk-s", type=float, default=1.5)
    args = p.parse_args()

    check_ffmpeg()
    try:
        from faster_whisper import WhisperModel
    except ImportError:
        sys.exit("faster-whisper not installed — pip install faster-whisper")

    os.makedirs(args.out, exist_ok=True)
    tmp = os.path.join(args.out, "_tmp")
    os.makedirs(tmp, exist_ok=True)

    print(f"loading whisper model {args.model!r} on {args.device}…")
    model = WhisperModel(args.model, device=args.device, compute_type="auto")

    total_kept = 0
    for video in args.videos:
        print(f"\n== {os.path.basename(video)}")
        wav16 = extract_audio(video, tmp)
        if not wav16:
            continue
        x, sr = read_wav(wav16)
        chunks = vad_chunks(x, sr, min_speech_s=args.min_chunk_s)
        print(f"  {len(chunks)} speech chunks "
              f"({sum(e - s for s, e in chunks) / sr:.0f}s speech)")
        stem = os.path.splitext(os.path.basename(video))[0]
        kept = 0
        for i, (s, e) in enumerate(chunks):
            seg = x[s:e]
            segments, _info = model.transcribe(seg, vad_filter=False, beam_size=1)
            text = normalise_text(
                " ".join(seg_.text for seg_ in segments)
            )
            if len(text.split()) < 3:
                continue  # not enough words to align
            base = os.path.join(args.out, f"{stem}_{i:04d}")
            write_wav(base + ".wav", resample_linear(seg, sr, TARGET_SR), TARGET_SR)
            with open(base + ".txt", "w", encoding="utf-8") as f:
                f.write(text + "\n")
            kept += 1
        total_kept += kept
        print(f"  kept {kept} transcribed chunks")

    print(f"\nwrote {total_kept} wav+txt pairs to {args.out}/")
    print(
        "next:\n"
        f"  python training/force_align.py {args.out} "
        f"--out {args.out}_manifest.jsonl\n"
        f"  python training/train.py --manifest {args.out}_manifest.jsonl "
        f"--epochs 100 --classes 10 --balance --augment --margin-ms 20 "
        f"--out viseme.onnx"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
