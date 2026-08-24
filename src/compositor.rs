//! Avatar compositor — the universal source of truth for what the avatar looks
//! like at any moment.
//!
//! All layer PNGs are decoded once at startup. [`Compositor::render`] composites
//! the static base + eye + mouth layers + any custom animation overlays into a
//! single RGBA frame that feeds the virtual webcam.

use crate::assets::AssetCatalog;
use crate::protocol::{EyeState, MouthState, Viseme};
use anyhow::{bail, Context, Result};
use image::imageops;
use image::RgbaImage;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::{info, warn};

/// A composited RGBA frame. `rgba` is `width * height * 4` bytes, straight
/// (non-premultiplied) alpha, row-major top-to-bottom.
#[derive(Debug, Clone)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// Decoded layer cache + renderer. Cheap to `render` (the static base is
/// pre-composited once; each render copies it and overlays the sparse eye/mouth
/// layers with a skip-transparent blit); shared behind an `Arc`.
/// Scheduler parameters for one animation group.
pub struct AnimSchedulerConfig {
    pub instances: usize,
    pub frames: usize,
    pub min_interval: f32,
    pub max_interval: f32,
}

struct AnimInstance {
    frames: Vec<Layer>,
}

/// A decoded overlay layer paired with the bounding box of its non-transparent
/// pixels (in canvas coordinates). The compositor only blends inside the box,
/// so a small worm sprite on a 2048² canvas skips ~99% of the pixels.
struct Layer {
    img: RgbaImage,
    bbox: BBox,
}

/// Half-open pixel rectangle `[x0..x1) × [y0..y1)`. Empty (`x0==x1 || y0==y1`)
/// means the layer is fully transparent.
#[derive(Clone, Copy)]
struct BBox {
    x0: u32,
    y0: u32,
    x1: u32,
    y1: u32,
}

impl BBox {
    const EMPTY: BBox = BBox {
        x0: 0,
        y0: 0,
        x1: 0,
        y1: 0,
    };
}

/// Scan every pixel once and return the tight bounding box of non-transparent
/// pixels. Used at load time so the per-frame render touches only the region
/// that actually carries opacity.
fn opaque_bbox(img: &RgbaImage) -> BBox {
    let (w, h) = (img.width(), img.height());
    let raw = img.as_raw();
    let mut x0 = w;
    let mut y0 = h;
    let mut x1 = 0u32;
    let mut y1 = 0u32;
    for y in 0..h {
        for x in 0..w {
            let a = raw[((y * w + x) * 4 + 3) as usize];
            if a != 0 {
                if x < x0 {
                    x0 = x;
                }
                if x >= x1 {
                    x1 = x + 1;
                }
                if y < y0 {
                    y0 = y;
                }
                y1 = y + 1;
            }
        }
    }
    if x0 >= x1 || y0 >= y1 {
        BBox::EMPTY
    } else {
        BBox { x0, y0, x1, y1 }
    }
}

#[derive(Deserialize)]
struct CharacterToml {
    #[serde(default)]
    anim: Vec<AnimDef>,
}

/// Animation driver. Only `random_cycle` exists today (each instance cycles its
/// frames at random, unsynced intervals); the field is validated so a typo'd
/// driver fails loudly instead of silently degrading to the default.
#[derive(Deserialize, Default, Debug)]
#[serde(rename_all = "snake_case")]
enum AnimDriver {
    #[default]
    RandomCycle,
}

#[derive(Deserialize)]
struct AnimDef {
    name: String,
    #[serde(default = "d_one")]
    instances: usize,
    frames: usize,
    file_pattern: String,
    #[serde(default = "d_min_int")]
    min_interval: f32,
    #[serde(default = "d_max_int")]
    max_interval: f32,
    #[serde(default)]
    driver: AnimDriver,
}

fn d_one() -> usize {
    1
}
fn d_min_int() -> f32 {
    0.1
}
fn d_max_int() -> f32 {
    0.5
}

