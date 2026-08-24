# Rusty-Tuber

A headless, high-performance **PNG-Tuber** written in Rust. Drive a layered PNG
avatar from your microphone volume (plus optional blinks and animations) and
composite every frame into a **virtual webcam** (`v4l2loopback`) that OBS,
Zoom, Discord, and browsers all read as a normal camera.

- **Single universal output.** The compositor renders the avatar (static body +
  eye layer + mouth layer + animation overlays) into one RGBA frame on visible
  change and writes it to a v4l2loopback device. Add a Chroma Key filter in the
  consumer to drop the background.
- **Low-latency audio.** An asymmetric envelope follower (fast attack, gentle
  release) plus a low-latency buffer preset make the mouth feel instant.
- **Camera-style webcam.** By default the device emits a constant `[webcam].fps`
  stream (like a real webcam) — required for OBS, which paces its V4L2 source by
  frame timestamps and otherwise stalls/backlogs. Output is `YUYV` by default
  (works in OBS, browsers, Cheese, Zoom, Meet, Discord), with `VIDIOC_S_PARM`
  advertising the frame rate so readers lock pacing.
- **Layered compositing.** The avatar is a static body plus independent eye and
  mouth layers (same canvas, stacked like a South-Park cutout).
- **Mic-driven mouth.** RMS loudness maps to four mouth levels
  (`closed → partial → medium → open`), tuned in `config.toml`.
- **Sound-recognition visemes (optional).** A per-character opt-in mode
  (`[mouth].mode = "visemes"`) drives nine articulatory mouth shapes
  (named for the sounds they depict) from a small ONNX classifier over a
  log-mel spectrogram. Ships a no-network energy fallback so the avatar still
  reacts without a trained model. See the `baldie` character.
- **Natural blinking.** A randomised, tunable blink scheduler; add
  `eyes/closed.png` to enable it.
- **Smile after silence.** Drop a PNG in `anim/smile/` and, after a
  configurable silence (`[idle].timeout_secs`, default 8 s), it becomes the
  resting face — cleared the instant you speak. Optional and per-character.
- **Emotions as eye expressions.** An emotion is an optional eye-expression set
  under `eyes/<emotion>/`; triggering it swaps the eye layer while the mouth
  keeps reacting to the mic. Auto-reverts on a per-emotion timer.
- **OSC control surface.** Optional UDP OSC server (`[osc]`) maps messages onto
  the same command channel as stdin, so a Stream Deck / Companion / any OSC
  client can trigger emotions or force the mouth/eyes; an optional outbound
  stream mirrors avatar state back to a dashboard.
- **Head motion.** A talk-driven vertical bob plus an optional idle sway, each
  independently disable-able/tunable under `[motion]` (sway off by default).
- **Single self-contained binary.** Only the character PNGs live on disk.

---

## Quick start

**Linux prerequisite:** install the ALSA development headers (cpal needs them
to build its audio backend), plus `v4l2loopback` for the virtual webcam:

```bash
sudo apt-get install -y libasound2-dev pkg-config v4l2loopback-dkms v4l2loopback-utils
# Fedora: sudo dnf install -y alsa-lib-devel v4l2loopback
```

```bash
# 1. Build
cargo build --release

# 2. (optional) see which audio device cpal exposes
./target/release/rusty-tuber list-audio-devices

# 3. Run (type `help` on stdin for commands; Ctrl-C to quit)
./target/release/rusty-tuber --config config.toml
```

On startup you'll see something like:

```
INFO loaded asset catalog emotions=[] base=["base/body.png"]
INFO loaded animation group group=worms instances=5 frames=2
INFO compositor ready width=512 height=512 layers=4 anim_instances=5
INFO auto-detected v4l2loopback device device=/dev/video2 name=Rusty-Tuber
INFO virtual webcam output started device=/dev/video2 width=512 height=512 format=Yuyv fps=30
INFO audio capture running
INFO control interface ready on stdin — type `help` for commands (Ctrl-C to quit)
INFO rusty-tuber running headless; type `help` on stdin for commands, Ctrl-C to quit
```

The repo ships four characters under `assets/characters/`: `fudder` (a
mouth/eyes + idle-smile character), `wbc` (a white-blood-cell with squirming
worm animations), `default_macaw` (a simple demo), and `baldie` (the
sound-recognition viseme character — set `asset_root` to
`./assets/characters/baldie/` and `[mouth].mode = "visemes"` to use it). Swap
`asset_root` in `config.toml` to switch.

### Viseme model contract

Viseme mode feeds the classifier a `[1, context_frames, n_mels]` float32 tensor
of log-mel frames and reads `[1, classes]` logits. Class order is
`aa_ah, ee_ih, oh_ou, oo_w, mbp, fv, s_z, d_t_n, l_r`, plus an optional
trailing `rest` class when `classes = 10`. Point `[viseme].model` at any ONNX
model matching that
contract (e.g. a tiny CNN/GRU trained on aligned phonemes). With `model = ""`
(or an unreadable model) Rusty-Tuber falls back to a deterministic
energy→shape heuristic, so the avatar still reacts without a trained network.

#### Getting a model

No model file is shipped (trained weights are per-user; `*.onnx` is
gitignored). Two ways to get one:

