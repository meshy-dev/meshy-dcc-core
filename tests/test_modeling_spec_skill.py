"""Tests for the bundled modeling-spec skill.

The spec tools are pure checks over caller-supplied data. The two image tools
read regular PNG files with a standard-library codec; only
``make_comparison_sheet`` writes, and only to the ``.png`` path it is given.
"""

from __future__ import annotations

from contextlib import contextmanager
import importlib.util
import os
from pathlib import Path
import struct
import sys
import zlib

import meshy_dcc_core
from meshy_dcc_core._server.inprocess_executor import run_skill_script
from meshy_dcc_core.skill_reference_docs import _handle_list
from meshy_dcc_core.skill_reference_docs import _handle_read

SKILLS_ROOT = Path(__file__).resolve().parents[1] / "python" / "meshy_dcc_core" / "skills"
SKILL_DIR = SKILLS_ROOT / "modeling-spec"
SCRIPTS = SKILL_DIR / "scripts"
PNG_SIGNATURE = b"\x89PNG\r\n\x1a\n"


@contextmanager
def _sibling_imports(scripts_dir: Path):
    """Let a script import its sibling helpers by bare name, without leaking them."""
    siblings = {path.stem for path in scripts_dir.glob("*.py")}
    saved = {name: sys.modules.pop(name) for name in siblings if name in sys.modules}
    sys.path.insert(0, str(scripts_dir))
    try:
        yield
    finally:
        sys.path.remove(str(scripts_dir))
        for name in siblings:
            sys.modules.pop(name, None)
        sys.modules.update(saved)


def load_script(name: str):
    path = SCRIPTS / f"{name}.py"
    spec = importlib.util.spec_from_file_location(f"_modeling_spec_{name}_under_test", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    with _sibling_imports(SCRIPTS):
        spec.loader.exec_module(module)
    return module


def _chunk(kind: bytes, payload: bytes) -> bytes:
    return struct.pack(">I", len(payload)) + kind + payload + struct.pack(">I", zlib.crc32(kind + payload) & 0xFFFFFFFF)


def _write_png(path: Path, width: int, height: int, rgb, *, gamma=0.45455, bit_depth: int = 8) -> None:
    sample = bytes(rgb) if bit_depth == 8 else b"".join(bytes((value, value)) for value in rgb)
    row = bytes([0]) + sample * width
    data = PNG_SIGNATURE
    data += _chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, bit_depth, 2, 0, 0, 0))
    if gamma is not None:
        data += _chunk(b"gAMA", struct.pack(">I", round(gamma * 100000)))
    data += _chunk(b"IDAT", zlib.compress(row * height))
    data += _chunk(b"IEND", b"")
    path.write_bytes(data)


def _valid_spec() -> dict:
    template = load_script("get_spec_template").main(asset_name="Scout Rotorcraft", linear_unit="cm")
    spec = template["context"]["spec"]
    spec["parts"] = [
        {
            "id": "body",
            "label": "Body",
            "required": True,
            "parent": "asset_root",
            "pivot": "center_of_mass",
            "expected_euler_characteristic": 2,
        },
        {
            "id": "rotor",
            "label": "Main rotor",
            "required": True,
            "parent": "body",
            "pivot": "rotor_axis",
            "expected_euler_characteristic": 2,
        },
    ]
    spec["never"] = ["Do not merge the rotor into the body mesh"]
    spec["proportions"] = [
        {
            "id": "rotor_to_body",
            "numerator": "rotor.diameter",
            "denominator": "body.length",
            "target": 1.2,
            "tolerance": 0.05,
        }
    ]
    spec["hierarchy"] = {
        "root": "asset_root",
        "nodes": [
            {"id": "body", "parent": "asset_root", "pivot": "center_of_mass"},
            {"id": "rotor", "parent": "body", "pivot": "rotor_axis"},
        ],
    }
    spec["materials"] = [
        {"id": "paint", "slots": ["body"], "required_channels": ["base_color", "roughness", "normal"]},
        {"id": "metal", "slots": ["rotor"], "required_channels": ["base_color", "metallic", "roughness"]},
    ]
    spec["quality_priority"] = ["silhouette", "proportions", "materials", "micro_detail"]
    spec["uncertainties"] = [{"question": "Exact tail profile", "resolution": "request_reference", "blocking": False}]
    spec["acceptance"] = {
        "stages": [
            {"id": "blockout", "checks": ["all_required_parts", "proportions"]},
            {"id": "final", "checks": ["uv_coverage", "material_bindings", "topology"]},
        ],
        "max_corrections_per_stage": 3,
        "max_total_corrections": 8,
    }
    return spec


