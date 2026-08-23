#!/usr/bin/env python3
"""Generate a placeholder ONNX viseme classifier for Rusty-Tuber.

Matches the contract documented in README.md:

    input:  mel     [1, context_frames, n_mels]   float32  (log-mel frames)
    output: logits  [1, classes]                  float32

Class order follows the nine visemes
`aa_ah, ee_ih, oh_ou, oo_w, mbp, fv, s_z, d_t_n, l_r`, plus an optional
trailing `rest` class when `classes == 10`.

The graph is a tiny fixed-weight network (ReduceMean over the frame axis ->
MatMul -> Add). It is a *placeholder*: it runs the full load + infer path and
varies its output with the input, but it does not recognise speech. Train a real
classifier and export it with the same input/output names (see the recipe in
README.md) to replace it.

Usage:
    python3 scripts/gen_placeholder_viseme.py --out assets/characters/baldie/viseme.onnx

Requires:  pip install onnx numpy
"""

import argparse

import numpy as np
import onnx
from onnx import TensorProto, helper, numpy_helper


def build(frames: int, mels: int, classes: int, seed: int):
    # Fixed (reproducible) weights so the placeholder behaves deterministically.
    rng = np.random.default_rng(seed)
    weight = rng.standard_normal((mels, classes)).astype(np.float32)
    bias = np.zeros((classes,), dtype=np.float32)

    mel = helper.make_tensor_value_info("mel", TensorProto.FLOAT, [1, frames, mels])
    logits = helper.make_tensor_value_info("logits", TensorProto.FLOAT, [1, classes])

    nodes = [
        helper.make_node(
            "ReduceMean", ["mel"], ["gap"], name="gap", axes=[1], keepdims=0
        ),
        helper.make_node("MatMul", ["gap", "W"], ["mm"], name="mm"),
        helper.make_node("Add", ["mm", "B"], ["logits"], name="logits"),
    ]

    inits = [
        numpy_helper.from_array(weight, name="W"),
        numpy_helper.from_array(bias, name="B"),
    ]

    graph = helper.make_graph(nodes, "viseme_placeholder", [mel], [logits], inits)
    model = helper.make_model(
        graph, producer_name="rusty-tuber", opset_imports=[helper.make_opsetid("", 13)]
    )
    model.ir_version = 8
    onnx.checker.check_model(model)
    return model


def main() -> int:
    p = argparse.ArgumentParser(description="Generate a placeholder viseme ONNX model.")
    p.add_argument("--out", default="viseme.onnx", help="output path")
    p.add_argument("--frames", type=int, default=16, help="context_frames (must match config)")
    p.add_argument("--mels", type=int, default=40, help="n_mels (must match config)")
    p.add_argument("--classes", type=int, default=10, help="9 visemes, or 10 with a rest class")
    p.add_argument("--seed", type=int, default=0, help="weight seed for reproducibility")
    args = p.parse_args()

    model = build(args.frames, args.mels, args.classes, args.seed)
    onnx.save(model, args.out)
    print(f"wrote {args.out}  (input [1,{args.frames},{args.mels}] -> [1,{args.classes}])")
    print(
        "set [viseme].model to this path and [viseme].classes/n_mels/context_frames "
        "to match, then run with [mouth].mode = \"visemes\"."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
