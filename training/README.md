# Training the viseme classifier

Trains the tiny CNN that drives the "baldie" viseme mouth (9 shapes:
aa_ah, ee_ih, oh_ou, oo_w, mbp, fv, s_z, d_t_n, l_r — see `phonemes.py`), and exports it to an
ONNX file matching Rusty-Tuber's contract (input `mel` `[1, context, n_mels]`,
output `logits` `[1, classes]`). Run this on your GPU box (`kodr@server`, the
3070 Ti); the trained `.onnx` is then copied back to the machine running
Rusty-Tuber, which runs it **on CPU** at inference time.

## Layout

```
training/
├── features.py        log-mel extraction, mirrors src/viseme.rs exactly
├── phonemes.py        phone → viseme class mapping (TIMIT phones)
├── dataset.py         manifest + audio → (causal windows, labels)
├── model.py           VisemeNet (small CNN)
├── train.py           training loop + best-val export + ONNX export
├── loo_eval.py        leave-one-recording-out cross-validation
├── make_synthetic.py  smoke-test data generator (no real speech)
├── force_align.py     Wav2Vec2 CTC force-alignment (wav + transcript)
├── stream_to_corpus.py  capture the mic while reading a script → corpus
├── prepare_recordings.py  wav + .txt pairs → .wav + .lab corpus
├── timit_to_manifest.py  TIMIT → manifest.jsonl
├── mfa_to_manifest.py    Montreal Forced Aligner → manifest.jsonl
└── requirements.txt
```

## 1. Server setup

```bash
ssh kodr@server
mkdir -p ~/viseme && cd ~/viseme
python3 -m venv venv && source venv/bin/activate
pip install --upgrade pip
pip install -r requirements.txt
```

Copy the scripts over (from this machine):

```bash
scp -r training kodr@server:~/viseme/
```

## 2. Smoke test (no real data)

Proves the whole loop before you invest in data:

```bash
cd ~/viseme
source venv/bin/activate
python training/make_synthetic.py --out-dir data/synthetic
python training/train.py --manifest data/synthetic/manifest.jsonl \
    --epochs 10 --out viseme.onnx --classes 10
```

You should see the validation accuracy climb and an `onnxruntime check OK`
line. Copy `viseme.onnx` back and point `[viseme].model` at it.

## 3. Real data

The features must match `src/viseme.rs` (44.1 kHz, 25 ms window, 10 ms hop,
40 mels).

### Recorded readings (your own voice — fastest path)

If you have `.wav` + `.txt` (transcript) pairs, use the built-in Wav2Vec2
force-aligner — no MFA, no manual labeling:

```bash
python training/prepare_recordings.py ~/Music/readings --out data/recordings
python training/force_align.py data/recordings --out data/manifest.jsonl
```

`force_align.py` aligns the transcript to the audio (CTC forced alignment),
expands each word to ARPAbet phonemes with `g2p-en`, and spreads them across the
word's time span. Word-level timing is exact; within-word phoneme timing is an
even split (good enough for a small personalised model).

### Pre-aligned corpora

- **TIMIT** (`timit_to_manifest.py`) — already phone-aligned (`.PHN` files).
  ```bash
  python training/timit_to_manifest.py /path/to/TIMIT \
      --out data/timit/manifest.jsonl
  ```
  Excludes the `SA1`/`SA2` dialect sentences by default (add `--include-sa` to
  keep them). `.PHN` sample offsets are assumed at 16 kHz (`--rate`).

- **LibriSpeech + Montreal Forced Aligner** (`mfa_to_manifest.py`) — run MFA
  first to produce `.TextGrid` files, then:
  ```bash
  python training/mfa_to_manifest.py /path/to/mfa_output \
      --out data/manifest.jsonl
  ```
  ARPAbet labels are normalised (`AA1` → `aa`, `SIL`/`SP`/`SPN`/empty → `sil`)
  to the same phone set as TIMIT.

A manifest is one JSON object per line:

```json
{"audio": "path/to/utt.wav", "align": [["p", 0.0, 0.12], ["aa", 0.12, 0.31]]}
```

`align` = `[phone, start_sec, end_sec]` triples. Audio is resampled to 44.1 kHz
on load (linear; use `sox` for better quality if you prefer). Note TIMIT `.WAV`
files are NIST SPHERE files — `soundfile` reads them directly; if your
libsndfile build doesn't, convert with `sox file.wav file_sph.wav` first.

Train:

```bash
python training/train.py --manifest data/manifest.jsonl \
    --epochs 30 --classes 10 --balance --out viseme.onnx
```

`--classes 10` keeps the `rest` class (recommended — the model learns
silence itself); `--classes 9` drops rest frames and relies on
Rusty-Tuber's RMS silence gate. There is no `--classes 8`. Whatever you
choose must match `[viseme].classes` in `config.toml`.

## 4. Ship it back

```bash
scp kodr@server:~/viseme/viseme.onnx assets/characters/baldie/viseme.onnx
```

Then in `config.toml`:

```toml
[mouth]
mode = "visemes"

[viseme]
model = "assets/characters/baldie/viseme.onnx"
classes = 10       # match --classes
n_mels = 40        # match --mels
context_frames = 16  # match --context
```

## Notes

- **Feature parity is the thing that matters most.** `training/features.py` is a
  line-by-line port of the mel filterbank in `src/viseme.rs`. If you change one,
  change the other, or the model will be fed different features than it saw in
  training. Both sides round window/hop sizes half-up
  (`floor(x + 0.5)`) — Python's built-in `round()` is banker's rounding and
  disagrees on exact halves (44.1 kHz x 25 ms = 1102.5).
- **Train/val split is by utterance**, not by window: adjacent windows overlap
  almost entirely, so a window-level random split leaks validation data into
  training and inflates val accuracy.
- **Measure real generalization with `loo_eval.py`** (leave-one-recording-out):
  `./venv/bin/python training/loo_eval.py data/recordings_manifest.jsonl
  --augment --margin-ms 20`. With the current 13-utterance corpus (~4 min)
  this reports ~53% frame accuracy — still a tiny personal corpus; more
  recordings (or a TIMIT pretrain + fine-tune) is the way past that ceiling.
- **Latency** is dominated by the 25 ms analysis window + 10 ms hop, not the
  model — the net is a few hundred KB and runs in well under a millisecond on
  CPU. Keep `n_mels`/`context`/`channels` in the same ballpark and it stays
  real-time.
- **Phoneme mapping** in `phonemes.py` matches the 9-shape `visemes/` asset
  set (`aa_ah…l_r` + `sil`; see the table in `phonemes.py`). Unknown phones
  map to the neutral `aa_ah` class (not rest) so voiced audio is never
  labelled silence. Tune to taste.
- **The export is the best-validation epoch, not the last one.** train.py
  checkpoints `<out>.pt` whenever val accuracy improves and exports that
  state — on a tiny corpus the last epoch is often the most overfit.
