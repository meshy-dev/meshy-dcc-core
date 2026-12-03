"""Inspect DCC namespaces exposed as Python objects rather than modules."""

from __future__ import annotations

import importlib
import sys
from types import ModuleType
from types import SimpleNamespace
from unittest.mock import Mock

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


@pytest.mark.parametrize("name", ["bpy.ops.mesh()", "bpy.ops['mesh']", "__import__('bpy').ops"])
def test_rejects_expression_names_before_importing(monkeypatch, name):
    import_module = Mock(side_effect=ModuleNotFoundError)
    monkeypatch.setattr(importlib, "import_module", import_module)

    for result in (introspect_list_module(name), introspect_search(".*", name), introspect_signature(name)):
        assert not result["success"]
        assert "dotted Python name" in result["message"]
    import_module.assert_not_called()
