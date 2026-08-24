"""Train the viseme classifier and export it to ONNX.

Example (smoke test):
    python make_synthetic.py --out-dir data/synthetic
    python train.py --manifest data/synthetic/manifest.jsonl --out viseme.onnx

Example (real data):
    python train.py --manifest data/timit/manifest.jsonl --epochs 30 \
        --out viseme.onnx --classes 10

The exported ONNX matches Rusty-Tuber's contract: input ``mel`` of shape
``[1, context, n_mels]``, output ``logits`` of shape ``[1, classes]``.
``--classes 10`` keeps the ``rest`` class (recommended: the model learns
silence itself); ``--classes 9`` drops it and relies on Rusty-Tuber's RMS
silence gate. Either way it must match ``[viseme].classes`` in config.toml.
"""

from __future__ import annotations

import argparse
import os

import numpy as np
import torch
import torch.nn as nn
from torch.utils.data import DataLoader, TensorDataset

from dataset import DatasetConfig, build_dataset
from model import VisemeNet, count_parameters
from phonemes import VISEMES


def parse_args() -> argparse.Namespace:
    p = argparse.ArgumentParser(description="Train the viseme classifier.")
    p.add_argument("--manifest", required=True, help="JSONL manifest of aligned audio")
    p.add_argument("--out", default="viseme.onnx", help="ONNX output path")
    p.add_argument("--epochs", type=int, default=20)
    p.add_argument("--batch", type=int, default=128)
    p.add_argument("--lr", type=float, default=1e-3)
    p.add_argument("--context", type=int, default=16)
    p.add_argument("--mels", type=int, default=40)
    p.add_argument("--classes", type=int, default=10, choices=[9, 10])
    p.add_argument("--channels", type=int, default=64)
    p.add_argument("--dropout", type=float, default=0.0)
    p.add_argument("--sample-rate", type=int, default=44100)
    p.add_argument("--window-ms", type=float, default=25.0)
    p.add_argument("--hop-ms", type=float, default=10.0)
    p.add_argument("--max-utterances", type=int, default=0, help="cap for RAM")
    p.add_argument("--val-split", type=float, default=0.1)
    p.add_argument("--seed", type=int, default=0)
    p.add_argument("--device", default="", help="cuda / cpu (default: auto)")
    p.add_argument("--balance", action="store_true", help="weight classes by inverse frequency")
    p.add_argument("--augment", action="store_true",
                   help="speed-perturb each utterance x0.9/x1.1 (3x data)")
    p.add_argument("--margin-ms", type=float, default=0.0,
                   help="drop training frames this close to a phone boundary")
    p.add_argument("--no-check", action="store_true", help="skip onnxruntime check")
    p.add_argument("--deterministic", action="store_true",
                   help="request deterministic kernels (CUDA needs "
                        "CUBLAS_WORKSPACE_CONFIG=:4096:8)")
    return p.parse_args()


def class_weights(y: np.ndarray, classes: int) -> torch.Tensor:
    counts = np.bincount(y, minlength=classes).astype(np.float32)
    counts = np.where(counts == 0, 1.0, counts)
    return torch.tensor(counts.sum() / (classes * counts), dtype=torch.float32)


def export_onnx(model: nn.Module, context: int, mels: int, path: str) -> None:
    model.eval()
    dummy = torch.zeros(1, context, mels)
    torch.onnx.export(
        model,
        dummy,
        path,
        input_names=["mel"],
        output_names=["logits"],
        opset_version=13,
        do_constant_folding=True,
    )
    # torch 2.9+ externalises weights to a sidecar `<path>.data` file; inline
    # them back so the model ships as a single self-contained file.
    import onnx

    m = onnx.load(path, load_external_data=True)
    onnx.save(m, path, save_as_external_data=False)
    print(f"exported {path}")


def check_onnx(path: str, context: int, mels: int, classes: int) -> None:
    try:
        import onnxruntime as ort
    except ImportError:
        print("(onnxruntime not installed — skipping export check)")
        return
    sess = ort.InferenceSession(path)
    x = np.random.randn(1, context, mels).astype(np.float32)
    (out,) = sess.run(None, {"mel": x})
    assert out.shape == (1, classes), f"bad output shape {out.shape}"
    print(f"onnxruntime check OK: input {x.shape} -> {out.shape}")


