"""Force-align a (wav + transcript) corpus and emit a training manifest.

Uses torchaudio's Wav2Vec2-base (character-level, CTC) to force-align the known
transcript to the audio, producing word timings. Each word is then expanded to
phonemes with `g2p_en` (ARPAbet) and its phonemes are spread evenly across the
word's time span, giving the frame-level phone labels the viseme classifier
needs. Output is the same ``manifest.jsonl`` that ``dataset.py`` / ``train.py``
consume.

Usage (in the venv with torch/torchaudio installed):

    python training/force_align.py data/recordings --out data/manifest.jsonl

The corpus dir holds one ``.wav`` + one ``.lab`` (or ``.txt``) per utterance.
Silence segments (``sil``) are labelled as the ``rest`` class; train with
``--classes 10`` to keep them, or ``--classes 9`` to drop silence frames
(``dataset.py`` then skips them and Rusty-Tuber's RMS silence gate handles
quiet).

Requires:  torch, torchaudio, g2p-en  (``pip install g2p-en``)
"""

from __future__ import annotations

import argparse
import json
import os
import re

import soundfile as sf
import torch
import torchaudio

from phonemes import PHONE_TO_VISEME

_AUDIO_EXTS = {".wav", ".flac", ".mp3"}


def load_transcript(path: str) -> str:
    with open(path, encoding="utf-8") as f:
        return f.read().strip().lower()


def clean_and_tokenize(text: str, dictionary: dict[str, int]) -> tuple[str, list[int]]:
    """Normalise a transcript to Wav2Vec2-base's vocabulary and return both the
    cleaned string (with ``|`` word separators) and its CTC token indices."""
    text = text.upper()
    text = re.sub(r"[^A-Z' ]", " ", text)
    words = text.split()
    cleaned = "|" + "|".join(words) + "|"
    tokens = [dictionary[c] for c in cleaned if c in dictionary]
    return cleaned, tokens


def get_trellis(emission, tokens, blank_id=0):
    num_frame = emission.size(0)
    num_tokens = len(tokens)
    trellis = torch.zeros((num_frame, num_tokens))
    trellis[1:, 0] = torch.cumsum(emission[1:, blank_id], 0)
    trellis[0, 1:] = -float("inf")
    trellis[-num_tokens + 1:, 0] = float("inf")
    for t in range(num_frame - 1):
        trellis[t + 1, 1:] = torch.maximum(
            trellis[t, 1:] + emission[t, blank_id],
            trellis[t, :-1] + emission[t, tokens[1:]],
        )
    return trellis


def backtrack(trellis, emission, tokens, blank_id=0):
    t, j = trellis.size(0) - 1, trellis.size(1) - 1
    path = []
    while j > 0:
        assert t > 0
        p_stay = emission[t - 1, blank_id]
        p_change = emission[t - 1, tokens[j]]
        stayed = trellis[t - 1, j] + p_stay
        changed = trellis[t - 1, j - 1] + p_change
        t -= 1
        if changed > stayed:
            j -= 1
        path.append((j, t))
    while t > 0:
        t -= 1
        path.append((j, t))
    return path[::-1]


def merge_repeats(path, transcript):
    """Merge consecutive equal tokens into ``(char, start_frame, end_frame)``."""
    segments = []
    i1, i2 = 0, 0
    while i1 < len(path):
        while i2 < len(path) and path[i1][0] == path[i2][0]:
            i2 += 1
        segments.append(
            (transcript[path[i1][0]], path[i1][1], path[i2 - 1][1] + 1)
        )
        i1 = i2
    return segments


def merge_words(segments, separator="|"):
    """Merge char segments into ``(word, start_frame, end_frame)``."""
    words = []
    i1, i2 = 0, 0
    while i1 < len(segments):
        if i2 >= len(segments) or segments[i2][0] == separator:
            if i1 != i2:
                label = "".join(segments[k][0] for k in range(i1, i2))
                words.append((label, segments[i1][1], segments[i2 - 1][2]))
            i1 = i2 + 1
            i2 = i1
        else:
            i2 += 1
    return words


