"""lookdev_turntable__recommend_hdr_preset entry point."""

from __future__ import annotations

from _lookdev_preset import recommend_hdr_preset


def main(**kwargs):
    """Recommend a neutral PBR HDR profile for an asset type."""
    return recommend_hdr_preset(**kwargs)
