//! Debug helper: run the Rust viseme pipeline (MelFeatures + tract ONNX model)
//! against a real recording and print the class distribution, to check feature
//! parity with the Python `training/features.py` path.
//!
//! Set `VISEME_WAV` to point at a recording (default:
//! `~/Music/readings/test_phrase.wav`).

use rusty_tuber::config::VisemeSettings;
use rusty_tuber::protocol::Viseme;
use rusty_tuber::viseme::{
    MelFeatures, TractVisemeModel, VisemeModel, VisemePostProcessor,
};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const NAMES: [&str; 10] = [
    "aa_ah", "ee_ih", "oh_ou", "oo_w", "mbp", "fv", "s_z", "d_t_n", "l_r",
    "rest",
];

#[test]
fn ring_buffer_roundtrip() {
    use ringbuf::traits::{Consumer, Producer};
    use ringbuf::HeapRb;
    let rb: rusty_tuber::audio::SampleRing =
        std::sync::Arc::new(HeapRb::<f32>::new(1024));
    let mut prod = ringbuf::Prod::new(rb.clone());
    let mut cons = ringbuf::Cons::new(rb.clone());
    let data: Vec<f32> = (0..500).map(|i| i as f32 * 0.5).collect();
    assert_eq!(prod.push_slice(&data), 500);
    let mut out = vec![0.0f32; 1024];
    let popped = cons.pop_slice(&mut out);
    assert_eq!(popped, 500, "ring buffer must round-trip 500 samples");
    assert_eq!(&out[..500], &data[..]);
    // Capacity 1024: after pushing 500, another 500 fits (1000 total, 24 free);
    // a third 500 only pushes the 24 free slots and drops the rest.
    assert_eq!(prod.push_slice(&data), 500);
    assert_eq!(prod.push_slice(&data), 500);
    assert_eq!(prod.push_slice(&data), 24, "overflow drops samples");
}

fn read_wav_mono(path: &str) -> Vec<f32> {
    let bytes = std::fs::read(path).unwrap();
    let pos = bytes
        .windows(4)
        .position(|w| w == b"data")
        .expect("data chunk")
        + 4;
    let len =
        u32::from_le_bytes(bytes[pos..pos + 4].try_into().unwrap()) as usize;
    let pcm = &bytes[pos + 4..pos + 4 + len];
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|c| i16::from_le_bytes(*c) as f32 / 32768.0)
        .collect()
}

fn softmax_argmax(logits: &[f32], classes: usize) -> (usize, f32) {
    let n = logits.len().min(classes);
    let max = logits[..n]
        .iter()
        .copied()
        .fold(f32::NEG_INFINITY, f32::max);
    let sum: f32 = logits[..n].iter().map(|&x| (x - max).exp()).sum();
    let mut best = 0;
    let mut best_conf = 0.0f32;
    for (i, &x) in logits[..n].iter().enumerate() {
        let p = (x - max).exp() / sum;
        if p > best_conf {
            best_conf = p;
            best = i;
        }
    }
    (best, best_conf)
}

#[test]
#[ignore = "local debug helper: needs assets/characters/baldie/viseme.onnx and a recording"]
fn infer_on_recording() {
    let wav = std::env::var("VISEME_WAV").unwrap_or_else(|_| {
        let home = std::env::var("HOME").expect("$HOME");
        format!("{home}/Music/readings/test_phrase.wav")
    });
    let cfg = VisemeSettings::default();
    let model = TractVisemeModel::load(
        PathBuf::from("assets/characters/baldie/viseme.onnx").as_path(),
        cfg.context_frames,
        cfg.n_mels,
        cfg.classes,
    )
    .unwrap();
    let samples = read_wav_mono(&wav);

    let mut feats = MelFeatures::new(44100, 25.0, 10.0, 40);
    let mut context: VecDeque<Vec<f32>> =
        VecDeque::with_capacity(cfg.context_frames);
    let mut feature_buf = Vec::with_capacity(cfg.context_frames * cfg.n_mels);
    let mut counts = [0usize; 10];
    let mut confs: Vec<f32> = Vec::new();

    let mut post = VisemePostProcessor::new(&cfg);
    let t0 = Instant::now();
    let mut post_counts = [0usize; 10];
    let mut frame_idx = 0usize;

    for chunk in samples.chunks(4096) {
        for (energy, frame) in feats.process(chunk) {
            context.push_back(frame);
            while context.len() > cfg.context_frames {
                context.pop_front();
            }
            if context.len() < cfg.context_frames {
                continue;
            }
            feature_buf.clear();
            for f in &context {
                feature_buf.extend_from_slice(f);
            }
            let logits = model
                .classify(&feature_buf, cfg.context_frames, cfg.n_mels)
                .unwrap();
            let (best, conf) = softmax_argmax(&logits, cfg.classes);
            counts[best] += 1;
            confs.push(conf);

            let v = post.process(
                &logits,
                energy,
                t0 + Duration::from_millis(10 * frame_idx as u64),
            );
            if let Some(v) = v {
                post_counts
                    [Viseme::ALL.iter().position(|&x| x == v).unwrap()] += 1;
            } else {
                post_counts[9] += 1;
            }
            frame_idx += 1;
        }
    }

    confs.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let n = confs.len();
    println!(
        "softmax max-conf  min={:.3} p25={:.3} median={:.3} p75={:.3} max={:.3}",
        confs[0],
        confs[n / 4],
        confs[n / 2],
        confs[3 * n / 4],
        confs[n - 1]
    );
    let below = confs.iter().filter(|&&c| c < 0.2).count();
    println!(
        "frames below min_confidence(0.2): {below}/{n} ({:.0}%)",
        below as f32 / n as f32 * 100.0
    );

    println!("\nraw argmax distribution:");
    let total: usize = counts.iter().sum();
    for (i, &c) in counts.iter().enumerate() {
        println!("  {:<9} {:5}  {:.3}", NAMES[i], c, c as f32 / total as f32);
    }
    println!("\npost-processor output distribution:");
    let total: usize = post_counts.iter().sum();
    for (i, &c) in post_counts.iter().enumerate() {
        println!("  {:<9} {:5}  {:.3}", NAMES[i], c, c as f32 / total as f32);
    }
}