def word_to_phones(word: str, g2p) -> list[str]:
    """ARPAbet phones for a word, normalised to TIMIT-style lowercase (e.g.
    ``pete`` -> ``['p', 'iy', 't']``)."""
    phones = g2p(word) or []
    out = []
    for p in phones:
        p = re.sub(r"[0-9]+$", "", p.strip()).lower()
        if p and p not in {" ", "."}:
            out.append(p)
    return out


def align_file(
    model, dictionary, bundle, g2p, wav_path: str, text: str
) -> list[list]:
    data, sr = sf.read(wav_path, dtype="float32", always_2d=True)
    waveform = torch.tensor(data.mean(axis=1)).unsqueeze(0)  # (1, samples)
    if sr != bundle.sample_rate:
        waveform = torchaudio.functional.resample(
            waveform, sr, bundle.sample_rate
        )

    with torch.inference_mode():
        emission, _ = model(waveform)
    emission = torch.log_softmax(emission[0], dim=-1)

    cleaned, tokens = clean_and_tokenize(text, dictionary)
    if not tokens:
        return []

    trellis = get_trellis(emission, tokens)
    path = backtrack(trellis, emission, tokens)
    segments = merge_repeats(path, cleaned)
    words = merge_words(segments)

    # Frame -> second conversion (robust to the model's stride).
    ratio = waveform.size(1) / emission.size(0) / bundle.sample_rate

    align: list[list] = []
    t_cursor = 0.0
    for label, start_frame, end_frame in words:
        w_start = start_frame * ratio
        w_end = end_frame * ratio
        if w_start > t_cursor:
            align.append(["sil", t_cursor, w_start])
        phones = word_to_phones(label.lower(), g2p) or ["uh"]
        span = w_end - w_start
        for i, phone in enumerate(phones):
            s = w_start + span * i / len(phones)
            e = w_start + span * (i + 1) / len(phones)
            align.append([phone, s, e])
        t_cursor = w_end

    return align


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("corpus", help="dir of .wav + .lab/.txt pairs")
    p.add_argument("--out", default="data/manifest.jsonl")
    p.add_argument("--classes", type=int, default=10, choices=[9, 10])
    args = p.parse_args()

    from g2p_en import G2p

    g2p = G2p()
    bundle = torchaudio.pipelines.WAV2VEC2_ASR_BASE_960H
    model = bundle.get_model()
    model.eval()
    labels = bundle.get_labels()
    dictionary = {c: i for i, c in enumerate(labels)}

    pairs = []
    for name in sorted(os.listdir(args.corpus)):
        stem, ext = os.path.splitext(name)
        if ext.lower() not in _AUDIO_EXTS:
            continue
        for text_ext in (".lab", ".txt"):
            tp = os.path.join(args.corpus, stem + text_ext)
            if os.path.exists(tp):
                pairs.append((os.path.join(args.corpus, name), tp))
                break

    with open(args.out, "w", encoding="utf-8") as out:
        for wav, txt in pairs:
            text = load_transcript(txt)
            align = align_file(model, dictionary, bundle, g2p, wav, text)
            if not align:
                print(f"  SKIP {os.path.basename(wav)} (no alignment)")
                continue
            for phone, _, _ in align:
                if phone != "sil" and phone not in PHONE_TO_VISEME:
                    print(f"  WARN {os.path.basename(wav)}: unknown phone {phone!r}")
            out.write(
                json.dumps({"audio": os.path.abspath(wav), "align": align}) + "\n"
            )
            n_phones = sum(1 for ph, _, _ in align if ph != "sil")
            print(f"  {os.path.basename(wav)}: {len(align)} segments, {n_phones} phones")

    print(f"\nwrote {args.out}")
    print(
        f"train with:  python training/train.py --manifest {args.out} "
        f"--classes {args.classes} --out viseme.onnx"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
