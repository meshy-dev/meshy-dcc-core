"""Default instance-registry directory shared by the CLI, gateway and adapters."""

from __future__ import annotations

import os
from pathlib import Path

import pytest

from meshy_dcc_core import admin_sqlite_lane
import meshy_dcc_core._install_lifecycle_runtime as runtime_lifecycle

HOME_ENV = "USERPROFILE" if os.name == "nt" else "HOME"


@pytest.fixture
def clean_env(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> Path:
    """Unset every registry override and point the temp dir somewhere else."""
    for name in ("MESHY_DCC_REGISTRY_DIR", "MESHY_DCC_DATA_DIR", "MESHY_DCC_GATEWAY_ADMIN_DB"):
        monkeypatch.delenv(name, raising=False)
    temp = tmp_path / "process-tmp"
    temp.mkdir()
    for name in ("TMPDIR", "TEMP", "TMP"):
        monkeypatch.setenv(name, str(temp))
    monkeypatch.setattr("tempfile.tempdir", None)
    home = tmp_path / "home"
    home.mkdir()
    monkeypatch.setenv(HOME_ENV, str(home))
    return home


def test_default_is_under_the_user_home_not_the_temp_dir(clean_env: Path) -> None:
    assert runtime_lifecycle.default_registry_dir() == str(clean_env / ".meshy-dcc" / "registry")


def test_default_ignores_the_process_temp_dir(clean_env: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    first = runtime_lifecycle.default_registry_dir()
    other = tmp_path / "other-tmp"
    other.mkdir()
    for name in ("TMPDIR", "TEMP", "TMP"):
        monkeypatch.setenv(name, str(other))
    monkeypatch.setattr("tempfile.tempdir", None)
    assert runtime_lifecycle.default_registry_dir() == first


def test_data_dir_roots_the_default(clean_env: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    data = tmp_path / "data"
    monkeypatch.setenv("MESHY_DCC_DATA_DIR", str(data))
    assert runtime_lifecycle.default_registry_dir() == str(data / "registry")


def test_explicit_registry_dir_wins(clean_env: Path, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("MESHY_DCC_DATA_DIR", str(tmp_path / "data"))
    monkeypatch.setenv("MESHY_DCC_REGISTRY_DIR", str(tmp_path / "pinned"))
    assert runtime_lifecycle.default_registry_dir() == str(tmp_path / "pinned")


def test_relative_home_is_rejected(clean_env: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv(HOME_ENV, "relative-home")
    with pytest.raises(RuntimeError, match="MESHY_DCC_REGISTRY_DIR"):
        runtime_lifecycle.default_registry_dir()


def test_unknown_home_names_the_override(clean_env: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv(HOME_ENV)

    def no_home() -> Path:
        raise RuntimeError("Could not determine home directory.")

    monkeypatch.setattr(runtime_lifecycle.Path, "home", staticmethod(no_home))
    with pytest.raises(RuntimeError, match="MESHY_DCC_REGISTRY_DIR"):
        runtime_lifecycle.default_registry_dir()


def test_relative_data_dir_is_rejected(clean_env: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("MESHY_DCC_DATA_DIR", "relative-data")
    with pytest.raises(RuntimeError, match="MESHY_DCC_REGISTRY_DIR"):
        runtime_lifecycle.default_registry_dir()


def test_admin_db_registry_fallback_follows_the_default_registry(clean_env: Path) -> None:
    resolved = admin_sqlite_lane.resolve_admin_db_path()
    assert resolved == clean_env / ".meshy-dcc" / "registry" / admin_sqlite_lane.GATEWAY_ADMIN_SQLITE_FILENAME