def _complete_scene() -> dict:
    return {
        "parts": [
            {"id": "body", "parent": "asset_root", "pivot": "center_of_mass", "material_slots": ["paint"]},
            {"id": "rotor", "parent": "body", "pivot": "rotor_axis", "material_slots": ["metal"]},
        ],
        "meshes": [
            {
                "part_id": part,
                "uv_coverage": 1.0,
                "unbound_material_slots": 0,
                "non_manifold_edges": 0,
                "euler_characteristic": 2,
            }
            for part in ("body", "rotor")
        ],
        "proportions": {"rotor_to_body": 1.2},
    }


def _codes(result: dict) -> set:
    return {failure["code"] for failure in result["context"]["failures"]}


# ── Spec gate ─────────────────────────────────────────────────────────────


def test_template_and_strict_spec_gate() -> None:
    result = load_script("validate_spec").main(spec=_valid_spec(), strict_quality=True)

    assert result["success"] is True
    assert result["context"]["passed"] is True
    assert result["context"]["failures"] == []
    assert result["context"]["part_count"] == 2
    assert result["context"]["material_count"] == 2


def test_template_falls_back_to_safe_defaults() -> None:
    template = load_script("get_spec_template").main(asset_name="   ", linear_unit="parsec")["context"]

    assert template["spec"]["asset"] == {
        "name": "Untitled asset",
        "linear_unit": "cm",
        "purpose": "",
        "reference_ids": [],
    }
    assert [stage["id"] for stage in template["spec"]["acceptance"]["stages"]] == ["blockout", "final"]
    assert "validate_spec" in template["next_action"]


def test_shallow_spec_is_blocked_with_actionable_failures() -> None:
    template = load_script("get_spec_template").main(asset_name="Shallow")
    validate = load_script("validate_spec").main

    strict = validate(spec=template["context"]["spec"], strict_quality=True)
    relaxed = validate(spec=template["context"]["spec"], strict_quality=False)

    assert strict["success"] is True
    assert strict["context"]["passed"] is False
    assert {"parts_missing", "never_missing", "proportions_missing", "materials_missing"} <= _codes(strict)
    assert all(failure["remediation"] for failure in strict["context"]["failures"])
    assert relaxed["context"]["passed"] is True
    assert relaxed["context"]["strict_quality"] is False


def test_non_finite_proportion_and_incoherent_caps_are_rejected() -> None:
    spec = _valid_spec()
    spec["proportions"][0]["target"] = float("nan")
    spec["acceptance"]["max_corrections_per_stage"] = 5
    spec["acceptance"]["max_total_corrections"] = 4

    codes = _codes(load_script("validate_spec").main(spec=spec, strict_quality=True))

    assert "proportion_target_invalid" in codes
    assert "correction_caps_incoherent" in codes


def test_spec_requires_owned_topology_expectations() -> None:
    spec = _valid_spec()
    del spec["parts"][1]["expected_euler_characteristic"]

    result = load_script("validate_spec").main(spec=spec, strict_quality=True)

    assert result["context"]["passed"] is False
    assert any(
        item["code"] == "part_topology_expectation_missing" and item["path"] == "parts[1].expected_euler_characteristic"
        for item in result["context"]["failures"]
    )


def test_contradictory_hierarchy_and_material_contracts_are_rejected() -> None:
    spec = _valid_spec()
    spec["hierarchy"]["nodes"][1]["pivot"] = "tail_axis"
    spec["materials"][1]["slots"] = ["tail"]
    spec["acceptance"]["stages"][0]["checks"].append("render_turntable")

    codes = _codes(load_script("validate_spec").main(spec=spec, strict_quality=True))

    assert {
        "hierarchy_contract_mismatch",
        "material_slots_unknown",
        "parts_without_material_contract",
        "acceptance_checks_unknown",
    } <= codes


