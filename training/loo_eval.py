"""Leave-one-out cross-validation over the recordings manifest.

Trains a fresh model per held-out utterance (same recipe as train.py: 100
epochs, balanced class weights) and reports per-fold accuracy, so we know the
*true* generalization of the tiny personal corpus before shipping a model.

Usage (server, from ~/viseme):
    ./venv/bin/python training/loo_eval.py data/recordings_manifest.jsonl
"""

from __future__ import annotations

import argparse
import json
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import numpy as np
import torch
import torch.nn as nn

from dataset import DatasetConfig, build_dataset
from model import VisemeNet
from train import class_weights


def train_one(
    X: np.ndarray,
    y: np.ndarray,
    classes: int,
    epochs: int,
    dev: str,
    seed: int = 0,
):
    # Seeded per fold so a rerun reproduces (init + shuffling both derive
    # from the seed).
    torch.manual_seed(seed)
    m = VisemeNet(classes=classes).to(dev)
    opt = torch.optim.Adam(m.parameters(), lr=1e-3)
    loss_fn = nn.CrossEntropyLoss(weight=class_weights(y, classes).to(dev))
    Xt, yt = torch.tensor(X), torch.tensor(y)
    gen = torch.Generator().manual_seed(seed)
    for _ in range(epochs):
        perm = torch.randperm(len(yt), generator=gen)
        for b in range(0, len(yt), 128):
            idx = perm[b : b + 128]
            bx, by = Xt[idx].to(dev), yt[idx].to(dev)
            opt.zero_grad()
            loss_fn(m(bx), by).backward()
            opt.step()
    return m


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("manifest")
    p.add_argument("--epochs", type=int, default=100)
    p.add_argument("--classes", type=int, default=10)
    p.add_argument("--augment", action="store_true",
                   help="speed-perturb x0.9/x1.1 on the train fold")
    p.add_argument("--margin-ms", type=float, default=0.0,
                   help="drop train frames this close to a phone boundary")
    p.add_argument("--tmp", default="data/_loo")
    p.add_argument("--seed", type=int, default=0)
    args = p.parse_args()

    torch.manual_seed(args.seed)
    np.random.seed(args.seed)
    os.makedirs(args.tmp, exist_ok=True)
    with open(args.manifest) as f:
        items = [json.loads(line) for line in f if line.strip()]
    dev = "cuda" if torch.cuda.is_available() else "cpu"
    cfg = DatasetConfig(
        classes=args.classes,
        augment_speeds=(0.9, 1.1) if args.augment else (),
        boundary_margin_ms=args.margin_ms,
    )
    eval_cfg = DatasetConfig(classes=args.classes)  # eval keeps all frames

    accs = []
    for held in items:
        stem = os.path.splitext(os.path.basename(held["audio"]))[0]
        train_p = os.path.join(args.tmp, "train.jsonl")
        with open(train_p, "w") as f:
            for it in items:
                if it is not held:
                    f.write(json.dumps(it) + "\n")
        X, y, _ = build_dataset(train_p, cfg)
        # build val set from the held utterance only
        held_p = os.path.join(args.tmp, "held.jsonl")
        with open(held_p, "w") as f:
            f.write(json.dumps(held) + "\n")
        Xv, yv, _ = build_dataset(held_p, eval_cfg)

        m = train_one(X, y, args.classes, args.epochs, dev, seed=args.seed)
        m.eval()
        with torch.no_grad():
            out = []
            for b in range(0, len(Xv), 512):
                out.append(
                    m(torch.tensor(Xv[b : b + 512]).to(dev)).argmax(1).cpu()
                )
            acc = (torch.cat(out) == torch.tensor(yv)).float().mean().item()
        accs.append(acc)
        print(f"held-out {stem:<12} acc {acc:.3f}  ({len(yv)} frames)")

    print(f"\nmean LOO acc: {np.mean(accs):.3f}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