def main() -> int:
    args = parse_args()
    torch.manual_seed(args.seed)
    np.random.seed(args.seed)
    if args.deterministic:
        os.environ.setdefault("CUBLAS_WORKSPACE_CONFIG", ":4096:8")
        torch.use_deterministic_algorithms(True, warn_only=True)

    device = args.device or ("cuda" if torch.cuda.is_available() else "cpu")
    print(f"device: {device}")

    cfg = DatasetConfig(
        sample_rate=args.sample_rate,
        window_ms=args.window_ms,
        hop_ms=args.hop_ms,
        n_mels=args.mels,
        context=args.context,
        classes=args.classes,
        max_utterances=args.max_utterances,
        augment_speeds=(0.9, 1.1) if args.augment else (),
        boundary_margin_ms=args.margin_ms,
    )
    X, y, utt = build_dataset(args.manifest, cfg)
    print(f"samples: {X.shape[0]}  classes: {args.classes}  "
          f"context: {args.context}  mels: {args.mels}")
    print("class distribution:", {VISEMES[i] if i < len(VISEMES) else "rest": int(c)
                                  for i, c in enumerate(np.bincount(y, minlength=args.classes))})

    # Deterministic train/val split, BY UTTERANCE: adjacent windows overlap
    # almost entirely, so a window-level random split would leak val data into
    # training (inflated val accuracy).
    utts = np.unique(utt)
    rng = np.random.default_rng(args.seed)
    rng.shuffle(utts)
    n_val_utts = max(1, int(len(utts) * args.val_split))
    val_utts = set(utts[:n_val_utts].tolist())
    val_mask = np.isin(utt, list(val_utts))
    val_idx, train_idx = np.where(val_mask)[0], np.where(~val_mask)[0]
    print(f"split by utterance: {len(train_idx)} train / {len(val_idx)} val "
          f"windows ({len(utts) - len(val_utts)} / {len(val_utts)} utterances)")

    train_ds = TensorDataset(
        torch.tensor(X[train_idx]), torch.tensor(y[train_idx])
    )
    val_ds = TensorDataset(
        torch.tensor(X[val_idx]), torch.tensor(y[val_idx])
    )
    train_dl = DataLoader(train_ds, batch_size=args.batch, shuffle=True)
    val_dl = DataLoader(val_ds, batch_size=args.batch)

    model = VisemeNet(
        n_mels=args.mels,
        context=args.context,
        classes=args.classes,
        channels=args.channels,
        dropout=args.dropout,
    ).to(device)
    print(f"parameters: {count_parameters(model)}")

    opt = torch.optim.Adam(model.parameters(), lr=args.lr)
    loss_fn = nn.CrossEntropyLoss(
        weight=class_weights(y, args.classes).to(device) if args.balance else None
    )
    # Seeded DataLoader shuffling for reproducibility.
    dl_gen = torch.Generator().manual_seed(args.seed)
    train_dl.generator = dl_gen

    # Export the BEST-validation epoch, not the last: on a tiny corpus the
    # final epoch is often the most overfit. `<out>.pt` is the checkpoint of
    # that best epoch (reloadable for fine-tuning or inspection).
    ckpt_path = os.path.splitext(args.out)[0] + ".pt"
    best_val_acc = -1.0
    best_state = None
    best_epoch = 0

    for epoch in range(1, args.epochs + 1):
        model.train()
        total, correct, loss_sum = 0, 0, 0.0
        for bx, by in train_dl:
            bx, by = bx.to(device), by.to(device)
            opt.zero_grad()
            logits = model(bx)
            loss = loss_fn(logits, by)
            loss.backward()
            opt.step()
            total += by.size(0)
            correct += (logits.argmax(1) == by).sum().item()
            loss_sum += loss.item() * by.size(0)
        train_acc = correct / max(1, total)

        model.eval()
        v_total, v_correct = 0, 0
        with torch.no_grad():
            for bx, by in val_dl:
                bx, by = bx.to(device), by.to(device)
                logits = model(bx)
                v_total += by.size(0)
                v_correct += (logits.argmax(1) == by).sum().item()
        val_acc = v_correct / max(1, v_total)
        marker = ""
        if val_acc >= best_val_acc:
            best_val_acc = val_acc
            best_epoch = epoch
            best_state = {
                k: v.detach().cpu().clone() for k, v in model.state_dict().items()
            }
            torch.save(
                {
                    "state_dict": best_state,
                    "val_acc": val_acc,
                    "epoch": epoch,
                    "args": vars(args),
                },
                ckpt_path,
            )
            marker = "  *"
        print(f"epoch {epoch:3d}  loss {loss_sum/max(1,total):.4f}  "
              f"train_acc {train_acc:.3f}  val_acc {val_acc:.3f}{marker}")

    if best_state is None:
        raise RuntimeError("no epoch trained — nothing to export")
    print(f"exporting best epoch {best_epoch} (val_acc {best_val_acc:.3f}) "
          f"from {ckpt_path}")
    model.load_state_dict(best_state)
    export_onnx(model.cpu(), args.context, args.mels, args.out)
    if not args.no_check:
        check_onnx(args.out, args.context, args.mels, args.classes)
    print("done.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