pub struct Compositor {
    pub width: u32,
    pub height: u32,
    base_composited: Vec<u8>,
    layers: HashMap<String, Layer>,
    catalog: Arc<AssetCatalog>,
    anim_instances: Vec<AnimInstance>,
    anim_config: Vec<AnimSchedulerConfig>,
    idle_layer: Option<Layer>,
}

impl Compositor {
    /// Decode every layer referenced by the catalog under `asset_root`.
    ///
    /// `output_dims`, if set, scales every layer to *fit* inside that canvas at
    /// load time (a uniform scale preserving the art's aspect ratio, centred —
    /// letterboxed with transparency), so the whole pipeline — composite, blend,
    /// device write — runs at that resolution instead of the (often much larger)
    /// native art size. Cost scales with pixels, so this is the single biggest
    /// perf lever for a webcam output. `None` keeps the native art size.
    pub fn new(
        catalog: Arc<AssetCatalog>,
        asset_root: &Path,
        output_dims: Option<(u32, u32)>,
    ) -> Result<Self> {
        // Decode the base layers natively first, to learn the art's native size
        // (and thus the fit/letterbox math) before scaling anything.
        let mut base_native: Vec<RgbaImage> = Vec::new();
        for rel in &catalog.catalog().base {
            base_native.push(load_layer_native(asset_root, rel)?);
        }
        if base_native.is_empty() {
            anyhow::bail!("compositor: no base layers decoded");
        }
        let fit = Fit::compute(
            base_native[0].width(),
            base_native[0].height(),
            output_dims,
        );
        let (width, height) = (fit.canvas_w, fit.canvas_h);

        // Pre-composite the static base once (one-time cost), so per-frame
        // renders just copy it instead of re-running alpha-over on every layer.
        let mut canvas = RgbaImage::new(width, height);
        for img in &base_native {
            imageops::overlay(&mut canvas, &fit.apply(img), 0, 0);
        }
        let base_composited = canvas.into_raw();

        let mut layers: HashMap<String, Layer> = HashMap::new();

        // Mouths.
        let m = &catalog.catalog().mouths;
        for rel in [&m.closed, &m.partial, &m.medium, &m.open]
            .into_iter()
            .flatten()
        {
            decode_into(asset_root, rel, &mut layers, &fit)?;
        }
        // Viseme mouth shapes (the sound-recognition set, optional).
        for rel in catalog.catalog().visemes.values() {
            decode_into(asset_root, rel, &mut layers, &fit)?;
        }
        // Default eyes + every emotion eye-set.
        let e = &catalog.catalog().default_eyes;
        if let Some(r) = &e.open {
            decode_into(asset_root, r, &mut layers, &fit)?;
        }
        if let Some(r) = &e.closed {
            decode_into(asset_root, r, &mut layers, &fit)?;
        }
        for set in catalog.catalog().emotions.values() {
            if let Some(r) = &set.open {
                decode_into(asset_root, r, &mut layers, &fit)?;
            }
            if let Some(r) = &set.closed {
                decode_into(asset_root, r, &mut layers, &fit)?;
            }
        }

        // Custom animation channels from character.toml.
        let (anim_instances, anim_config) = load_anim(asset_root, &fit)?;

        // Idle resting overlay (the "smile after silence" feature). Optional;
        // loaded from anim/smile/ if present.
        let idle_layer = load_idle_layer(asset_root, &fit)?;
        if idle_layer.is_some() {
            info!("loaded idle resting overlay (anim/smile)");
        }

        info!(
            width,
            height,
            layers = layers.len(),
            anim_instances = anim_instances.len(),
            "compositor ready"
        );
        Ok(Compositor {
            width,
            height,
            base_composited,
            layers,
            catalog,
            anim_instances,
            anim_config,
            idle_layer,
        })
    }

    /// True if an idle resting overlay (`anim/smile/*.png`) was loaded, i.e. the
    /// "smile after silence" feature can ever engage.
    pub fn has_idle_layer(&self) -> bool {
        self.idle_layer.is_some()
    }

    /// Per-group animation scheduler configs (instances/frames/intervals).
    pub fn anim_config(&self) -> &[AnimSchedulerConfig] {
        &self.anim_config
    }

