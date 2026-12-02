"""Bundled skill scripts must also work when core runs them as programs.

A connector without an in-process executor runs each tool's script in a
subprocess: ``python <script> --flag value ...`` with the parameters as a JSON
object on stdin. Core reads one JSON result from stdout; empty output exit 0
is reported as ``{"success": true, "message": ""}``, so a script without a
program entry would report every call, failed checks included, as a success.
"""

from __future__ import annotations

import ast
import json
import os
from pathlib import Path
import subprocess
import sys
from typing import Any

from jsonschema import Draft202012Validator

from conftest import REPO_ROOT
import meshy_dcc_core
from meshy_dcc_core import skill as skill_module
from meshy_dcc_core._server.inprocess_executor import run_skill_script
from test_lookdev_turntable_skill import _standard
from test_modeling_spec_skill import _complete_scene
from test_modeling_spec_skill import _valid_spec
from test_modeling_spec_skill import _write_png

SKILLS_ROOT = REPO_ROOT / "python" / "meshy_dcc_core" / "skills"


def _entry_scripts() -> list[tuple[str, str, Path]]:
    """Every bundled tool with the script that backs it."""
    entries = []
    for skill_name in skill_module._BUNDLED_SKILL_NAMES:
        meta = meshy_dcc_core.parse_skill_md(str(SKILLS_ROOT / skill_name))
        assert meta is not None, skill_name
        for tool in meta.tools:
            if tool.source_file:
                entries.append((skill_name, tool.name, SKILLS_ROOT / skill_name / tool.source_file))
    return entries


def _has_program_entry(script: Path) -> bool:
    tree = ast.parse(script.read_text(encoding="utf-8"), filename=str(script))
    for node in tree.body:
        if not isinstance(node, ast.If) or not isinstance(node.test, ast.Compare):
            continue
        sides = [node.test.left, *node.test.comparators]
        names = {side.id for side in sides if isinstance(side, ast.Name)}
        constants = {side.value for side in sides if isinstance(side, ast.Constant)}
        if names == {"__name__"} and constants == {"__main__"}:
            return True
    return False


def test_every_bundled_entry_script_has_a_program_entry() -> None:
    entries = _entry_scripts()
    missing = sorted(f"{skill}/{script.name}" for skill, _tool, script in entries if not _has_program_entry(script))

    assert {skill for skill, _tool, _script in entries} == set(skill_module._BUNDLED_SKILL_NAMES)
    assert missing == []


def _run_as_program(script: Path, params: dict[str, Any], home: Path) -> subprocess.CompletedProcess:
    """Run ``script`` the way core's subprocess executor does."""
    flags = []
    for key, value in params.items():
        if isinstance(value, (str, int, float)):
            flags += [f"--{key.replace('_', '-')}", str(value).lower() if isinstance(value, bool) else str(value)]
    env = {
        **os.environ,
        "HOME": str(home),
        "PYTHONIOENCODING": "utf-8",
        "PYTHONUTF8": "1",
        "PYTHONPATH": os.pathsep.join(filter(None, [str(REPO_ROOT / "python"), os.environ.get("PYTHONPATH")])),
    }
    return subprocess.run(
        [sys.executable, str(script), *flags],
        input=json.dumps(params),
        capture_output=True,
        text=True,
        env=env,
        timeout=120,
        check=False,
    )


def _single_json_object(completed: subprocess.CompletedProcess) -> dict[str, Any]:
    assert completed.stdout.strip(), (completed.returncode, completed.stderr)
    result = json.loads(completed.stdout)
    assert isinstance(result, dict)
    assert isinstance(result.get("success"), bool)
    return result


def _cross_dcc_cases(tmp_path: Path) -> list[tuple[str, str, dict[str, Any]]]:
    reference = tmp_path / "reference.png"
    front = tmp_path / "front.png"
    _write_png(reference, 4, 4, (200, 10, 10))
    _write_png(front, 4, 4, (10, 10, 200))
    return [
        ("lookdev-turntable", "get_preset", {}),
        ("lookdev-turntable", "recommend_hdr_preset", {"asset_type": "vegetation"}),
        ("lookdev-turntable", "validate_stage", _standard()),
        ("modeling-spec", "get_spec_template", {"asset_name": "Crate", "linear_unit": "m"}),
        ("modeling-spec", "validate_spec", {"spec": _valid_spec(), "strict_quality": True}),
        (
            "modeling-spec",
            "validate_scene_vs_spec",
            {"spec": _valid_spec(), "scene": _complete_scene(), "stage": "final"},
        ),
        ("modeling-spec", "image_stats", {"image_path": str(reference)}),
        (
            "modeling-spec",
            "make_comparison_sheet",
            {
                "reference_path": str(reference),
                "capture_paths": [str(front)],
                "output_path": str(tmp_path / "sheet.png"),
                "tile_width": 64,
                "tile_height": 32,
                "overwrite": True,
            },
        ),
    ]


def test_cross_dcc_tools_return_their_declared_result_both_ways(tmp_path: Path) -> None:
    """Run as a program and in process, each tool returns what its output_schema declares."""
    cases = _cross_dcc_cases(tmp_path)
    declared = {
        (skill, tool) for skill, tool, _script in _entry_scripts() if skill in {"lookdev-turntable", "modeling-spec"}
    }
    assert {(skill, tool) for skill, tool, _params in cases} == declared

    for skill, tool_name, params in cases:
        meta = meshy_dcc_core.parse_skill_md(str(SKILLS_ROOT / skill))
        tool = next(item for item in meta.tools if item.name == tool_name)
        script = SKILLS_ROOT / skill / tool.source_file
        schema = tool.output_schema
        validator = Draft202012Validator(json.loads(schema) if isinstance(schema, str) else schema)

        completed = _run_as_program(script, params, tmp_path)
        as_program = _single_json_object(completed)
        in_process = run_skill_script(str(script), params)

        assert completed.returncode == 0, (tool_name, as_program)
        for result in (as_program, in_process):
            assert result["success"] is True, (tool_name, result)
            validator.validate(result)
    assert (tmp_path / "sheet.png").read_bytes().startswith(b"\x89PNG")


def test_a_failed_gate_run_as_a_program_is_reported_as_failed(tmp_path: Path) -> None:
    script = SKILLS_ROOT / "modeling-spec" / "scripts" / "validate_spec.py"

    result = _single_json_object(_run_as_program(script, {"spec": {}}, tmp_path))

    assert result["success"] is True
    assert result["context"]["passed"] is False
    assert result["message"].startswith("Modeling spec failed")
    assert result["context"]["failures"]


def test_a_refused_call_run_as_a_program_exits_1_with_its_error(tmp_path: Path) -> None:
    script = SKILLS_ROOT / "lookdev-turntable" / "scripts" / "recommend_hdr_preset.py"

    completed = _run_as_program(script, {"asset_type": "spaceship"}, tmp_path)
    result = _single_json_object(completed)

    assert completed.returncode == 1
    assert result["success"] is False
    assert "spaceship" in result["message"]
