"""Prepare a folder of (wav, txt) reading pairs for forced alignment.

Your recordings are sentences with a matching transcript in a ``.txt``, but
training needs *frame-level* viseme labels. Force alignment (Montreal Forced
Aligner) produces phone timings from those transcripts; this script just turns
the folder into the layout MFA expects: one ``.wav`` + one ``.lab`` per
utterance (``.lab`` = the transcript text, lowercased, punctuation stripped).

Usage::

    python prepare_recordings.py ~/Music/readings --out data/recordings

Then run MFA on the corpus (on the machine with the aligner installed), convert
with ``mfa_to_manifest.py``, and train.
"""

from __future__ import annotations

import argparse
import os
import re
import shutil

_AUDIO_EXTS = {".wav", ".flac", ".mp3"}


def to_lab(text: str) -> str:
    text = text.lower()
    text = re.sub(r"[^a-z'\s]", " ", text)
    return " ".join(text.split())


def main() -> int:
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("src", help="folder containing .wav + .txt pairs")
    p.add_argument("--out", default="data/recordings")
    args = p.parse_args()

    os.makedirs(args.out, exist_ok=True)
    seen = 0
    for name in sorted(os.listdir(args.src)):
        stem, ext = os.path.splitext(name)
        if ext.lower() not in _AUDIO_EXTS:
            continue
        txt = os.path.join(args.src, stem + ".txt")
        if not os.path.exists(txt):
            print(f"skip {name}: no matching .txt")
            continue
        with open(txt, encoding="utf-8") as f:
            lab = to_lab(f.read())
        shutil.copy2(os.path.join(args.src, name), os.path.join(args.out, name))
        with open(os.path.join(args.out, stem + ".lab"), "w", encoding="utf-8") as f:
            f.write(lab + "\n")
        seen += 1
        print(f"  {stem}.wav + .lab  ->  {lab!r}")

    print(f"prepared {seen} utterances in {args.out}/")
    print("next: run MFA align on this corpus, then mfa_to_manifest.py")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
