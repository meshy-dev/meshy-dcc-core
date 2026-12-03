"""Inspect DCC namespaces exposed as Python objects rather than modules."""

from __future__ import annotations

import collections
import ctypes
import datetime
import importlib
import inspect
from pathlib import Path
import subprocess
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


@pytest.mark.parametrize(
    ("path", "expected"),
    [
        ("Sample.class_method", "class_method(value=1)"),
        ("instance.class_method", "class_method(value=1)"),
        ("instance.method", "method(value=1)"),
        ("Sample.method", "method(self, value=1)"),
        ("Sample.static_method", "static_method(value=1)"),
        ("instance.static_method", "static_method(value=1)"),
    ],
)
def test_python_method_signatures_follow_binding(monkeypatch, path, expected):
    class Sample:
        @classmethod
        def class_method(cls, value=1):
            return value

        def method(self, value=1):
            return value

        @staticmethod
        def static_method(value=1):
            return value

    module = ModuleType("binding_sdk")
    module.Sample = Sample
    module.instance = Sample()
    monkeypatch.setitem(sys.modules, module.__name__, module)

    result = introspect_signature(f"binding_sdk.{path}")

    assert result["success"]
    assert result["context"]["signature"] == expected


@pytest.mark.parametrize(
    ("qualname", "method"),
    [
        ("pathlib.Path.cwd", Path.cwd),
        ("sys.stdout.write", sys.stdout.write),
        ("sys.stdout.__str__", sys.stdout.__str__),
        ("builtins.dict.fromkeys", dict.fromkeys),
    ],
)
def test_standard_library_method_signatures_follow_binding(qualname, method):
    result = introspect_signature(qualname)

    assert result["success"]
    assert result["context"]["signature"] == f"{method.__name__}{inspect.signature(method)}"


@pytest.mark.parametrize(
    ("qualname", "constructor"),
    [("subprocess.Popen", subprocess.Popen), ("collections.ChainMap", collections.ChainMap)],
)
def test_constructor_signature_ignores_hooks_unrelated_to_signatures(qualname, constructor):
    result = introspect_signature(qualname)

    assert result["success"]
    assert result["context"]["signature"] == f"{constructor.__name__}{inspect.signature(constructor)}"


@pytest.mark.parametrize("name", ["__call__", "__eq__", "__init__", "__new__", "__signature__", "__text_signature__"])
def test_constructor_signature_skips_dynamic_descriptors(monkeypatch, name):
    def fail(_):
        pytest.fail(f"Constructor descriptor {name} was called")

    attrs = {name: property(fail)}
    if name in ("__init__", "__new__"):
        constructor = type("Constructor", (), attrs)
    else:
        metaclass = type("Metaclass", (type,), attrs)
        constructor = metaclass("Constructor", (), {})
    module = ModuleType("constructor_sdk")
    module.Constructor = constructor
    monkeypatch.setitem(sys.modules, module.__name__, module)

    result = introspect_signature("constructor_sdk.Constructor")

    assert result["success"]
    assert result["context"]["signature"] == "Constructor(...)"


@pytest.mark.parametrize(
    ("namespace", "name", "doc"),
    [
        (
            "meshy_dcc_core.server_base.DccServerBase",
            "skill_discovery",
            "Return the component that owns skill discovery and registration.",
        ),
        ("builtins.int", "real", int.real.__doc__),
        ("datetime.timedelta", "days", datetime.timedelta.days.__doc__),
    ],
)
def test_descriptor_docstrings_appear_in_signatures_and_search(namespace, name, doc):
    qualname = f"{namespace}.{name}"
    signature = introspect_signature(qualname)
    search = introspect_search(f"^{name}$", namespace)

    assert signature["success"] and search["success"]
    assert signature["context"]["doc"] == doc
    assert search["context"]["hits"] == [{"qualname": qualname, "summary": doc}]


def test_core_lazy_export_signature_after_cold_search():
    result = subprocess.run(
        [
            sys.executable,
            "-c",
            """
import meshy_dcc_core as core
from meshy_dcc_core.introspect import introspect_search, introspect_signature

assert 'introspect_eval' not in vars(core)
hits = introspect_search('^introspect_eval$', 'meshy_dcc_core')['context']['hits']
assert [hit['qualname'] for hit in hits] == ['meshy_dcc_core.introspect_eval']
assert 'introspect_eval' not in vars(core)
result = introspect_signature(hits[0]['qualname'])
assert result['success'], result
assert result['context']['signature'].startswith('introspect_eval(expression:'), result
""",
        ],
        capture_output=True,
        text=True,
        timeout=30,
    )
    assert result.returncode == 0, result.stderr


