"""The viseme classifier network.

Small enough to run in sub-millisecond on CPU via tract-onnx, large enough to
learn formant/spectral patterns. Input ``(B, context, n_mels)`` of log-mel
frames; output ``(B, classes)`` logits.
"""

from __future__ import annotations

import torch
import torch.nn as nn


class VisemeNet(nn.Module):
    def __init__(
        self,
        n_mels: int = 40,
        context: int = 16,
        classes: int = 10,  # 9 visemes + optional rest; must be 9 or 10
        channels: int = 64,
        dropout: float = 0.0,
    ):
        super().__init__()
        self.features = nn.Sequential(
            nn.Conv1d(n_mels, channels, 3, padding=1),
            nn.BatchNorm1d(channels),
            nn.ReLU(),
            nn.Conv1d(channels, channels, 3, padding=1),
            nn.BatchNorm1d(channels),
            nn.ReLU(),
        )
        self.head = nn.Sequential(
            nn.Dropout(dropout),
            nn.Linear(channels, classes),
        )

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        # x: (B, context, n_mels)
        x = x.transpose(1, 2)  # (B, n_mels, context)
        x = self.features(x)
        x = x.mean(dim=2)  # global average pool over time
        return self.head(x)


def count_parameters(model: nn.Module) -> int:
    return sum(p.numel() for p in model.parameters() if p.requires_grad)