def test_hierarchy_parent_chains_must_reach_the_root() -> None:
    validate = load_script("validate_spec").main
    looped = _valid_spec()
    looped["parts"][0]["parent"] = "rotor"
    looped["hierarchy"]["nodes"][0]["parent"] = "rotor"
    self_parented = _valid_spec()
    self_parented["parts"][1]["parent"] = "rotor"
    self_parented["hierarchy"]["nodes"][1]["parent"] = "rotor"

    looped_result = validate(spec=looped, strict_quality=True)
    self_result = validate(spec=self_parented, strict_quality=True)

    assert looped_result["context"]["passed"] is False
    assert [item for item in looped_result["context"]["failures"] if item["code"] == "hierarchy_cycle"] == [
        {
            "code": "hierarchy_cycle",
            "path": "hierarchy.nodes",
            "message": "parent chains never reach the root: body, rotor",
            "remediation": "Give every part a parent chain that ends at the declared root.",
            "parts": ["body", "rotor"],
        }
    ]
    assert self_result["context"]["passed"] is False
    assert "hierarchy_cycle" in _codes(self_result)
    assert "hierarchy_cycle" not in _codes(validate(spec=_valid_spec(), strict_quality=True))


def test_non_object_spec_is_a_failed_gate() -> None:
    result = load_script("validate_spec").main(spec="not a spec")

    assert result["success"] is True
    assert result["context"]["passed"] is False
    assert _codes(result) == {"spec_invalid"}


# ── Scene gate ────────────────────────────────────────────────────────────


def test_scene_validator_catches_real_uv_and_material_defects() -> None:
    scene = _complete_scene()
    scene["parts"][1]["material_slots"] = [None]
    scene["meshes"][0]["uv_coverage"] = 0.69
    scene["meshes"][1]["unbound_material_slots"] = 1

    result = load_script("validate_scene_vs_spec").main(spec=_valid_spec(), scene=scene, stage="final")

    assert result["success"] is True
    assert result["context"]["passed"] is False
    failures = result["context"]["failures"]
    assert any(item["code"] == "uv_coverage_incomplete" and item["path"] == "meshes.body" for item in failures)
    assert any(item["code"] == "material_slot_unbound" and item["path"] == "meshes.rotor" for item in failures)
    assert any(item["code"] == "material_binding_missing" for item in failures)


def test_scene_validator_passes_complete_measured_facts() -> None:
    result = load_script("validate_scene_vs_spec").main(spec=_valid_spec(), scene=_complete_scene(), stage="final")

    assert result["context"]["passed"] is True
    assert result["context"]["failures"] == []
    assert result["context"]["checks"] == ["material_bindings", "topology", "uv_coverage"]
    assert result["context"]["measured_parts"] == 2
    assert result["context"]["measured_meshes"] == 2


def test_scene_cannot_self_author_expected_topology() -> None:
    scene = _complete_scene()
    for mesh in scene["meshes"]:
        mesh["euler_characteristic"] = 999
        mesh["expected_euler_characteristic"] = 999

    result = load_script("validate_scene_vs_spec").main(spec=_valid_spec(), scene=scene, stage="final")

    failures = result["context"]["failures"]
    assert result["context"]["passed"] is False
    mismatches = [item for item in failures if item["code"] == "euler_characteristic_mismatch"]
    assert len(mismatches) == 2
    assert all(item["expected"] == 2 for item in mismatches)
    assert sum(item["code"] == "measurement_field_forbidden" for item in failures) == 2


def test_scene_validator_reports_missing_parts_topology_and_proportions() -> None:
    validate = load_script("validate_scene_vs_spec").main
    scene = _complete_scene()
    del scene["parts"][1]
    del scene["meshes"][1]
    scene["meshes"][0]["non_manifold_edges"] = 3
    scene["proportions"] = {"rotor_to_body": 1.5}

    final = validate(spec=_valid_spec(), scene=scene, stage="final")
    blockout = validate(spec=_valid_spec(), scene=scene, stage="blockout")
    unknown = validate(spec=_valid_spec(), scene=scene, stage="lighting")

    assert {"mesh_measurement_missing", "non_manifold_topology"} <= _codes(final)
    assert {"required_part_missing", "proportion_out_of_tolerance"} <= _codes(blockout)
    assert "stage_unknown" in _codes(unknown)


# ── Review images ─────────────────────────────────────────────────────────