- **Train a real classifier** from your own recordings — see
  "Training a real classifier" below and [`training/`](training/).
- **Generate a fixed-weight placeholder** (real load + infer path, no
  recognition) with:

```bash
pip install onnx numpy
python3 scripts/gen_placeholder_viseme.py \
  --out assets/characters/baldie/viseme.onnx --frames 16 --mels 40 --classes 10
```

`--frames`/`--mels`/`--classes` must match `[viseme].context_frames` /
`[viseme].n_mels` / `[viseme].classes`. A mismatched model is rejected at
startup (one dummy inference validates the shapes) and Rusty-Tuber falls back
to the energy heuristic with a warning. Point `[viseme].model` at the file and
run — the startup log confirms `loaded viseme ONNX model`.

#### Training a real classifier

A complete, ready-to-run training pipeline lives in [`training/`](training/):
a feature extractor that mirrors `src/viseme.rs` exactly, a phone→viseme
mapping, a small CNN, the training loop with ONNX export, and a synthetic-data
generator for a smoke test. See [`training/README.md`](training/README.md) for
the GPU-server workflow. The quick summary of the contract:

1. **Features.** Match Rusty-Tuber exactly: 25 ms Hann window, 10 ms hop,
   40 log-mel bins. The `mel_filterbank` code in `src/viseme.rs` is the
   reference — use `training/features.py` (a verified line-by-line port)
   rather than `torchaudio`/`librosa`, whose mel defaults (Slaney scaling,
   normalisation choices) do **not** match this filterbank.
2. **Labels.** Use a phoneme-aligned corpus (TIMIT, or Montreal Forced Aligner
   over LibriSpeech). Map each frame's phoneme to a viseme with the table in
   [`training/phonemes.py`](training/phonemes.py); drop silence frames or
   label them as the `rest` class.
3. **Model.** A small net is enough — e.g. `Conv1d(40→64, k=3) → ReLU →
   Conv1d(64→64) → GAP → Linear(64, classes)` — a few hundred KB in ONNX.
4. **Export** with the exact input/output names and dynamic-friendly shape:

```python
torch.onnx.export(
    model,
    torch.zeros(1, context_frames, n_mels),
    "viseme.onnx",
    input_names=["mel"],
    output_names=["logits"],
    opset_version=13,
)
```

5. Drop `viseme.onnx` into the character folder and set `[viseme].model`
   (plus `n_mels` / `context_frames` / `classes` to match). No recompile needed
   — the model is loaded at startup.

### Virtual webcam setup (Linux v4l2loopback)

The avatar is written to a v4l2loopback device as a normal camera, so any app
that uses a webcam can read it. One-time setup on Ubuntu:

```bash
sudo apt-get install v4l2loopback-dkms v4l2loopback-utils
sudo modprobe v4l2loopback exclusive_caps=1 card_label="Rusty-Tuber" video_nr=2
```

