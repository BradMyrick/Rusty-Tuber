"""Convert the TIMIT corpus to a Rusty-Tuber training manifest.

TIMIT's standard layout is::

    TIMIT/
    ├── TRAIN/DR*/<speaker>/*.WAV  *.PHN  *.WRD  *.TXT
    └── TEST /DR*/<speaker>/*.WAV  *.PHN  ...

Each ``.PHN`` line is ``start end phone`` with sample offsets at 16 kHz (the
native TIMIT rate). The ``.WAV`` files are actually NIST SPHERE files (a 1024-byte
header), which ``soundfile`` reads transparently. By default the ``SA1``/``SA2``
dialect-calibration sentences are *excluded* (they are identical text across
speakers and would bias the model); pass ``--include-sa`` to keep them.

Usage::

    python timit_to_manifest.py /path/to/TIMIT --out data/timit/manifest.jsonl

The output is JSONL, one utterance per line::

    {"audio": "/abs/path/DR1/FCJF0/SI1027.WAV",
     "align": [["h#", 0.0, 0.14], ["sh", 0.14, 0.22], ...]}

``align`` is ``[phone, start_sec, end_sec]`` triples in seconds.
"""

from __future__ import annotations

import argparse
import json
import os

from phonemes import PHONE_TO_VISEME


def read_phn(path: str, rate: int) -> list[list]:
    """Read a ``.PHN`` file into ``[phone, start_sec, end_sec]`` triples."""
    out = []
    with open(path, "r", encoding="ascii", errors="replace") as f:
        for line in f:
            parts = line.split()
            if len(parts) != 3:
                continue
            start, end, phone = int(parts[0]), int(parts[1]), parts[2]
            out.append([phone, start / rate, end / rate])
    return out


def walk_timit(root: str, splits: list[str]) -> list[tuple[str, str]]:
    """Return ``(wav_path, phn_path)`` pairs under the requested splits."""
    pairs = []
    for split in splits:
        split_dir = os.path.join(root, split)
        if not os.path.isdir(split_dir):
            continue
        for dr in sorted(os.listdir(split_dir)):
            dr_dir = os.path.join(split_dir, dr)
            if not os.path.isdir(dr_dir):
                continue
            for spk in sorted(os.listdir(dr_dir)):
                spk_dir = os.path.join(dr_dir, spk)
                if not os.path.isdir(spk_dir):
                    continue
                for name in sorted(os.listdir(spk_dir)):
                    if not name.lower().endswith(".phn"):
                        continue
                    stem = name[:-4]
                    wav = os.path.join(spk_dir, stem + ".WAV")
                    wav_lc = os.path.join(spk_dir, stem + ".wav")
                    if os.path.exists(wav):
                        pairs.append((wav, os.path.join(spk_dir, name)))
                    elif os.path.exists(wav_lc):
                        pairs.append((wav_lc, os.path.join(spk_dir, name)))
    return pairs


def main() -> int:
    p = argparse.ArgumentParser(description="Convert TIMIT to a training manifest.")
    p.add_argument("timit", help="path to the TIMIT root (contains TRAIN/ TEST/)")
    p.add_argument("--out", default="manifest.jsonl")
    p.add_argument("--splits", nargs="+", default=["TRAIN", "TEST"])
    p.add_argument("--rate", type=int, default=16000, help=".PHN sample offsets per second")
    p.add_argument("--include-sa", action="store_true", help="keep SA1/SA2 sentences")
    p.add_argument("--limit", type=int, default=0, help="cap utterances (0 = all)")
    args = p.parse_args()

    pairs = walk_timit(args.timit, args.splits)
    print(f"found {len(pairs)} utterances")

    unknown = set()
    kept = 0
    with open(args.out, "w", encoding="utf-8") as out:
        for wav, phn in pairs:
            base = os.path.basename(phn)
            if not args.include_sa and base[:2].upper() in ("SA",):
                continue
            align = read_phn(phn, args.rate)
            if not align:
                continue
            for phone, _, _ in align:
                if phone not in PHONE_TO_VISEME:
                    unknown.add(phone)
            out.write(json.dumps(
                {"audio": os.path.abspath(wav), "align": align}
            ) + "\n")
            kept += 1
            if args.limit and kept >= args.limit:
                break

    print(f"wrote {kept} utterances to {args.out}")
    if unknown:
        print(f"WARNING: {len(unknown)} unmapped phones "
              f"(mapped to the neutral 'aa_ah' viseme, NOT rest): "
              f"{sorted(unknown)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