    /// Composite the avatar for the current state (allocating form — see
    /// [`Compositor::render_into`] for the buffer-reusing form used by the
    /// render thread).
    #[allow(clippy::too_many_arguments)]
    pub fn render(
        &self,
        emotion: Option<&str>,
        mouth: MouthState,
        viseme: Option<Viseme>,
        eyes: EyeState,
        anim_frames: &[usize],
        show_idle: bool,
        offset: (i32, i32),
    ) -> Frame {
        let mut rgba = Vec::with_capacity(self.base_composited.len());
        self.render_into(
            &mut rgba,
            emotion,
            mouth,
            viseme,
            eyes,
            anim_frames,
            show_idle,
            offset,
        );
        Frame {
            width: self.width,
            height: self.height,
            rgba,
        }
    }

    /// Composite the avatar into the caller-owned `rgba` buffer (reused
    /// across calls — only grows on the first call). Copies the
    /// pre-composited base then overlays the eye/mouth/anim layers. Each
    /// overlay is cropped to its precomputed opaque bounding box, so a sparse
    /// layer (a small worm sprite on a 2048² canvas) blends only its occupied
    /// pixels. `viseme`, when set (viseme mode), overrides the level mouth
    /// frame with the classified viseme shape; it falls back to `mouth`
    /// otherwise. `show_idle` composites the idle resting overlay
    /// (`anim/smile/`) on top of everything else — the character's "resting
    /// face" shown after silence. `offset` (px) translates the whole avatar
    /// (head motion); `(0, 0)` takes a straight-copy fast path.
    #[allow(clippy::too_many_arguments)]
    pub fn render_into(
        &self,
        rgba: &mut Vec<u8>,
        emotion: Option<&str>,
        mouth: MouthState,
        viseme: Option<Viseme>,
        eyes: EyeState,
        anim_frames: &[usize],
        show_idle: bool,
        offset: (i32, i32),
    ) {
        let (dx, dy) = offset;
        rgba.clear();
        if dx == 0 && dy == 0 {
            rgba.extend_from_slice(&self.base_composited);
        } else {
            rgba.resize(self.base_composited.len(), 0);
            blit_offset(
                rgba,
                &self.base_composited,
                self.width as i32,
                self.height as i32,
                dx,
                dy,
            );
        }
        if let Some(url) = self.catalog.eyes_frame(emotion, eyes) {
            if let Some(layer) = self.layers.get(rel_of(&url)) {
                overlay_bbox(rgba, layer, self.width, self.height, dx, dy);
            }
        }
        let mouth_url = self.catalog.effective_mouth_frame(mouth, viseme);
        if let Some(url) = mouth_url {
            if let Some(layer) = self.layers.get(rel_of(&url)) {
                overlay_bbox(rgba, layer, self.width, self.height, dx, dy);
            }
        }
        for (i, inst) in self.anim_instances.iter().enumerate() {
            let f = anim_frames.get(i).copied().unwrap_or(0);
            if let Some(layer) = inst.frames.get(f) {
                overlay_bbox(rgba, layer, self.width, self.height, dx, dy);
            }
        }
        if show_idle {
            if let Some(layer) = &self.idle_layer {
                overlay_bbox(rgba, layer, self.width, self.height, dx, dy);
            }
        }
    }
}

/// Blit `src` (a full `w`×`h` RGBA canvas) into `dst`, translated by
/// `(dx, dy)`. Pixels shifted out of the canvas are dropped; `dst` must already
/// be zeroed so the uncovered area stays transparent.
fn blit_offset(dst: &mut [u8], src: &[u8], w: i32, h: i32, dx: i32, dy: i32) {
    // Destination rectangle intersected with the canvas.
    let x0 = dx.max(0);
    let x1 = (w + dx).min(w);
    let y0 = dy.max(0);
    let y1 = (h + dy).min(h);
    if x0 >= x1 || y0 >= y1 {
        return;
    }
    let src_x0 = x0 - dx;
    let len = (x1 - x0) as usize * 4;
    for ty in y0..y1 {
        let sy = ty - dy;
        let src_row = (sy * w + src_x0) as usize * 4;
        let dst_row = (ty * w + x0) as usize * 4;
        dst[dst_row..dst_row + len]
            .copy_from_slice(&src[src_row..src_row + len]);
    }
}

