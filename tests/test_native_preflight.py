"""Adapter startup distinguishes an unusable extension from a lite install."""

from __future__ import annotations

import importlib
import threading
from types import ModuleType
from unittest.mock import Mock

import pytest

from meshy_dcc_core._runtime.server_factory import create_adapter_server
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
