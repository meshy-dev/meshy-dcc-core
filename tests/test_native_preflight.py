"""Adapter startup distinguishes an unusable extension from a lite install."""

from __future__ import annotations

import base64
import hashlib
import importlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
import threading
from types import ModuleType
from unittest.mock import Mock

import pytest

import meshy_dcc_core
from meshy_dcc_core._runtime.server_factory import create_adapter_server
from meshy_dcc_core.deployment.native_core import preflight_native_core
from meshy_dcc_core.factory import create_dcc_server
from meshy_dcc_core.server_base import DccServerBase
from meshy_dcc_core.server_base import create_skill_server


@pytest.mark.parametrize("broken", [ImportError("DLL load failed"), ModuleType("meshy_dcc_core._core")])
def test_broken_extension_fails_before_creating_dispatcher(monkeypatch, broken):
    original_import = importlib.import_module

    def import_module(name, package=None):
        if name != "meshy_dcc_core._core":
            return original_import(name, package)
        if isinstance(broken, ImportError):
            raise broken
        return broken

    monkeypatch.setattr(importlib, "import_module", import_module)
    dispatcher = Mock()
    server = Mock()
    holder = [None]

    with pytest.raises(RuntimeError, match=r"meshy_dcc_core\._core.*reinstall") as failure:
        create_dcc_server(
            instance_holder=holder,
            lock=threading.Lock(),
            server_class=server,
            dispatcher_factory=dispatcher,
        )

    assert isinstance(failure.value.__cause__, (ImportError, AttributeError))
    dispatcher.assert_not_called()
    server.assert_not_called()
    assert holder == [None]


@pytest.mark.parametrize("entrypoint", [DccServerBase, create_skill_server, create_adapter_server])
def test_other_server_entrypoints_preflight_before_setup(monkeypatch, entrypoint):
    original_import = importlib.import_module
    cause = ImportError("DLL load failed")

    def import_module(name, package=None):
        if name == "meshy_dcc_core._core":
            raise cause
        return original_import(name, package)

    monkeypatch.setattr(importlib, "import_module", import_module)
    monkeypatch.setattr(DccServerBase, "_init_file_logging", Mock(side_effect=AssertionError("startup continued")))
    args = (None,) if entrypoint is DccServerBase else ("sample", None)

    with pytest.raises(RuntimeError, match=r"meshy_dcc_core\._core.*reinstall") as failure:
        entrypoint(*args)
    assert failure.value.__cause__ is cause


def _write_wheel_metadata(directory: Path, root_is_purelib: str, tag: str, version: str = "0.0.0") -> Path:
    info = directory / f"meshy_dcc_core-{version}.dist-info"
    info.mkdir(parents=True)
    (info / "WHEEL").write_text(
        f"Wheel-Version: 1.0\nGenerator: test\nRoot-Is-Purelib: {root_is_purelib}\nTag: {tag}\n",
        encoding="utf-8",
    )
    return info


def _site_without_extension(tmp_path: Path) -> Path:
    site = tmp_path / "site"
    shutil.copytree(
        Path(meshy_dcc_core.__file__).parent,
        site / "meshy_dcc_core",
        ignore=shutil.ignore_patterns("_core*.so", "_core*.pyd", "__pycache__"),
    )
    return site


def _run_preflight(*path_entries: Path) -> subprocess.CompletedProcess:
    code = "from meshy_dcc_core.deployment.native_core import preflight_native_core; preflight_native_core()"
    env = dict(os.environ, PYTHONPATH=os.pathsep.join(str(entry) for entry in path_entries))
    return subprocess.run(
        [sys.executable, "-c", code],
        cwd=str(path_entries[0]),
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )


def test_native_wheel_without_extension_asks_for_reinstall(tmp_path):
    site = _site_without_extension(tmp_path)
    _write_wheel_metadata(site, "false", "cp38-abi3-win_amd64")

    result = _run_preflight(site)

    assert result.returncode != 0
    assert "native Meshy DCC Core wheel is damaged" in result.stderr
    assert "Reinstall the native wheel" in result.stderr
    assert "ModuleNotFoundError" in result.stderr


def test_lite_wheel_ignores_native_metadata_from_other_installs(tmp_path):
    site = _site_without_extension(tmp_path)
    _write_wheel_metadata(site, "true", "py3-none-any")
    _write_wheel_metadata(tmp_path / "other", "false", "cp38-abi3-win_amd64")

    result = _run_preflight(site, tmp_path / "other")

    assert result.returncode == 0, result.stderr


@pytest.mark.parametrize(("current_native", "include_lite"), [(False, True), (True, True), (False, False)])
def test_preflight_uses_matching_wheel_metadata_in_same_site(tmp_path, current_native, include_lite):
    site = _site_without_extension(tmp_path)
    native = _write_wheel_metadata(site, "false", "cp38-abi3-win_amd64", version="0.2.3")
    infos = [native]
    if include_lite:
        infos.append(_write_wheel_metadata(site, "true", "py3-none-any", version="0.2.4"))
    source = "meshy_dcc_core/__init__.py"
    current = (site / source).read_bytes()
    for info in infos:
        matches = (info == native) == current_native
        content = current if matches else b"previous package contents"
        digest = base64.urlsafe_b64encode(hashlib.sha256(content).digest()).decode("ascii").rstrip("=")
        (info / "RECORD").write_text(f"{source},sha256={digest},{len(content)}\n", encoding="utf-8")

    result = _run_preflight(site)

    if current_native:
        assert result.returncode != 0
        assert "native Meshy DCC Core wheel is damaged" in result.stderr
    else:
        assert result.returncode == 0, result.stderr


def test_preflight_without_package_file_allows_lite_install(monkeypatch):
    monkeypatch.setattr(meshy_dcc_core, "__file__", None)
    missing = ModuleNotFoundError(name="meshy_dcc_core._core")
    monkeypatch.setattr(importlib, "import_module", Mock(side_effect=missing))

    preflight_native_core()


def test_preflight_ignores_invalid_wheel_metadata_encoding(tmp_path):
    site = _site_without_extension(tmp_path)
    info = _write_wheel_metadata(site, "true", "py3-none-any")
    (info / "WHEEL").write_bytes(b"\xff\xfe")

    result = _run_preflight(site)

    assert result.returncode == 0, result.stderr