> **Use `exclusive_caps=1`.** With it, the device advertises CAPTURE-only caps
> while a writer is active, which is what OBS / desktop Zoom / Meet expect from
> the `write()` output path Rusty-Tuber uses.
>
> **Browsers (Chrome/Firefox) and Cheese/Guvcview need the device actively
> producing when they enumerate.** With `exclusive_caps=1` the device only shows
> up once Rusty-Tuber is running and has set the format — so start Rusty-Tuber
> *first*, then (re)start/refresh the browser or camera app. Rusty-Tuber also
> advertises a frame rate via `VIDIOC_S_PARM` (`[webcam].fps`) and outputs `YUYV`
> by default, both of which are required for browsers/Cheese to accept the
> device; setting `[webcam].format = "bgr4"` opts out (faster, but Chrome/Firefox
> won't see it).

Rusty-Tuber auto-detects the device (or set `[webcam].device = "/dev/videoN"`).
Enable it in `config.toml` (`[webcam] enabled = true`) and (re)start.

#### Make the module load on every boot

`modprobe` only lasts until reboot. To make the `v4l2loopback` device come back
automatically with your label/options, drop two small files in (the installer
can create them for you — see `scripts/`):

```bash
# Load the module at boot:
echo v4l2loopback | sudo tee /etc/modules-load.d/v4l2loopback.conf

# Set the options (exclusive_caps, label, fixed /dev/videoN):
echo 'options v4l2loopback exclusive_caps=1 card_label="Rusty-Tuber" video_nr=2' \
  | sudo tee /etc/modprobe.d/v4l2loopback.conf
```

After the next reboot, `/dev/video2` will exist with the right name/caps with no
manual `modprobe`. (If `video_nr=2` collides with another device, pick a free
number and update `[webcam].device` to match.)

### Add it to OBS / Zoom / Discord

1. In OBS: **Sources → add → Video Capture Device (V4L2)** → pick **Rusty-Tuber**.
2. Set **Frame rate** to match `[webcam].fps` (30) and **Buffering → None** for
   the lowest-latency preview (Buffering = Auto can add a few frames of delay).
   Keep `[webcam].steady = true` (the default) — OBS paces its V4L2 source by
   frame timestamps, so an idle-parking writer makes OBS stall, then backlog up
   to ~1 s when you resume talking. The steady stream keeps the queue shallow.
3. Pick a background strategy:
   - **Chroma key (OBS):** leave `background_image` empty, keep
     `background = "#00ff00"`, and add a **Chroma Key** filter (key `#00ff00`).
   - **Background image (Meet/Discord/Zoom):** set
     `background_image = "assets/backgrounds/<name>.png"` — the avatar is
     composited over the image, no keying needed. (Meet/Discord blur/replacement
     use ML segmentation, not a colour key, so a flat green shows through.)
4. Zoom/Discord/browsers: select **Rusty-Tuber** as the camera the same way.

---

## Control interface (stdin)

Rusty-Tuber runs **headless** — all behaviour is set in `config.toml`, and
emotions / overrides are driven by typing commands on stdin (or piping them in
from a hotkey daemon / script). Commands are case-insensitive; blank lines are
ignored.

| command | effect |
|---------|--------|
| `emotion <name>` | Trigger an eye-expression set; auto-reverts on its `[timers]` timer. |
| `clear` | Drop the emotion override; return to the resting face. |
| `default <name>` | Change the resting emotion. |
| `mouth <closed\|partial\|medium\|open>` | Force a mouth level (ignores mic). |
| `mouth auto` | Resume mic-driven mouth. |
| `viseme <name>` | Force a viseme shape (viseme mode; `aa_ah\|ee_ih\|oh_ou\|oo_w\|mbp\|fv\|s_z\|d_t_n\|l_r`). |
| `viseme auto` | Resume the viseme classifier. |
| `reload` | Re-read config.toml and rebuild (character, model, settings). |
| `eyes <open\|closed>` | Force eyes (pauses blinking). |
| `eyes auto` | Resume blinking. |
| `help` / `?` | Show the command list. |
| `quit` / `exit` | Shut down. |

Examples:

```bash
# interactive: type into the running terminal
emotion surprised
mouth open
eyes auto

# scripted / hotkey daemon: pipe commands in
echo "emotion happy" | ./rusty-tuber --config config.toml
```

### Embedding / scripting

The stdin reader is just one frontend over a single `mpsc` channel of
[`state::StateCommand`](src/state.rs) values. A Stream Deck / hotkey daemon /
embedding program can feed the same channel directly, and subscribe to the
broadcast channel of [`protocol::ServerMessage`](src/protocol.rs) to observe
avatar state. See [`src/control.rs`](src/control.rs) and
[`src/lib.rs`](src/lib.rs).

### OSC control (UDP)

When `[osc].enabled = true`, Rusty-Tuber binds a UDP socket and maps incoming
OSC messages onto the same `StateCommand` channel the stdin reader drives — so
any OSC client (Stream Deck, Companion, TouchOSC, a custom script) controls the
avatar directly. Enable it in `config.toml`:

```toml
[osc]
enabled = true
listen_addr = "127.0.0.1:9000"   # loopback (safe). "0.0.0.0:9000" exposes the LAN.
send_addr = ""                   # optional state mirror, e.g. "127.0.0.1:9001"
```

**Inbound addresses** (case-insensitive names; ints accepted for mouth/eyes):

| address       | argument              | effect                         |
|---------------|-----------------------|--------------------------------|
| `/emotion`    | string name           | trigger an eye-expression set  |
| `/clear`      | —                     | drop the emotion override      |
| `/default`    | string name           | change the resting emotion     |
| `/mouth`      | `0`–`3` or name       | force a mouth level            |
| `/mouth/auto` | —                     | resume mic-driven mouth        |
| `/viseme`     | `0`–`8` or name       | force a viseme shape           |
| `/viseme/auto`| —                     | resume the viseme classifier   |
| `/reload`     | —                     | rebuild the pipeline from disk |
| `/eyes`       | `0`–`1` or name       | force eyes open/closed         |
| `/eyes/auto`  | —                     | resume blinking                |

`/mouth` and `/eyes` accept either an int (`mouth`: `0`=closed…`3`=open;
`eyes`: `0`=open, `1`=closed) or the string names used by stdin. Quick test
with `oscsend` (part of `liblo-tools`) or a one-liner Python/packet:

```bash
oscsend localhost 9000 /emotion s happy
oscsend localhost 9000 /mouth i 3     # mouth open
oscsend localhost 9000 /eyes i 1      # eyes closed
```

**Outbound state mirror.** Set `send_addr` and every visible state change emits
a `/state` message with typed args so a dashboard (or a Stream Deck display via
Companion) can reflect the avatar:

```
/state <emotion:s> <mouth:s> <eyes:s> <volume:f> <idle_smile:T/F>
```

OSC is chosen over WebSocket/HTTP for the control surface because it's the
lowest-latency, lowest-overhead realtime option (single UDP datagram per event)
and is what the Stream Deck/Companion ecosystem already speaks. If a richer
dashboard/configuration UI is needed later, a WebSocket frontend can be added
alongside it over the same `StateCommand`/`ServerMessage` seams.

---

## Asset layout (layered)

The avatar is a stack of independent transparent PNG **layers**, all sharing the
same canvas size, composited bottom-up like a South-Park cutout. The body stays
static; only the mouth and eye layers swap.

```
assets/characters/<character>/
├── base/
│   └── *.png            one or more static body images (stacked bottom-up, in
│                         filename order). At least one is required.
├── mouths/
│   ├── closed.png       mouth level 0 — resting          (required)
│   ├── partial.png      level 1                           (optional)
│   ├── medium.png       level 2                           (optional)
│   └── open.png         level 3 — fully open              (required)
├── visemes/             sound-recognition mouth set (optional; used when
│   │                    [mouth].mode = "visemes")
│   ├── sil.png          the resting/silence mouth (sil class; `closed.png`
│   │                    accepted as a legacy alias)     (optional; falls
│   │                    back to mbp.png when absent)
│   ├── aa_ah.png        wide vertical jaw drop — AA/AH/AE/AY/AW (hot, bat, car)
│   ├── ee_ih.png        wide lateral grin, teeth exposed — IY/IH/EY (see, bit)
│   ├── oh_ou.png        medium circular open O — AO/OW/OY (boat, toy, thought)
│   ├── oo_w.png         pursed tight circular tunnel — UW/UH/W (you, shoot)
│   ├── mbp.png          tight closed/puckered lips — M/B/P (mom, pop) — also
│   │                    the fallback rest shape when closed.png is absent
│   ├── fv.png           top teeth on lower lip — F/V (five, voice)
│   ├── s_z.png          clenched teeth / slight grin — S/Z/SH/CH/JH (see, cheese)
│   ├── d_t_n.png        teeth parted, tongue at ridge — D/T/N/K/G/NG (dog, top)
│   └── l_r.png          jaw open, curved tongue — L/R/ER (look, red, bird)
├── eyes/
│   ├── open.png         resting eyes                      (required)
│   ├── closed.png       eyes-closed (blink)               (optional)
│   └── <emotion>/       optional eye-expression sets (see below)
│       ├── open.png     this emotion's resting eyes       (required)
│       └── closed.png   this emotion's blink eyes         (optional)
└── anim/
    └── smile/
        └── smile.png    idle resting overlay ("smile after silence") (optional)
```

- **Mouths** are driven by mic volume (`closed → partial → medium → open`).
  `closed` and `open` are required; `partial`/`medium` are optional and the
  resolver snaps to the nearest available level (e.g. a 2-frame set uses
  `closed` for `partial` and `open` for `medium`).
- **Visemes** are an alternative, opt-in mouth set (`visemes/*.png`) driven by a
  sound-recognition classifier instead of volume. Set `[mouth].mode =
  "visemes"`; the nine shape names must match the stems above. The resting
  mouth at silence is `visemes/sil.png` when present (falling back to
  `mbp.png`), not a classifier output — during speech, `mbp` is a classifier
  class like any other. When a `visemes/` set is present, the
  `mouths/` level set is optional (viseme mode does not need it).
- **Eyes** blink between `open.png` and `closed.png`. If `closed.png` is absent
  that expression simply doesn't blink (the `open` frame is reused).
- **Emotions** are optional named eye-expression sets under `eyes/<emotion>/`.
  Triggering an emotion swaps the **eye layer** to that expression; the mouth
  keeps reacting to the mic. With no emotion folders, the avatar is just base +
  blink + mic mouth. Add an emotion later by dropping in
  `eyes/happy/open.png` (+ optional `closed.png`).
- **Idle smile** is an optional resting overlay under `anim/smile/`. After
  `[idle].timeout_secs` (default 8 s) of mic silence the PNG is composited on
  top of everything else as the character's "resting face"; it disappears the
  moment speech resumes. With no `anim/smile/` folder the feature is a silent
  no-op. It's a single static layer (for multi-frame animation use a `[[anim]]`
  group instead).