/// Alpha-over `layer` onto `bottom` (flat RGBA), restricted to the layer's
/// opaque bounding box, translated by `(dx, dy)`. Fully-transparent source
/// pixels are skipped and opaque ones are fast-pathed; semi-transparent ones
/// get the exact `/255` blend — including the destination alpha, so a
/// semi-transparent art pixel over the transparent letterbox region
/// composites correctly instead of leaving a dark halo (bottom RGB is 0
/// there, which the old "keep alpha at 255" blend treated as black).
fn overlay_bbox(
    bottom: &mut [u8],
    layer: &Layer,
    width: u32,
    height: u32,
    dx: i32,
    dy: i32,
) {
    let bbox = layer.bbox;
    if bbox.x0 >= bbox.x1 || bbox.y0 >= bbox.y1 {
        return;
    }
    let top = layer.img.as_raw();
    let w = width as i32;
    let h = height as i32;
    for sy in bbox.y0 as i32..bbox.y1 as i32 {
        let ty = sy + dy;
        if ty < 0 || ty >= h {
            continue;
        }
        for sx in bbox.x0 as i32..bbox.x1 as i32 {
            let tx = sx + dx;
            if tx < 0 || tx >= w {
                continue;
            }
            let si = (sy * w + sx) as usize * 4;
            let bi = (ty * w + tx) as usize * 4;
            let a = top[si + 3] as u32;
            if a == 0 {
                continue;
            }
            if a == 255 {
                bottom[bi] = top[si];
                bottom[bi + 1] = top[si + 1];
                bottom[bi + 2] = top[si + 2];
                bottom[bi + 3] = 255;
            } else {
                let inv = 255 - a;
                let div = |sum: u32| (sum + (sum >> 8) + 1) >> 8;
                // Effective weight of the destination colour after its own
                // alpha (a fully-transparent bottom contributes nothing).
                let ba = bottom[bi + 3] as u32;
                let w_bottom = div(inv * ba);
                let out_a = a + w_bottom;
                if out_a == 0 {
                    continue; // both transparent; nothing to blend
                }
                // Un-premultiply the weighted colour sum: out_c =
                // (a·top + w_bottom·bottom) / out_a, rounded.
                for c in 0..3 {
                    let sum = a * top[si + c] as u32
                        + w_bottom * bottom[bi + c] as u32;
                    bottom[bi + c] = ((sum + out_a / 2) / out_a).min(255) as u8;
                }
                bottom[bi + 3] = out_a.min(255) as u8;
            }
        }
    }
}

/// Strip the `/frames/` prefix from a resolved layer path to get its catalog
/// rel-path (the key into the decoded layer cache).
fn rel_of(url: &str) -> &str {
    url.strip_prefix(crate::assets::FRAMES_URL_PREFIX)
        .unwrap_or(url)
        .strip_prefix('/')
        .unwrap_or(url)
}

/// Load a layer and decode it to native RGBA (no scaling — scaling is decided
/// once the base size is known, then applied uniformly via [`Fit`]).
fn load_layer_native(root: &Path, rel: &str) -> Result<RgbaImage> {
    let path = root.join(rel);
    let img = image::open(&path)
        .with_context(|| format!("compositor: decoding {}", path.display()))?;
    let rgba = img.to_rgba8();
    if rgba.width() == 0 || rgba.height() == 0 {
        anyhow::bail!("compositor: empty image {}", path.display());
    }
    Ok(rgba)
}

/// Uniform fit/letterbox transform applied to every layer.
///
/// Every layer shares the art's native size, so they are all resized by the
/// same scale factor and pasted at the same centred offset into the output
/// canvas — preserving pixel-perfect layer alignment. When `output_dims` is
/// `None` the canvas is the native size (an identity transform).
struct Fit {
    canvas_w: u32,
    canvas_h: u32,
    scaled_w: u32,
    scaled_h: u32,
    offset_x: i64,
    offset_y: i64,
}

