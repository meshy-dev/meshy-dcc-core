from __future__ import annotations

from pathlib import Path


def test_adds_embedded_python_prefix_to_windows_dll_search(monkeypatch, tmp_path):
    from meshy_dcc_core import _windows_dll_search as windows_dll_search

    added = []
    handle = object()
    monkeypatch.setattr(windows_dll_search.sys, "platform", "win32")
    monkeypatch.setattr(windows_dll_search.sys, "prefix", str(tmp_path))
    monkeypatch.setattr(
        windows_dll_search.os, "add_dll_directory", lambda path: added.append(path) or handle, raising=False
    )
    monkeypatch.setattr(windows_dll_search.sys, "base_prefix", str(tmp_path))
    monkeypatch.setattr(windows_dll_search.sys, "executable", str(tmp_path / "python.exe"))
    monkeypatch.delenv("MESHY_DCC_PYTHON3_DLL_DIR", raising=False)
    monkeypatch.setattr(windows_dll_search, "_DLL_DIRECTORY_HANDLES", type(windows_dll_search._DLL_DIRECTORY_HANDLES)())

    windows_dll_search.prepare_embedded_python_dll_search()

    assert added == [str(Path(tmp_path).resolve())]
    assert len(windows_dll_search._DLL_DIRECTORY_HANDLES) == 1


def test_skips_dll_search_setup_outside_windows(monkeypatch):
    from meshy_dcc_core import _windows_dll_search as windows_dll_search

    monkeypatch.setattr(windows_dll_search.sys, "platform", "linux")
    monkeypatch.setattr(windows_dll_search, "_DLL_DIRECTORY_HANDLES", type(windows_dll_search._DLL_DIRECTORY_HANDLES)())

    windows_dll_search.prepare_embedded_python_dll_search()

    assert not windows_dll_search._DLL_DIRECTORY_HANDLES


def test_registers_each_windows_dll_directory_once(monkeypatch, tmp_path):
    from meshy_dcc_core import _windows_dll_search as windows_dll_search

    prefix, base, executable_dir, override = [tmp_path / name for name in ("venv", "base", "host", "extra")]
    for directory in (prefix, base, executable_dir, override):
        directory.mkdir()

    added = {}

    def add_directory(path):
        assert path not in added
        added[path] = object()
        return added[path]

    monkeypatch.setattr(windows_dll_search.sys, "platform", "win32")
    monkeypatch.setattr(windows_dll_search.sys, "prefix", str(prefix))
    monkeypatch.setattr(windows_dll_search.sys, "base_prefix", str(base))
    monkeypatch.setattr(windows_dll_search.sys, "executable", str(executable_dir / "host.exe"))
    monkeypatch.setenv("MESHY_DCC_PYTHON3_DLL_DIR", str(override))
    monkeypatch.setattr(windows_dll_search.os, "add_dll_directory", add_directory, raising=False)
    monkeypatch.setattr(windows_dll_search, "_DLL_DIRECTORY_HANDLES", type(windows_dll_search._DLL_DIRECTORY_HANDLES)())

    windows_dll_search.prepare_embedded_python_dll_search()
    monkeypatch.setenv("MESHY_DCC_PYTHON3_DLL_DIR", str(base))
    windows_dll_search.prepare_embedded_python_dll_search()

    assert set(added) == {str(directory.resolve()) for directory in (prefix, base, executable_dir, override)}
    assert len(windows_dll_search._DLL_DIRECTORY_HANDLES) == 4