PNGs must have an **alpha channel** so the layers composite cleanly. Point
`[engine].asset_root` at the character folder.

#### Custom animations (`character.toml`)

A character can define independent animated overlay channels beyond the
eye/mouth layers. Each `[[anim]]` group cycles frame PNGs on a per-instance,
randomised timer (e.g. the `wbc` worms). Drop a `character.toml` in the
character root:

```toml
# One [[anim]] block per independent animation group.
[[anim]]
name = "worms"                 # folder under anim/<name>/
driver = "random_cycle"        # only "random_cycle" (independent per-instance)
instances = 5                  # how many independent copies run at once
frames = 2                     # frame count per instance
file_pattern = "worm{n}-{f}.png"  # {n} = instance index (1..instances),
                                  # {f} = frame index (1..frames)
min_interval = 0.08            # seconds between frame advances (randomised)
max_interval = 0.35
```

with frame PNGs at `anim/worms/worm1-1.png`, `worm1-2.png`, `worm2-1.png`, …
The compositor precomputes each frame's opaque bounding box at load, so a small
sprite on a large canvas costs only its occupied pixels per render. Animation
overlays are hidden while the mouth is open (talking) and return at rest.

```
assets/characters/wbc/        (the worm-animated example)
├── base/body.png
├── mouths/{closed,medium,open}.png   (no partial, no eyes — worms carry the motion)
├── character.toml
└── anim/worms/worm{1..5}-{1,2}.png
```