impl Fit {
    fn compute(
        native_w: u32,
        native_h: u32,
        output_dims: Option<(u32, u32)>,
    ) -> Self {
        match output_dims {
            Some((w, h)) => {
                // Uniform scale so the art keeps its aspect ratio (fit, not
                // stretch); centre any leftover space as transparency.
                let scale = (w as f32 / native_w as f32)
                    .min(h as f32 / native_h as f32);
                // Clamp so the scaled size never exceeds the canvas (offsets
                // stay non-negative) or collapses to zero.
                let scaled_w =
                    ((native_w as f32 * scale).round() as u32).clamp(1, w);
                let scaled_h =
                    ((native_h as f32 * scale).round() as u32).clamp(1, h);
                Fit {
                    canvas_w: w,
                    canvas_h: h,
                    scaled_w,
                    scaled_h,
                    offset_x: ((w - scaled_w) / 2) as i64,
                    offset_y: ((h - scaled_h) / 2) as i64,
                }
            }
            None => Fit {
                canvas_w: native_w,
                canvas_h: native_h,
                scaled_w: native_w,
                scaled_h: native_h,
                offset_x: 0,
                offset_y: 0,
            },
        }
    }

    /// Resize `img` to the shared scale (Lanczos3) and paste it centred onto
    /// the output canvas. Returns the full-canvas image; identity when the
    /// layer is already at the target size.
    fn apply(&self, img: &RgbaImage) -> RgbaImage {
        if self.canvas_w == img.width()
            && self.canvas_h == img.height()
            && self.offset_x == 0
            && self.offset_y == 0
        {
            return img.clone();
        }
        let scaled =
            if img.width() == self.scaled_w && img.height() == self.scaled_h {
                img.clone()
            } else {
                imageops::resize(
                    img,
                    self.scaled_w,
                    self.scaled_h,
                    imageops::FilterType::Lanczos3,
                )
            };
        let mut canvas = RgbaImage::new(self.canvas_w, self.canvas_h);
        imageops::overlay(&mut canvas, &scaled, self.offset_x, self.offset_y);
        canvas
    }
}

/// Decode `rel` into the shared layer cache (no-op if empty or already cached),
/// applying the shared [`Fit`] so every layer lands on the same canvas.
fn decode_into(
    root: &Path,
    rel: &str,
    layers: &mut HashMap<String, Layer>,
    fit: &Fit,
) -> Result<()> {
    if rel.is_empty() || layers.contains_key(rel) {
        return Ok(());
    }
    let img = load_layer_native(root, rel)?;
    let img = fit.apply(&img);
    let bbox = opaque_bbox(&img);
    layers.insert(rel.to_string(), Layer { img, bbox });
    Ok(())
}