def test_image_stats_detects_black_white_and_gamma_mismatch(tmp_path: Path) -> None:
    stats = load_script("image_stats").main
    black = tmp_path / "black.png"
    white = tmp_path / "white.png"
    linear = tmp_path / "linear.png"
    untagged = tmp_path / "untagged.png"
    _write_png(black, 4, 4, (0, 0, 0))
    _write_png(white, 4, 4, (255, 255, 255))
    _write_png(linear, 4, 4, (128, 128, 128), gamma=1.0)
    _write_png(untagged, 4, 4, (128, 128, 128), gamma=None)

    black_result = stats(image_path=str(black), expected_color_space="srgb")
    white_result = stats(image_path=str(white), expected_color_space="srgb")
    gamma_result = stats(image_path=str(linear), expected_color_space="srgb")
    linear_result = stats(image_path=str(linear), expected_color_space="linear")
    untagged_result = stats(image_path=str(untagged), expected_color_space="srgb")

    assert black_result["context"]["is_black"] is True
    assert black_result["context"]["gamma_status"] == "valid"
    assert white_result["context"]["is_white"] is True
    assert gamma_result["context"]["gamma_status"] == "mismatch"
    assert gamma_result["context"]["gamma_broken"] is True
    assert linear_result["context"]["gamma_status"] == "valid"
    assert untagged_result["context"]["gamma_status"] == "missing"
    assert untagged_result["context"]["gamma_broken"] is False


def test_image_stats_rejects_decoded_data_larger_than_declared_dimensions(tmp_path: Path) -> None:
    oversized = tmp_path / "oversized.png"
    data = PNG_SIGNATURE
    data += _chunk(b"IHDR", struct.pack(">IIBBBBB", 1, 1, 8, 2, 0, 0, 0))
    data += _chunk(b"IDAT", zlib.compress(b"\x00" + b"\x00\x00\x00" * 1000))
    data += _chunk(b"IEND", b"")
    oversized.write_bytes(data)

    result = load_script("image_stats").main(image_path=str(oversized))

    assert result["success"] is False
    assert result["error"] == "invalid-image"


def test_image_inputs_reject_symlinks_corruption_and_unsupported_files(tmp_path: Path) -> None:
    stats = load_script("image_stats").main
    good = tmp_path / "good.png"
    _write_png(good, 2, 2, (10, 20, 30))
    link = tmp_path / "link.png"
    link.symlink_to(good)
    corrupt = tmp_path / "corrupt.png"
    data = bytearray(good.read_bytes())
    data[-5] ^= 0xFF
    corrupt.write_bytes(bytes(data))
    not_png = tmp_path / "frame.jpg"
    not_png.write_bytes(good.read_bytes())
    deep = tmp_path / "deep.png"
    _write_png(deep, 2, 2, (10, 20, 30), bit_depth=16)

    reasons = {
        name: stats(image_path=str(path))
        for name, path in {
            "link": link,
            "corrupt": corrupt,
            "not_png": not_png,
            "deep": deep,
            "missing": tmp_path / "missing.png",
        }.items()
    }

    assert stats(image_path=str(good))["success"] is True
    assert all(result["success"] is False and result["error"] == "invalid-image" for result in reasons.values())
    assert "symbolic-link" in reasons["link"]["context"]["reason"]
    assert "checksum" in reasons["corrupt"]["context"]["reason"]
    assert "only 8-bit PNG" in reasons["not_png"]["context"]["reason"]
    assert "8-bit" in reasons["deep"]["context"]["reason"]


def test_comparison_sheet_packages_images_without_scoring(tmp_path: Path) -> None:
    reference = tmp_path / "reference.png"
    front = tmp_path / "front.png"
    output = tmp_path / "comparison.png"
    _write_png(reference, 8, 4, (255, 0, 0))
    _write_png(front, 4, 8, (0, 0, 255))

    result = load_script("make_comparison_sheet").main(
        reference_path=str(reference),
        capture_paths=[str(front)],
        output_path=str(output),
        labels=["REFERENCE", "FRONT"],
        tile_width=64,
        tile_height=48,
    )
    roundtrip = load_script("image_stats").main(image_path=str(output), expected_color_space="srgb")

    assert result["success"] is True
    assert result["context"]["tile_count"] == 2
    assert result["context"]["width"] == 128
    assert result["context"]["height"] > 48
    assert result["context"]["packaged_only"] is True
    assert "score" not in result["context"]
    assert output.read_bytes().startswith(PNG_SIGNATURE)
    assert roundtrip["success"] is True
    assert roundtrip["context"]["gamma_status"] == "valid"
    assert sorted(path.name for path in tmp_path.iterdir()) == ["comparison.png", "front.png", "reference.png"]


