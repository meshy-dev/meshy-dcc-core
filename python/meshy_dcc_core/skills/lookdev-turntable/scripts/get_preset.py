"""lookdev_turntable__get_preset entry point."""

from __future__ import annotations

from _lookdev_preset import get_preset


def main(**kwargs):
    """Return the standard LookDev preset and reference kit."""
    return get_preset(**kwargs)


if __name__ == "__main__":
    from meshy_dcc_core.skill import run_main

    run_main(main)