/// Load custom animation groups from `character.toml` + decode their frames.
/// Returns `(instances, scheduler_configs)` — one instance per independent
/// animated layer, plus the timing config the scheduler needs.
fn load_anim(
    root: &Path,
    fit: &Fit,
) -> Result<(Vec<AnimInstance>, Vec<AnimSchedulerConfig>)> {
    let toml_path = root.join("character.toml");
    if !toml_path.exists() {
        return Ok((Vec::new(), Vec::new()));
    }
    let raw = std::fs::read_to_string(&toml_path)
        .with_context(|| format!("reading {}", toml_path.display()))?;
    let cfg: CharacterToml = toml::from_str(&raw)
        .with_context(|| format!("parsing {}", toml_path.display()))?;

    let mut instances = Vec::new();
    let mut configs = Vec::new();
    for def in &cfg.anim {
        // Fail-closed: unknown driver values are rejected at parse time; this
        // read forces an explicit decision here, so adding a new driver later
        // is a compile-time error, not a silent fallback to the default.
        // (The `else` is unreachable today — serde guarantees only
        // `RandomCycle` parses — but must remain for that future driver.)
        #[allow(irrefutable_let_patterns)]
        let AnimDriver::RandomCycle = &def.driver
        else {
            bail!(
                "animation group {:?}: unsupported driver {:?} (only \"random_cycle\")",
                def.name,
                def.driver
            );
        };
        if def.instances == 0 || def.frames == 0 {
            bail!(
                "animation group {:?}: instances and frames must be >= 1 (got instances={}, frames={})",
                def.name,
                def.instances,
                def.frames
            );
        }
        let dir = root.join("anim").join(&def.name);
        let mut decoded = 0usize;
        for n in 1..=def.instances {
            let mut frames = Vec::new();
            for f in 1..=def.frames {
                let fname = def
                    .file_pattern
                    .replace("{n}", &n.to_string())
                    .replace("{f}", &f.to_string());
                let path = dir.join(&fname);
                if path.exists() {
                    let img = image::open(&path)?.to_rgba8();
                    let img = fit.apply(&img);
                    let bbox = opaque_bbox(&img);
                    frames.push(Layer { img, bbox });
                } else {
                    warn!(file = %path.display(), "animation frame missing");
                }
            }
            if !frames.is_empty() {
                instances.push(AnimInstance { frames });
                decoded += 1;
            }
        }
        if decoded != def.instances {
            warn!(
                group = %def.name,
                declared = def.instances,
                decoded,
                "animation group decoded fewer instances than declared; \
                 scheduling only the decoded ones (indices must stay in \
                 lockstep with the decoded instances)"
            );
        }
        // Schedule exactly the decoded instances: the state scheduler assigns
        // anim-frame indices per config entry, and render iterates the decoded
        // instances — a mismatch would silently shift every later sprite.
        configs.push(AnimSchedulerConfig {
            instances: decoded,
            frames: def.frames,
            min_interval: def.min_interval,
            max_interval: def.max_interval,
        });
        info!(
            group = %def.name,
            instances = decoded,
            frames = def.frames,
            "loaded animation group"
        );
    }
    Ok((instances, configs))
}

