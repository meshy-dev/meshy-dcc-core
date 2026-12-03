"""Inspect DCC namespaces exposed as Python objects rather than modules."""

from __future__ import annotations

import ctypes
import importlib
import sys
from types import ModuleType
from types import SimpleNamespace
from unittest.mock import Mock
from unittest.mock import sentinel

import pytest

from meshy_dcc_core.introspect import introspect_list_module
from meshy_dcc_core.introspect import introspect_search
from meshy_dcc_core.introspect import introspect_signature


def test_introspects_nested_attribute_namespace(monkeypatch):
    class MeshOps:
        @staticmethod
        def subdivide(cuts=1):
            """Subdivide selected edges."""

    bpy = ModuleType("bpy")
    bpy.ops = SimpleNamespace(mesh=MeshOps)
    monkeypatch.setitem(sys.modules, "bpy", bpy)

    listed = introspect_list_module("bpy.ops.mesh")
    assert listed["success"]
    assert listed["context"]["names"] == ["subdivide"]
    searched = introspect_search("subdivide", "bpy.ops.mesh")
    assert searched["context"]["hits"] == [
        {"qualname": "bpy.ops.mesh.subdivide", "summary": "Subdivide selected edges."}
    ]
    signature = introspect_signature("bpy.ops.mesh.subdivide")
    assert signature["context"]["signature"] == "subdivide(cuts=1)"


_EXPRESSION_NAMES = [
    "bpy.ops.mesh()",
    "bpy.ops.mesh.subdivide()",
    "bpy.ops().mesh.subdivide",
    "os.system('echo PWNED')",
    "bpy.ops['mesh']",
    "bpy.ops[0]",
    "__import__('os').system('id')",
    "eval('1+1')",
    "exec('import os')",
    "(lambda: 1)()",
    'f"{1+1}"',
    "bpy.ops; import os",
    "bpy.ops\nimport os",
    "bpy.ops\x00mesh",
    "",
    " ",
    ".",
    "..",
    ".bpy",
    "bpy.",
    "bpy..ops",
    " bpy.ops",
    "bpy.ops ",
]


@pytest.mark.parametrize("name", _EXPRESSION_NAMES)
def test_rejects_expression_names_before_importing(monkeypatch, name):
    import_module = Mock(side_effect=ModuleNotFoundError)
    monkeypatch.setattr(importlib, "import_module", import_module)

    for result in (introspect_list_module(name), introspect_search(".*", name), introspect_signature(name)):
        assert not result["success"]
        assert "dotted Python name" in result["message"]
    import_module.assert_not_called()


def test_namespace_does_not_fall_back_when_submodule_dependency_is_missing(monkeypatch, tmp_path):
    package = tmp_path / "example_sdk"
    package.mkdir()
    (package / "__init__.py").write_text("class ops:\n    fallback = True\n", encoding="utf-8")
    (package / "ops.py").write_text("import missing_sdk_dependency\n", encoding="utf-8")
    monkeypatch.syspath_prepend(str(tmp_path))
    monkeypatch.delitem(sys.modules, "example_sdk", raising=False)
    try:
        result = introspect_list_module("example_sdk.ops")
        assert not result["success"]
        assert "missing_sdk_dependency" in result["message"]
    finally:
        sys.modules.pop("example_sdk", None)


@pytest.mark.parametrize("loader", ["cdll", "windll"])
def test_ctypes_library_loaders_are_refused_without_loading(monkeypatch, loader):
    loaded = []

    class SpyLibrary:
        def __init__(self, name, *args, **kwargs):
            loaded.append(name)

    monkeypatch.setattr(ctypes, loader, ctypes.LibraryLoader(SpyLibrary), raising=False)
    target = f"ctypes.{loader}.meshy_probe"

    for result in (
        introspect_list_module(target),
        introspect_search(".*", target),
        introspect_signature(target),
        introspect_signature(f"{target}.symbol"),
        introspect_list_module(f"ctypes.{loader}"),
        introspect_search(".*", f"ctypes.{loader}"),
        introspect_signature(f"ctypes.{loader}"),
    ):
        assert not result["success"]
        assert "ctypes library loader" in result["message"]
    assert loaded == []