def test_comparison_sheet_rejects_output_wider_than_its_png_contract(tmp_path: Path) -> None:
    inputs = [tmp_path / f"view-{index}.png" for index in range(9)]
    for index, path in enumerate(inputs):
        _write_png(path, 1, 1, (index, index, index))
    output = tmp_path / "too-wide.png"

    result = load_script("make_comparison_sheet").main(
        reference_path=str(inputs[0]),
        capture_paths=[str(path) for path in inputs[1:]],
        output_path=str(output),
        tile_width=1024,
        tile_height=64,
    )

    assert result["success"] is False
    assert result["error"] == "comparison-sheet-failed"
    assert "dimensions" in result["context"]["reason"]
    assert output.exists() is False


def test_max_count_comparison_sheet_roundtrips_at_dimension_boundary(tmp_path: Path) -> None:
    inputs = [tmp_path / f"view-{index}.png" for index in range(9)]
    for index, path in enumerate(inputs):
        _write_png(path, 1, 1, (index, index, index))
    output = tmp_path / "max-count.png"

    result = load_script("make_comparison_sheet").main(
        reference_path=str(inputs[0]),
        capture_paths=[str(path) for path in inputs[1:]],
        output_path=str(output),
        tile_width=910,
        tile_height=64,
    )
    roundtrip = load_script("image_stats").main(image_path=str(output))

    assert result["success"] is True
    assert result["context"]["width"] == 8190
    assert result["context"]["tile_count"] == 9
    assert roundtrip["success"] is True
    assert roundtrip["context"]["width"] == 8190


def test_comparison_sheet_never_writes_over_an_input_under_another_name(tmp_path: Path) -> None:
    """A case variant or a hard link names the same file as an input."""
    sheet = load_script("make_comparison_sheet").main
    reference = tmp_path / "case_input.png"
    front = tmp_path / "front.png"
    _write_png(reference, 2, 2, (255, 0, 0))
    _write_png(front, 2, 2, (0, 0, 255))
    reference_bytes = reference.read_bytes()
    alias = tmp_path / "alias.png"
    os.link(reference, alias)
    case_variant = tmp_path / "CASE_INPUT.PNG"
    case_insensitive = case_variant.exists()

    def make(output: Path):
        return sheet(
            reference_path=str(reference),
            capture_paths=[str(front)],
            output_path=str(output),
            tile_width=64,
            tile_height=32,
            overwrite=True,
        )

    via_link = make(alias)
    via_case = make(case_variant)

    assert via_link["success"] is False
    assert "must not replace an input image" in via_link["context"]["reason"]
    assert via_case["success"] is not case_insensitive
    if case_insensitive:
        assert "must not replace an input image" in via_case["context"]["reason"]
    assert reference.read_bytes() == reference_bytes


def test_comparison_sheet_only_replaces_what_the_caller_allowed(tmp_path: Path) -> None:
    sheet = load_script("make_comparison_sheet").main
    reference = tmp_path / "reference.png"
    front = tmp_path / "front.png"
    _write_png(reference, 2, 2, (255, 0, 0))
    _write_png(front, 2, 2, (0, 0, 255))
    reference_bytes = reference.read_bytes()
    existing = tmp_path / "sheet.png"
    existing.write_bytes(b"keep me")
    elsewhere = tmp_path / "elsewhere.png"
    elsewhere.write_bytes(b"not a target")
    link = tmp_path / "link.png"
    link.symlink_to(elsewhere)

    def make(output: Path, **extra):
        return sheet(
            reference_path=str(reference),
            capture_paths=[str(front)],
            output_path=str(output),
            tile_width=64,
            tile_height=32,
            **extra,
        )

    refused_existing = make(existing)
    refused_input = make(reference, overwrite=True)
    refused_link = make(link, overwrite=True)
    refused_suffix = make(tmp_path / "sheet.jpg")
    refused_parent = make(tmp_path / "missing" / "sheet.png")

    for refused in (refused_existing, refused_input, refused_link, refused_suffix, refused_parent):
        assert refused["success"] is False
        assert refused["error"] == "comparison-sheet-failed"
    assert existing.read_bytes() == b"keep me"
    assert reference.read_bytes() == reference_bytes
    assert elsewhere.read_bytes() == b"not a target"
    assert not (tmp_path / "missing").exists()

    replaced = make(existing, overwrite=True)

    assert replaced["success"] is True
    assert existing.read_bytes().startswith(PNG_SIGNATURE)
    assert sorted(path.name for path in tmp_path.iterdir()) == [
        "elsewhere.png",
        "front.png",
        "link.png",
        "reference.png",
        "sheet.png",
    ]