/// Load the idle resting overlay from `anim/smile/`. This is the character's
/// "resting face" (e.g. a smile) shown on top of everything else after a
/// configurable silence period.
///
/// The folder is optional — returns `Ok(None)` if it doesn't exist (the feature
/// stays inactive). When it exists, a single PNG is picked: `smile.png` if
/// present, otherwise the first PNG (sorted by name). Multiple frames aren't
/// supported here (that's the `[[anim]]` random-cycle system's job); the idle
/// overlay is one static layer.
fn load_idle_layer(root: &Path, fit: &Fit) -> Result<Option<Layer>> {
    let dir = root.join("anim").join("smile");
    let mut paths: Vec<PathBuf> = match std::fs::read_dir(&dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension().and_then(|e| e.to_str()) == Some("png")
            })
            .collect(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(e) => {
            return Err(e)
                .with_context(|| format!("reading {}", dir.display()));
        }
    };
    if paths.is_empty() {
        warn!("anim/smile/ exists but contains no PNG; idle overlay disabled");
        return Ok(None);
    }
    paths.sort();
    // Prefer a file literally named smile.png; fall back to the first PNG.
    let path = paths
        .iter()
        .find(|p| {
            p.file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.eq_ignore_ascii_case("smile"))
                .unwrap_or(false)
        })
        .or(paths.first())
        .expect("paths is non-empty");
    let img = image::open(path)
        .with_context(|| format!("decoding idle overlay {}", path.display()))?
        .to_rgba8();
    if img.width() == 0 || img.height() == 0 {
        bail!("idle overlay {} is empty", path.display());
    }
    let img = fit.apply(&img);
    let bbox = opaque_bbox(&img);
    Ok(Some(Layer { img, bbox }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{EyeLayers, LayerCatalog, MouthLayers};
    use std::collections::BTreeMap;
    use std::fs;

    fn write_png(path: &std::path::Path, rgba: &[u8], w: u32, h: u32) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let img: RgbaImage = RgbaImage::from_raw(w, h, rgba.to_vec()).unwrap();
        img.save(path).unwrap();
    }

    fn fake_catalog(
        dir: &std::path::Path,
    ) -> (Arc<AssetCatalog>, std::path::PathBuf) {
        let root = dir.to_path_buf();
        // Solid red base.
        write_png(
            &root.join("base/body.png"),
            &[200u8, 0, 0, 255].repeat(4),
            2,
            2,
        );
        // closed mouth: opaque green strip; open: opaque blue strip.
        write_png(
            &root.join("mouths/closed.png"),
            &[0, 255, 0, 255, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 0, 255],
            2,
            2,
        );
        write_png(
            &root.join("mouths/open.png"),
            &[
                0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255,
            ],
            2,
            2,
        );
        // eyes open: opaque.
        write_png(
            &root.join("eyes/open.png"),
            &[255u8, 255, 255, 255].repeat(4),
            2,
            2,
        );
        let cat = AssetCatalog(LayerCatalog {
            base: vec!["base/body.png".into()],
            mouths: MouthLayers {
                closed: Some("mouths/closed.png".into()),
                partial: None,
                medium: None,
                open: Some("mouths/open.png".into()),
            },
            default_eyes: EyeLayers {
                open: Some("eyes/open.png".into()),
                closed: None,
            },
            emotions: BTreeMap::new(),
            visemes: BTreeMap::new(),
        });
        (Arc::new(cat), root)
    }

    #[test]
    fn render_composites_and_resolves_nearest_mouth() {
        let dir = tempdir();
        let (cat, root) = fake_catalog(dir.path());
        let comp = Compositor::new(cat, &root, None).unwrap();
        // Mouth=Partial snaps to closed (nearest). The top-left pixel should be
        // the mouth (green) since the mouth is drawn over the white eyes over
        // the red base — last-wins at (0,0) is mouth green.
        let frame = comp.render(
            None,
            MouthState::Partial,
            None,
            EyeState::Open,
            &[],
            false,
            (0, 0),
        );
        assert_eq!((frame.width, frame.height), (2, 2));
        let p = &frame.rgba[0..4];
        assert_eq!(p, &[0, 255, 0, 255]); // green closed mouth wins
    }

    #[test]
    fn render_offset_translates_the_avatar() {
        let dir = tempdir();
        let (cat, root) = fake_catalog(dir.path());
        let comp = Compositor::new(cat, &root, None).unwrap();
        // Baseline: no offset → (0,0) is the closed mouth (green).
        let base = comp.render(
            None,
            MouthState::Closed,
            None,
            EyeState::Open,
            &[],
            false,
            (0, 0),
        );
        assert_eq!(&base.rgba[0..4], &[0, 255, 0, 255]);

        // Offset (+1, 0) shifts the whole 2x2 avatar right by one: (0,0) is now
        // transparent, the green pixel lands at (1,0), and (1,1) is white eyes.
        let shifted = comp.render(
            None,
            MouthState::Closed,
            None,
            EyeState::Open,
            &[],
            false,
            (1, 0),
        );
        assert_eq!(shifted.rgba[3], 0, "left column transparent");
        assert_eq!(&shifted.rgba[4..8], &[0, 255, 0, 255], "green at (1,0)");
        assert_eq!(
            &shifted.rgba[12..16],
            &[255, 255, 255, 255],
            "white at (1,1)"
        );
    }

    #[test]
    fn non_square_output_fits_and_letterboxes() {
        let dir = tempdir();
        let (cat, root) = fake_catalog(dir.path());
        // 2x2 art into a 4x2 canvas: uniform scale 1.0 → the 2x2 avatar is
        // centred at x=1 with transparent columns on the left/right.
        let comp = Compositor::new(cat, &root, Some((4, 2))).unwrap();
        let frame = comp.render(
            None,
            MouthState::Closed,
            None,
            EyeState::Open,
            &[],
            false,
            (0, 0),
        );
        assert_eq!((frame.width, frame.height), (4, 2));
        let px = |x: u32, y: u32| (y * 4 + x) as usize * 4;
        // Left letterbox column is transparent.
        assert_eq!(frame.rgba[px(0, 0) + 3], 0);
        // The closed mouth's green diagonal lands at (1,0) after the offset.
        assert_eq!(&frame.rgba[px(1, 0)..px(1, 0) + 4], &[0, 255, 0, 255]);
        // Right letterbox column is transparent.
        assert_eq!(frame.rgba[px(3, 0) + 3], 0);
        // And the mouth's other green pixel at (2,1).
        assert_eq!(&frame.rgba[px(2, 1)..px(2, 1) + 4], &[0, 255, 0, 255]);
    }

    #[test]
    fn idle_overlay_loads_and_renders_on_top() {
        let dir = tempdir();
        let (cat, root) = fake_catalog(dir.path());
        // Drop an idle smile PNG: opaque yellow, covering the whole canvas.
        write_png(
            &root.join("anim/smile/smile.png"),
            &[255u8, 255, 0, 255].repeat(4),
            2,
            2,
        );
        let comp = Compositor::new(cat, &root, None).unwrap();
        assert!(comp.has_idle_layer());
        // Without idle: closed mouth green wins at (0,0).
        let f1 = comp.render(
            None,
            MouthState::Closed,
            None,
            EyeState::Open,
            &[],
            false,
            (0, 0),
        );
        assert_eq!(&f1.rgba[0..4], &[0, 255, 0, 255]);
        // With idle: the yellow smile is composited on top of everything.
        let f2 = comp.render(
            None,
            MouthState::Closed,
            None,
            EyeState::Open,
            &[],
            true,
            (0, 0),
        );
        assert_eq!(&f2.rgba[0..4], &[255, 255, 0, 255]);
    }

    #[test]
    fn idle_overlay_absent_means_feature_inactive() {
        let dir = tempdir();
        let (cat, root) = fake_catalog(dir.path());
        // No anim/smile/ folder.
        let comp = Compositor::new(cat, &root, None).unwrap();
        assert!(!comp.has_idle_layer());
        // show_idle=true is a harmless no-op when no layer is loaded.
        let f = comp.render(
            None,
            MouthState::Closed,
            None,
            EyeState::Open,
            &[],
            true,
            (0, 0),
        );
        assert_eq!(&f.rgba[0..4], &[0, 255, 0, 255]);
    }

    #[test]
    fn anim_driver_is_validated_fail_closed() {
        // `driver = "random_cycle"` is the supported (and only) driver.
        let dir = tempdir();
        let (cat, root) = fake_catalog(dir.path());
        fs::write(
            root.join("character.toml"),
            "[[anim]]\nname = \"worms\"\ndriver = \"random_cycle\"\ninstances = 1\nframes = 1\nfile_pattern = \"w{n}-{f}.png\"\n",
        )
        .unwrap();
        assert!(Compositor::new(cat, &root, None).is_ok());

        // A typo'd driver must fail loudly rather than silently degrade.
        let dir = tempdir();
        let (cat, root) = fake_catalog(dir.path());
        fs::write(
            root.join("character.toml"),
            "[[anim]]\nname = \"worms\"\ndriver = \"random\"\ninstances = 1\nframes = 1\nfile_pattern = \"w{n}-{f}.png\"\n",
        )
        .unwrap();
        let err = match Compositor::new(cat, &root, None) {
            Ok(_) => panic!("expected error for bad driver"),
            Err(e) => e,
        };
        assert!(
            format!("{err:#}").contains("random"),
            "error should name the bad driver: {err:#}"
        );
    }

    #[test]
    fn anim_zero_instances_or_frames_is_rejected() {
        for bad in
            ["instances = 0\nframes = 1\n", "instances = 1\nframes = 0\n"]
        {
            let dir = tempdir();
            let (cat, root) = fake_catalog(dir.path());
            fs::write(
                root.join("character.toml"),
                format!(
                    "[[anim]]\nname = \"worms\"\n{bad}file_pattern = \"w{{n}}-{{f}}.png\"\n"
                ),
            )
            .unwrap();
            assert!(
                Compositor::new(cat, &root, None).is_err(),
                "must reject: {bad}"
            );
        }
    }

    // Per-test temp dir (auto-cleaned on drop).
    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }
}