> Assets are loaded **once at startup**. Restart to pick up newly added layers
> or emotions.

### Regenerating the placeholder art

The bundled placeholder PNGs were generated with
`scripts/gen_placeholder_assets.py`:

```bash
python3 scripts/gen_placeholder_assets.py   # needs Pillow
```

---

## HTTP control + hot reload

Rusty-Tuber serves a tiny HTTP control plane (`[control]`, default
`127.0.0.1:9090`) for companion tools (a Stream Deck page, scripts,
dashboards). The default binds **loopback only**: the control plane carries
no authentication, so binding `0.0.0.0` exposes avatar control, `config.toml`
rewrites (`/character`), and `/shutdown` to everything on your LAN —
including websites, via `no-cors` POSTs from any page you visit while on
that network. To drive the avatar from **another device**, bind a VPN
interface address instead (see below). All responses carry permissive CORS
headers (for same-machine browser tools), and every mutating endpoint logs
an audit line with the peer address.

| Endpoint | Body | Action |
|---|---|---|
| `GET /status` | — | JSON: config, character, emotions, visemes, live state; `pipeline: "running"/"down"` |
| `GET /characters` | — | installable characters under `assets/characters/` |
| `POST /viseme` | `{"name":"s_z"}` / `{"name":"auto"}` | force/clear viseme |
| `POST /mouth` | `{"level":"closed\|partial\|medium\|open\|auto"}` | force/clear mouth level |
| `POST /eyes` | `{"state":"open\|closed\|auto"}` | force/clear eyes |
| `POST /emotion` | `{"name":"happy"}` / `{"default":"x"}` | trigger / set resting emotion |
| `POST /reload` | — | re-read `config.toml`, rebuild the pipeline |
| `POST /character` | `{"name":"baldie"}` | switch `[engine].asset_root` + reload |
| `POST /shutdown` | — | graceful exit |

**Hot reload**: any setting, character, or model file can be changed while
streaming. Edit `config.toml` (or POST `/character`) and trigger a reload via
`POST /reload`, OSC `/reload`, the stdin `reload` command, or just save the
file — `watch_config = true` picks up mtime changes automatically. The old
pipeline (assets, model, audio, webcam output) is torn down and rebuilt from
the fresh config without restarting the process; a config that fails to
re-parse keeps the previous pipeline running. The control surfaces (stdin,
HTTP, OSC, config watcher) are process-lifetime: they keep serving across
reloads — and even while a broken config leaves the pipeline down
(state-changing endpoints answer 503 with a recovery hint until you fix the
config and reload). Only the control planes' own bind addresses
(`[control].http_addr`, `[osc]` addresses) are read at startup.

### Remote companions (phone / VPN / Meshnet)

To drive the avatar from another device — e.g. a phone running the
stream-deck page over **NordVPN Meshnet** — bind the control plane to the
VPN tunnel's interface address instead of loopback:

```toml
[control]
http_addr = "100.126.44.66:9090"   # this machine's Meshnet IP
```

The phone then targets `http://100.126.44.66:9090`. Binding the tunnel
address (rather than `0.0.0.0`) scopes the unauthenticated plane to the
VPN's peers only — the LAN and the public internet can't connect — and the
mesh link itself is encrypted end-to-end. The same trick works for OSC
(`[osc].listen_addr = "100.x.y.z:9000"`).

Two things to know:

- **Startup order doesn't matter.** A VPN interface address doesn't exist
  until the tunnel is up; if Rusty-Tuber boots first, the server retries
  the bind in the background (500 ms → 5 s backoff) and starts serving the
  moment the tunnel appears. Pipeline bring-up is never blocked by the
  retry.
- Find this machine's mesh IP with `nordvpn meshnet peer list` or
  `ip -brief addr` (Meshnet uses the 100.64.0.0/10 range; the interface is
  typically `nordlynx`). Mesh IPs are stable per device, so the config
  won't churn. Audit-log lines will show the phone's mesh address as the
  peer.

```bash
curl http://localhost:9090/status
curl -X POST http://localhost:9090/viseme -d '{"name":"s_z"}'
curl -X POST http://localhost:9090/character -d '{"name":"fudder"}'
```

## Configuration (`config.toml`)