# ── Registration and dispatch ─────────────────────────────────────────────


def test_skill_contract_has_no_validation_errors() -> None:
    report = meshy_dcc_core.validate_skill(str(SKILL_DIR))

    assert report.is_clean, [(issue.severity, issue.message) for issue in report.issues]


def test_catalog_registers_every_tool() -> None:
    registry = meshy_dcc_core.ToolRegistry()
    catalog = meshy_dcc_core.SkillCatalog(registry)
    catalog.discover(extra_paths=[str(SKILLS_ROOT)])
    catalog.load_skill("modeling-spec")

    assert {
        "modeling_spec__get_spec_template",
        "modeling_spec__validate_spec",
        "modeling_spec__validate_scene_vs_spec",
        "modeling_spec__make_comparison_sheet",
        "modeling_spec__image_stats",
    } <= {action["name"] for action in registry.list_actions()}


def test_tools_run_through_the_skill_script_runner(tmp_path: Path) -> None:
    """The runner every adapter uses calls each declared script's ``main``."""
    reference = tmp_path / "reference.png"
    front = tmp_path / "front.png"
    _write_png(reference, 4, 4, (200, 10, 10))
    _write_png(front, 4, 4, (10, 10, 200))

    template = run_skill_script(str(SCRIPTS / "get_spec_template.py"), {"asset_name": "Crate"})
    spec_gate = run_skill_script(str(SCRIPTS / "validate_spec.py"), {"spec": _valid_spec()})
    scene_gate = run_skill_script(
        str(SCRIPTS / "validate_scene_vs_spec.py"),
        {"spec": _valid_spec(), "scene": _complete_scene()},
    )
    stats = run_skill_script(str(SCRIPTS / "image_stats.py"), {"image_path": str(reference)})
    sheet = run_skill_script(
        str(SCRIPTS / "make_comparison_sheet.py"),
        {
            "reference_path": str(reference),
            "capture_paths": [str(front)],
            "output_path": str(tmp_path / "sheet.png"),
            "tile_width": 64,
            "tile_height": 32,
        },
    )

    assert template["context"]["spec"]["asset"]["name"] == "Crate"
    assert spec_gate["context"]["passed"] is True
    assert scene_gate["context"]["passed"] is True
    assert stats["context"]["width"] == 4
    assert sheet["context"]["labels"] == ["REFERENCE", "VIEW 1"]
    assert "_modeling_spec_common" not in sys.modules
    assert "_modeling_spec_png" not in sys.modules


def test_runs_beside_the_verification_skill_with_the_same_script_names() -> None:
    """Same-named entry scripts in two skills must each run their own code."""
    verification = SKILLS_ROOT / "verification" / "scripts" / "validate_scene_vs_spec.py"
    verification_args = {
        "scene": {"parts": ["body"], "meshes": [{"name": "body", "uv_sets": 1, "material": "mat"}]},
        "spec": {"min_uv_coverage": 1.0, "required_materials": ["mat"]},
    }

    before = run_skill_script(str(verification), verification_args)
    ours = run_skill_script(
        str(SCRIPTS / "validate_scene_vs_spec.py"),
        {"spec": _valid_spec(), "scene": _complete_scene()},
    )
    after = run_skill_script(str(verification), verification_args)

    assert before == after
    assert before["context"]["result"]["passed"] is True
    assert ours["context"]["passed"] is True
    assert ours["context"]["checks"] == ["material_bindings", "topology", "uv_coverage"]


def test_reference_docs_are_listed_and_readable() -> None:
    meta = meshy_dcc_core.parse_skill_md(str(SKILL_DIR))
    assert meta is not None
    skills = {meta.name: meta}

    listed = _handle_list(skills, {"skill": meta.name})
    read = _handle_read(skills, {"skill": meta.name, "path": "references/GLOSSARY.md"})

    assert {item["path"] for item in listed["context"]["files"]} == {
        "references/GLOSSARY.md",
        "references/HOST_ROUTING.md",
        "references/STANDARD.md",
    }
    assert read["success"] is True
    assert read["context"]["content"].startswith("# Controlled Modeling Vocabulary")