def test_other_lazy_exports_are_reported_without_loading_them(monkeypatch):
    def load(name):
        pytest.fail(f"Module hook was called for {name}")

    module = ModuleType("lazy_sdk")
    module.__all__ = ["loadable"]
    module.__getattr__ = load
    monkeypatch.setitem(sys.modules, module.__name__, module)

    hits = introspect_search("^loadable$", "lazy_sdk")["context"]["hits"]
    assert [hit["qualname"] for hit in hits] == ["lazy_sdk.loadable"]
    result = introspect_signature(hits[0]["qualname"])
    assert not result["success"]
    assert "lazy export" in result["message"]


def test_static_listing_skips_custom_dir(monkeypatch):
    class Namespace:
        visible = True

        def __dir__(self):
            pytest.fail("Custom __dir__ was called")

    module = ModuleType("custom_dir_sdk")
    module.namespace = Namespace()
    monkeypatch.setitem(sys.modules, module.__name__, module)

    assert introspect_list_module("custom_dir_sdk.namespace")["context"]["names"] == ["visible"]
    hits = introspect_search(".*", "custom_dir_sdk.namespace")["context"]["hits"]
    assert [hit["qualname"] for hit in hits] == ["custom_dir_sdk.namespace.visible"]


def test_instance_property_is_never_resolved_as_a_namespace(monkeypatch):
    class Namespace:
        @property
        def computed(self):
            """Stored property description."""
            pytest.fail("Property was called")

    module = ModuleType("descriptor_sdk")
    module.namespace = Namespace()
    monkeypatch.setitem(sys.modules, module.__name__, module)
    target = "descriptor_sdk.namespace.computed"

    for result in (
        introspect_list_module(target),
        introspect_search(".*", target),
        introspect_signature(f"{target}.child"),
    ):
        assert not result["success"]
        assert "computed on access" in result["message"]

    hits = introspect_search("^computed$", "descriptor_sdk.namespace")["context"]["hits"]
    assert hits == [{"qualname": target, "summary": "Stored property description."}]


def test_static_listing_skips_shadowed_instance_dictionary(monkeypatch):
    class Namespace:
        visible = True

        @property
        def __dict__(self):
            pytest.fail("Custom __dict__ was called")

    module = ModuleType("shadowed_dict_sdk")
    module.namespace = Namespace()
    monkeypatch.setitem(sys.modules, module.__name__, module)

    assert introspect_list_module("shadowed_dict_sdk.namespace")["context"]["names"] == ["visible"]
    hits = introspect_search(".*", "shadowed_dict_sdk.namespace")["context"]["hits"]
    assert [hit["qualname"] for hit in hits] == ["shadowed_dict_sdk.namespace.visible"]


@pytest.mark.parametrize("descriptor", [None, "__eq__", "__signature__", "__wrapped__"])
def test_callable_metadata_hooks_are_skipped(monkeypatch, descriptor):
    class DynamicCallable:
        def __call__(self):
            pytest.fail("Callable instance was called")

        def __getattr__(self, name):
            pytest.fail(f"Dynamic callable attribute {name} was accessed")

    class DescriptorCallable:
        def __call__(self):
            pytest.fail("Callable instance was called")

        @property
        def __doc__(self):
            pytest.fail("Custom __doc__ was called")

    def fail(_):
        pytest.fail(f"Callable descriptor {descriptor} was called")

    module = ModuleType("metadata_sdk")
    if descriptor is None:
        module.target = DynamicCallable()
    else:
        monkeypatch.setattr(DescriptorCallable, descriptor, property(fail), raising=False)
        module.target = DescriptorCallable()
    monkeypatch.setitem(sys.modules, module.__name__, module)

    result = introspect_signature("metadata_sdk.target")
    assert result["success"]
    assert result["context"]["signature"] == "target(...)"
    assert introspect_search("^target$", "metadata_sdk")["context"]["count"] == 1