```toml
[audio]
sample_rate = 44100        # Target rate (cpal negotiates; not guaranteed).
latency = "low"            # "low" (~256-frame buffers, ~6ms) | "stable" (~1024, ~23ms).
# buffer_size = 256        # Optional explicit override; omit to use the latency preset.
attack_ms = 5              # Envelope attack — mouth-open responsiveness. Smaller = snappier.
release_ms = 30            # Envelope release — mouth-close smoothness. Larger = less flutter.
mode = "input"             # "input" (mic) | "loopback" (system output)
device = ""                # "" = system default; else a name from `list-audio-devices`.

[thresholds]               # RMS levels in [0, 1]. partial < medium < open.
partial = 0.01
medium = 0.03
open = 0.08
# Optional: active mouth levels (default = all four). Lowest enabled = resting.
# Disable one to use fewer positions, e.g. 3:
#   enabled = ["partial", "medium", "open"]

[mouth]                    # Mouth driver: "levels" (RMS → four levels, default)
mode = "levels"            # or "visemes" (sound-recognition → nine shapes).

[control]                  # HTTP control plane + hot reload (companion tools).
enabled = true             # GET /status /characters; POST /viseme /mouth /eyes
http_addr = "127.0.0.1:9090" # /emotion /reload /character /shutdown. Loopback by
                           # default — no auth. For a remote companion, bind a
                           # VPN interface address (e.g. a Meshnet IP) to scope
                           # it to VPN peers; 0.0.0.0 exposes the whole LAN.
watch_config = true        # Auto-reload when config.toml changes on disk.

[viseme]                   # Sound-recognition classifier. Used when mode = "visemes".
model = ""                 # Path to an ONNX classifier; "" = energy fallback (no network).
n_mels = 40                # Mel filterbank bins per frame.
window_ms = 25             # Analysis window length (ms).
hop_ms = 10                # Frame hop (ms) — also the classifier's cadence.
context_frames = 16        # Mel frames fed to the model per inference.
classes = 10               # 9 visemes, or 10 if the model also emits a "rest" class.
min_confidence = 0.2       # Below this confidence the mouth rests.
hold_ms = 60               # Hold a classification this long before switching.
silence_threshold = 0.005  # Short-time energy below which the mouth rests.

[engine]
default_emotion = ""       # Resting emotion (eye-set). Empty = base/default eyes.
asset_root = "./assets/characters/fudder"

[timers]                   # Per-emotion auto-revert (seconds). Empty by default.

[blink]                    # Eye-blink scheduler. Optional — all keys have defaults.
enabled = true
min_interval = 2.5         # Seconds between blinks (randomised in [min, max]).
max_interval = 6.0
duration = 0.12            # Seconds the eyes stay closed per blink.
double_chance = 0.15       # Probability of a quick double-blink.

[idle]                     # Idle resting overlay ("smile after silence"). Optional.
timeout_secs = 8           # Seconds of mic silence before the anim/smile/ overlay
                           # is shown as the resting face. Disappears when you
                           # speak. Only active when anim/smile/*.png exists; 0
                           # disables it.

[webcam]                   # Virtual webcam (Linux v4l2loopback).
enabled = true
device = ""                # "/dev/videoN", or "" to auto-detect.
output_size = 512          # Square output edge (px) — shorthand for width/height.
                           # Layers scale to this at load and the whole pipeline
                           # runs at this size — cost scales with pixels, so this
                           # is the biggest perf lever. 512 is plenty for a webcam
                           # source OBS scales anyway.
output_width = 0           # Optional non-square output (0 = use output_size). Set
output_height = 0          # both to emit e.g. 16:9; the avatar is scaled to *fit*
                           # inside (letterboxed with transparency), not distorted.
                           # Width must be even when format = "yuyv".
background = "#00ff00"     # #rrggbb chroma fill (webcams carry no alpha).
format = "yuyv"            # "yuyv" (default; works in OBS, browsers, Cheese, Zoom,
                           # Meet, Discord — half the bandwidth of BGR4) | "bgr4"
                           # (faster to produce but Chrome/Firefox reject it).
fps = 30                   # Advertised device frame rate (VIDIOC_S_PARM) and the
                           # compositor's render-rate cap. Lets OBS / ffplay / web
                           # clients lock pacing instead of free-running (which at
                           # 0 fps causes 200–700 ms reader-side lag). 24 = film
                           # look, 60 = smoother motion at higher CPU.
steady = true              # Constant-fps output even when idle (default on).
                           # REQUIRED for OBS: an event-driven writer that parks
                           # during silence makes OBS stall then backlog up to ~1 s
                           # when you resume talking (intermittent lag, worst on
                           # start/stop). ~1–2 % CPU at 512². Set false only for
                           # WebRTC-only (Discord/Meet) where zero idle CPU matters.
background_image = ""      # Optional background image composited behind the avatar
                           # (overrides the flat chroma `background`). A path
                           # relative to the working dir, e.g.
                           # "assets/backgrounds/background1.png". For apps that
                           # can't chroma key (Google Meet / Discord blur use ML
                           # segmentation, not a colour key, so flat green shows
                           # through). "" = solid `background` (the OBS chroma path).
```

> **Why `fps` matters.** v4l2loopback reports `0.000 fps` until the writer calls
> `VIDIOC_S_PARM`. With no frame interval, OBS/ffplay can't lock pacing and
> accumulate latency (smooth but ~half a second behind), while browsers/Cheese
> reject the device entirely. Rusty-Tuber advertises `[webcam].fps` and renders at
> the same rate, so producer and consumer stay in lockstep.
>
> **Backgrounds vs chroma key.** A flat `background = "#00ff00"` + a Chroma Key
> filter (OBS) is the classic transparent-background workflow. But Google Meet,
> Discord, and Zoom blur/replacement use **ML segmentation**, not a colour key, so
> a flat green shows through as green — set `background_image` to composite a real
> image behind the avatar instead (no keying needed). Drop your images in
> `assets/backgrounds/`.

If `[audio].device` is empty, `mode = "input"` uses the system default mic and
`mode = "loopback"` uses the first device whose name contains `monitor`.

