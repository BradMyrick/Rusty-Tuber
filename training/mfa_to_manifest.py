"""Convert Montreal Forced Aligner output to a Rusty-Tuber training manifest.

MFA writes one ``.TextGrid`` per audio file, with a phone interval tier (named
``phones`` by default) labelled in ARPAbet. This script walks a directory, pairs
each ``.TextGrid`` with its audio, parses the phone tier, normalises ARPAbet
labels to the TIMIT-style phone set ``phonemes.py`` understands, and emits the
JSONL manifest.

Usage::

    python mfa_to_manifest.py /path/to/mfa_output --out data/manifest.jsonl

Options ``--audio-ext`` (default ``wav``) and ``--tier`` (default ``phones``)
let you match your MFA layout. Stress digits are stripped (``AA1`` -> ``aa``),
and ``SIL``/``SP``/``SPN``/empty intervals are mapped to the ``sil`` phone.
"""

from __future__ import annotations

import argparse
import json
import os
import re

# ARPAbet tokens that mean "no speech".
_SILENCE = {"sil", "sp", "spn", ""}


def normalize_phone(text: str) -> str:
    """Normalise an ARPAbet/MFA phone label to a TIMIT-style lowercase phone."""
    t = text.strip().upper()
    if t in _SILENCE:
        return "sil"
    # strip stress digits (AA0 / AA1 / AA2) and any non-alpha suffix
    t = re.sub(r"[0-9]+$", "", t)
    return t.lower()


def parse_textgrid(path: str, tier: str) -> list[list]:
    """Parse one IntervalTier named ``tier`` into ``[text, xmin, xmax]`` triples."""
    with open(path, "r", encoding="utf-8", errors="replace") as f:
        text = f.read()

    # Locate the tier by name.
    tier_re = re.compile(
        r'item \[\d+\]:.*?name = "([^"]+)".*?intervals: size = (\d+)',
        re.DOTALL,
    )
    interval_re = re.compile(
        r'intervals \[\d+\]:\s*xmin = ([\d.]+)\s*xmax = ([\d.]+)\s*text = "(.*?)"',
        re.DOTALL,
    )

    intervals = []
    for m in tier_re.finditer(text):
        name = m.group(1)
        size = int(m.group(2))
        if name.lower() != tier.lower():
            continue
        # The intervals immediately follow this tier's "intervals: size" line.
        block = text[m.end():]
        for im in interval_re.finditer(block):
            intervals.append([im.group(3), float(im.group(1)), float(im.group(2))])
            if len(intervals) >= size:
                return intervals
    return intervals


def main() -> int:
    p = argparse.ArgumentParser(description="Convert MFA output to a training manifest.")
    p.add_argument("root", help="directory containing .TextGrid files")
    p.add_argument("--out", default="manifest.jsonl")
    p.add_argument("--tier", default="phones", help="phone interval tier name")
    p.add_argument("--audio-ext", nargs="+", default=["wav", "flac"])
    p.add_argument("--limit", type=int, default=0)
    args = p.parse_args()

    exts = {e.lower().lstrip(".") for e in args.audio_ext}
    textgrids = []
    for dirpath, _dirs, files in os.walk(args.root):
        for name in sorted(files):
            if name.lower().endswith(".textgrid"):
                textgrids.append(os.path.join(dirpath, name))

    print(f"found {len(textgrids)} TextGrid files")

    kept = 0
    with open(args.out, "w", encoding="utf-8") as out:
        for tg in textgrids:
            intervals = parse_textgrid(tg, args.tier)
            if not intervals:
                continue
            stem = tg[:-len(".TextGrid")] if tg.endswith(".TextGrid") else tg[:-len(".textgrid")]
            audio = None
            for ext in exts:
                for cand in (f"{stem}.{ext}", f"{stem}.{ext.upper()}"):
                    if os.path.exists(cand):
                        audio = cand
                        break
                if audio:
                    break
            if not audio:
                continue
            align = [
                [normalize_phone(t), xmin, xmax]
                for t, xmin, xmax in intervals
            ]
            # Merge adjacent intervals with the same phone (MFA can split them).
            merged = []
            for phone, xmin, xmax in align:
                if merged and merged[-1][0] == phone:
                    merged[-1][2] = xmax
                else:
                    merged.append([phone, xmin, xmax])
            out.write(json.dumps({"audio": os.path.abspath(audio), "align": merged}) + "\n")
            kept += 1
            if args.limit and kept >= args.limit:
                break

    print(f"wrote {kept} utterances to {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