def test_attribute_hooks_do_not_run_outside_dynamic_namespaces(monkeypatch):
    calls = []

    class Hooked:
        def __init__(self):
            self.visible = "listed"

        def __getattr__(self, name):
            calls.append(name)
            return Hooked()

    sdk = ModuleType("hooked_sdk")
    sdk.hooks = Hooked()
    monkeypatch.setitem(sys.modules, "hooked_sdk", sdk)

    assert introspect_list_module("hooked_sdk.hooks")["context"]["names"] == ["visible"]
    hits = introspect_search(".*", "hooked_sdk.hooks")["context"]["hits"]
    assert [hit["qualname"] for hit in hits] == ["hooked_sdk.hooks.visible"]
    for result in (
        introspect_list_module("hooked_sdk.hooks.payload"),
        introspect_search(".*", "hooked_sdk.hooks.payload"),
        introspect_signature("hooked_sdk.hooks.payload"),
        introspect_signature("hooked_sdk.hooks.payload.run"),
    ):
        assert not result["success"]
    assert calls == []


@pytest.mark.parametrize("root", ["ops", "types"])
def test_blender_dynamic_namespaces_resolve_through_hooks(monkeypatch, root):
    def subdivide(cuts=1):
        """Subdivide selected edges."""

    class Group:
        def __getattr__(self, name):
            if name != "subdivide":
                raise AttributeError(name)
            return subdivide

        def __dir__(self):
            return ["subdivide"]

    def module_getattr(name):
        if name != "mesh":
            raise AttributeError(name)
        return Group()

    namespace = ModuleType(f"bpy.{root}")
    namespace.__getattr__ = module_getattr
    namespace.__dir__ = lambda: ["mesh"]
    bpy = ModuleType("bpy")
    setattr(bpy, root, namespace)
    monkeypatch.setitem(sys.modules, "bpy", bpy)
    monkeypatch.setitem(sys.modules, f"bpy.{root}", namespace)

    assert introspect_list_module(f"bpy.{root}")["context"]["names"] == ["mesh"]
    assert introspect_list_module(f"bpy.{root}.mesh")["context"]["names"] == ["subdivide"]
    assert introspect_search("subdiv", f"bpy.{root}.mesh")["context"]["hits"] == [
        {"qualname": f"bpy.{root}.mesh.subdivide", "summary": "Subdivide selected edges."}
    ]
    signature = introspect_signature(f"bpy.{root}.mesh.subdivide")
    assert signature["context"]["signature"] == "subdivide(cuts=1)"


def test_object_namespace_without_export_list_lists_public_names():
    known = dict(sentinel._sentinels)

    listed = introspect_list_module("unittest.mock.sentinel")
    searched = introspect_search(".*", "unittest.mock.sentinel")

    assert listed["success"] and listed["context"]["names"] == []
    assert searched["success"] and searched["context"]["hits"] == []
    assert sentinel._sentinels == known


@pytest.mark.parametrize(
    ("exported", "expected"),
    [(("alpha",), ["alpha"]), (3, ["alpha", "beta"]), (["alpha", 1], ["alpha", "beta"]), ("alpha", ["alpha", "beta"])],
)
def test_module_export_list_is_used_only_when_it_holds_names(monkeypatch, exported, expected):
    module = ModuleType("export_sdk")
    module.alpha = 1
    module.beta = 2
    module.__all__ = exported
    monkeypatch.setitem(sys.modules, "export_sdk", module)

    assert introspect_list_module("export_sdk")["context"]["names"] == expected
    hits = introspect_search(".*", "export_sdk")["context"]["hits"]
    assert [hit["qualname"] for hit in hits] == [f"export_sdk.{name}" for name in expected]