```toml
[osc]                      # Optional OSC control surface (UDP). Off by default.
enabled = false            # true = bind the inbound UDP socket + optional mirror.
listen_addr = "127.0.0.1:9000"  # UDP host:port to bind for inbound commands.
                           # Loopback is safe; "0.0.0.0:9000" exposes the LAN
                           # (control messages carry no authentication).
send_addr = ""             # Optional "host:port" to mirror /state messages to.
                           # "" = no outbound stream.
```

```toml
[motion]                   # Head motion (translate the whole avatar; no rotation).
enabled = true             # Master switch for all head motion.
bob_enabled = true         # Talk-driven vertical bounce.
bob_amplitude = 4          # Peak px the avatar rises at full volume.
sway_enabled = false       # Idle drift — OFF by default (many models look better
                           # standing still); opt in per character.
sway_amplitude = 3         # Peak horizontal px of idle drift.
sway_period = 6.0          # Seconds per full sway cycle.
```

Motion is cheap: the compositor already overlays layers, and the offset is just
a translated blit (a straight-copy fast path when `(0, 0)`). The bob inherits the
`[audio]` envelope's attack/release, so it feels as instant as the mouth; sway is
a slow Lissajous drift that applies only while the mouth is at rest (closed).
When any motion component is on, the render thread switches from event-driven to
a fixed `[webcam].fps` cadence — a few extra renders/sec, still off the audio
thread.

### Audio notes (Linux / PipeWire)

`rusty-tuber` uses `cpal`, whose Linux backend is ALSA. On a PipeWire system it
sees a few generic devices (`pipewire`, `pulse`, `default`):

- **Mic**: `mode = "input"` works out of the box (the default device).
- **Loopback** (react to system/game audio): PipeWire sink monitors must be
  exposed as capture devices. If none appears in `list-audio-devices`, create one
  and route it, e.g.:
  ```bash
  pw-loopback -m '[Capture]' &
  ```
  then set `mode = "loopback"` (or name the device explicitly with `device =`).

Run `rusty-tuber list-audio-devices` any time to see the current options.

Capture is **self-healing**: if the device is missing at start-up it retries with
backoff (up to 10 s); if the stream errors mid-run (a USB mic is unplugged) it
drops the stream and re-establishes capture; and in auto input mode it re-picks
the default device when its name changes (e.g. a headset becomes the default).
The last case is best-effort — a physical swap behind a PipeWire/Pulse "default"
node can be invisible to ALSA — so the stream-error path is the primary recovery.

---

## How it works

```
mic/loopback ──cpal──▶ audio (RMS + asymmetric envelope) ─┐
                                                            ├─▶ state task (single owner)
stdin ──text commands──▶ control ──────────────────────────┘     │  effective (emotion, mouth, eyes, volume)
OSC (UDP) ──▶ osc server ─────────────────────────────────┘     │  → COMPOSITOR renders one RGBA frame on visible change
                                                                  │    (watch channel)
   ┌──────────────────────────────────────────────────────────────┘
   ▼
   webcam sink ──YUYV/BGR4 + chroma bg──▶  /dev/videoN (v4l2loopback)
   OSC state mirror ◀── broadcast ── state                        │
   OBS / Zoom / Discord ◀── read as a normal camera (+ Chroma Key)
```

- **`config.rs`** — typed, validated `config.toml` parsing (`[audio]`, `[blink]`,
  `[webcam]`, `[osc]`, etc.).
- **`assets.rs`** — layered catalog loader (base/mouths/eyes + emotion eye-sets)
  + nearest-level fallback quantizer.
- **`audio.rs`** — cpal capture, asymmetric envelope follower, lock-free RMS,
  `list-audio-devices`, and a capture supervisor that retries start-up failures
  with backoff, restarts on stream errors (e.g. a USB mic unplugged), and
  re-picks a changed default input device.
- **`compositor.rs`** — decodes layers once (caching each one's opaque bounding
  box), scales them to the output frame (`[webcam].output_size` or
  `output_width`×`output_height`, Lanczos3, one-time, fit-letterboxed),
  pre-composites the static base, and renders each frame via a
  bounding-box-cropped alpha-over of the eye/mouth/anim layers (sparse layers
  touch only their occupied pixels). An optional per-frame `offset` translates
  the whole avatar for head motion (a straight-copy fast path when `(0, 0)`).
- **`state.rs`** — single async owner; resolves state and posts a lightweight
  `RenderRequest` to a dedicated render thread (coalesced to `[webcam].fps`,
  since the webcam can't consume more). Token-race-safe revert timers, the blink
  scheduler, and runtime mouth-config + envelope. When `[motion]` is active the
  render thread switches to a fixed `fps` cadence and computes the head-motion
  offset from the shared smoothed-volume atomic plus wall-clock time.
- **`webcam.rs`** *(Linux)* — v4l2loopback sink: alpha-overs the avatar onto a
  chroma colour **or** a background image with an RGBA→YUYV (or BGR4) convert,
  advertises the frame interval via `VIDIOC_S_PARM`, and writes a steady
  `fps` stream (default) so OBS can't stall/backlog — opening the device
  `O_NONBLOCK` so a busy reader surfaces as a *dropped* frame (smooth) instead
  of *blocking* (laggy). `steady = false` restores event-driven, zero-idle-CPU
  behaviour for WebRTC-only setups. Auto-detects the device. The v4l2 ioctl
  structs are modelled as `#[repr(C)]` types with compile-time size/alignment
  assertions (no hand-rolled byte offsets).
- **`viseme.rs`** — the sound-recognition path: streaming log-mel features
  (25 ms Hann / 10 ms hop / 40 bins — mirrored exactly by
  `training/features.py`), the tract-onnx classifier (with a startup
  dummy-inference shape check and a deterministic energy fallback), and the
  confidence/hold-time post-processor. Runs on its own supervised thread.
- **`control.rs`** — dependency-free stdin command reader (process-lifetime);
  also home to `CoreHandles`, the swappable slot through which every control
  frontend reaches the running core across hot reloads.
- **`http_control.rs`** — the HTTP control plane: request parsing with strict
  size/timeout/connection limits, the JSON endpoints, the hardened
  `/character` config rewriter (charset + existence checks, atomic
  temp+rename write), and the config-file watcher. Peer-address audit
  logging on every mutating endpoint.
- **`osc.rs`** — UDP OSC frontend (process-lifetime): maps inbound messages
  onto the same `StateCommand` channel (`/emotion`, `/mouth`, `/viseme`,
  `/reload`, …) and optionally mirrors `StateUpdate`s back out as `/state`
  for a dashboard.
- **`protocol.rs`** — avatar domain types (`MouthState`/`EyeState`, the layered
  `LayerCatalog`, `MouthConfig`, `EnvelopeConfig`) plus `ServerMessage`, the
  broadcast-channel observation type for embedding code.

The hot path (audio callback) only computes an RMS, pushes samples into a
lock-free ring, and stores the smoothed level in an atomic — no allocation, no
locking, no channel sends, no image work. The callback body is wrapped in
`catch_unwind` so a panic can't unwind across the realtime → FFI boundary. The
state task polls the volume atomic (5 ms) instead of receiving channel
messages from the callback. Avatar compositing happens off the audio thread on
a dedicated render thread, coalesced to the webcam's consumption rate, with
the previous frame's buffer reclaimed for reuse. Pipeline threads (audio,
viseme, render, webcam) are supervised: a panic logs one loud error and the
subsystem degrades visibly until reload, rather than dying silently.

### Performance & profiling

The pipeline cost scales with the output frame's pixel count
(`[webcam].output_size`², or `output_width`×`output_height` — composite,
alpha-over blend, and device write all touch every output pixel), so this is the
dominant perf lever: 512² is ~16× cheaper than 2048² native art and is plenty
for a webcam source that OBS scales anyway. At 512² a frame is render ~0.35 ms +
write ~0.17 ms on a modest box — ~1% of the 30 ms budget.

Built-in stage timings are logged at `debug` level every 60 frames — run with
`RUST_LOG=debug` to see them:

```
DEBUG render stats (last 60 frames) renders=300 max_render_us=339 budget_us=30000
DEBUG webcam write stats (last 60 frames) written=300 skipped=0 max_write_us=162
```

If you ever see `max_render_us` approach `budget_us`, or `skipped` climbing
(reader can't keep up), that's the smoking gun. Otherwise the pipeline is
healthy and any perceived lag is downstream of `/dev/videoN`. Confirm the device
advertises a real frame rate — `v4l2-ctl --device=/dev/video2 --get-parm` should
show `Frames per second: 30.000`, not `0.000` — then isolate with
`ffplay /dev/video2` (or `mpv av://v4l2:/dev/video2`). If ffplay is snappy but
OBS lags, it's OBS-side: set the V4L2 source **Buffering → None** and **Frame
rate** to match `[webcam].fps`. (Before the `VIDIOC_S_PARM` fix the device
reported `0.000 fps`, which made *both* OBS and ffplay free-run and accumulate
200–700 ms — if that ever recurs, check `[webcam].fps` and the startup log.)

For a CPU flamegraph, the repo ships a `[profile.profiling]` (release opts +
symbols + frame pointers):

```bash
sudo sysctl -w kernel.perf_event_paranoid=1   # one-time: let perf sample
RUSTFLAGS="-C force-frame-pointers=yes" cargo build --profile=profiling
perf record -F 999 -g -p $(pidof rusty-tuber) -- sleep 10
perf report --no-children      # or: perf script | inferno-flamegraph > out.svg
```

---

## Development

```bash
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-targets        # unit tests (config/assets/state/compositor/webcam/protocol/audio/control/osc)
cargo deny check                # advisories + licenses + bans (CI runs this)
RUST_LOG=debug cargo run        # verbose logging
```

CI (`.github/workflows/rust.yml`) runs fmt + clippy + test on every push and
pull request, plus a weekly `cargo-deny` supply-chain audit (advisories,
licenses, bans, sources) and a training-pipeline job (`ruff` over
`training/` + `scripts/`, byte-compile, and a synthetic-data → 1-epoch train
→ ONNX smoke test).

## License

Dual-licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
at your option. Unless you explicitly state otherwise, any contribution
intentionally submitted for inclusion shall be dual-licensed as above.
