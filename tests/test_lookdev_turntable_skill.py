"""Tests for the bundled lookdev-turntable skill.

The skill's tools are pure data: a fixed LookDev preset, an asset-type HDRI
recommendation and a host-neutral gate over measured stage facts. Nothing here
starts a DCC, opens the network or writes a file.
"""

from __future__ import annotations

from contextlib import contextmanager
import importlib.util
import json
from pathlib import Path
import sys

import meshy_dcc_core
from meshy_dcc_core._server.inprocess_executor import run_skill_script
from meshy_dcc_core.skill_reference_docs import _handle_list
from meshy_dcc_core.skill_reference_docs import _handle_read

SKILL_DIR = Path(__file__).resolve().parents[1] / "python" / "meshy_dcc_core" / "skills" / "lookdev-turntable"
SCRIPTS = SKILL_DIR / "scripts"

ASSET_TYPES = (
    "insect_macro",
    "character_creature",
    "hard_surface_product",
    "glass_translucent",
    "vegetation",
    "environment",
)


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


def _load(name: str):
    path = SCRIPTS / f"{name}.py"
    spec = importlib.util.spec_from_file_location(f"_lookdev_turntable_{name}_under_test", path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    with _sibling_imports(SCRIPTS):
        spec.loader.exec_module(module)
    return module


def _standard():
    return {
        "visible_subjects": 1,
        "subject_transform_tracks": 1,
        "lighting_transform_tracks": 1,
        "reference_transform_tracks": 0,
        "environment_transform_tracks": 1,
        "camera_transform_tracks": 0,
        "reference_camera_space": True,
        "reference_anchor": "lower-left",
        "chart_plane_view_axis_degrees": 90.0,
        "subject_width_fraction": 0.62,
        "reference_width_fraction": 0.10,
        "clearance_width_fraction": 0.09,
        "gray_linear_reflectance": 0.18,
        "material_phase_frame_count": 180,
        "lighting_phase_frame_count": 180,
        "material_phase_subject_rotation_degrees": 360.0,
        "material_phase_lighting_rotation_degrees": 0.0,
        "lighting_phase_subject_rotation_degrees": 0.0,
        "lighting_phase_lighting_rotation_degrees": 360.0,
        "linear_interpolation": True,
        "subject_material_valid": True,
        "visible_light_geometry": False,
        "native_rendered_frame_count": 360,
        "synthetic_interpolation_used": False,
        "duration_seconds": 12,
        "fps": 30,
        "output_frame_count": 360,
        "auto_exposure_enabled": False,
        "color_transform_valid": True,
        "ocio_config_id": "maya-builtin-aces-1.3",
        "working_space": "ACEScg",
        "display": "sRGB",
        "view_transform": "ACES 1.0 SDR-video",
        "output_encoding_count": 1,
        "gray_rendered_linear_luminance": 0.18,
        "highlight_clipping_fraction": 0.0,
        "color_texture_intent_valid": True,
        "data_texture_intent_valid": True,
        "chart_reference_mode": "technical_unlit",
        "chart_emission_enabled": True,
        "chart_inverse_view_calibrated": True,
        "chart_light_variant_max_rgb_delta": 0.0,
        "encoded_media_decoded_for_validation": True,
        "encoded_reference_measurement_space": "display_encoded",
        "encoded_media_has_indexed_palette": False,
        "encoded_media_shared_palette": False,
        "encoded_media_chart_and_reference_entries_reserved": False,
        "encoded_media_dither_enabled": False,
        "encoded_chart_temporal_max_rgb_delta": 0.0,
        "encoded_chart_source_max_rgb_error": 0.0,
        "reference_spheres_lit": True,
        "reference_spheres_emission_enabled": False,
        "reference_sphere_materials_valid": True,
        "chrome_reflection_visible": True,
    }


# ── Presets ───────────────────────────────────────────────────────────────


def test_preset_and_combined_turntable_pass():
    result = _load("get_preset").main()
    assert result["success"] is True
    preset = result["context"]["preset"]
    assert preset["id"] == "camera-facing-lower-left-combined-turntable"
    assert preset["timeline"]["material_inspection"]["frame_count"] == 180
    assert preset["timeline"]["lighting_inspection"]["frame_count"] == 180
    kit = result["context"]["reference_kit"]
    assert kit["id"] == "meshy-lookdev-reference-kit"
    assert [sphere["id"] for sphere in kit["spheres"]] == ["gray_18", "diffuse_white_80", "chrome_mirror"]
    assert len(kit["charts"][0]["swatches_srgb8"]) == 24
    assert len(kit["hdri_presets"]) == 9
    assert len(kit["asset_type_presets"]) == 6

    recommend = _load("recommend_hdr_preset").main
    for asset_type in ASSET_TYPES:
        profile = recommend(asset_type=asset_type)["context"]["profile"]
        assert profile["asset_type"] == asset_type
        assert profile["hdri"]["license"] == "CC0"
        assert profile["color_pipeline"]["working_space"] == "ACEScg"
        assert profile["color_pipeline"]["auto_exposure_enabled"] is False
        assert profile["pbr_validation"]["stylized_tint_allowed"] is False
        assert profile["reference_spheres"]["gray_18"]["material"]["base_color_linear"] == [0.18, 0.18, 0.18]
        assert profile["reference_spheres"]["diffuse_white_80"]["material"]["base_color_linear"] == [0.8, 0.8, 0.8]
        assert profile["reference_spheres"]["chrome_mirror"]["material"]["metallic"] == 1.0

    assert _load("validate_stage").main(**_standard())["context"]["passed"] is True


def test_each_tool_has_its_own_entry_script():
    assert _load("get_preset").main()["context"]["preset"]["id"] == "camera-facing-lower-left-combined-turntable"
    assert _load("recommend_hdr_preset").main(asset_type="insect_macro")["context"]["profile"]["asset_type"] == (
        "insect_macro"
    )

    meta = meshy_dcc_core.parse_skill_md(str(SKILL_DIR))
    assert meta is not None
    assert {tool.name: tool.source_file for tool in meta.tools} == {
        "get_preset": "scripts/get_preset.py",
        "recommend_hdr_preset": "scripts/recommend_hdr_preset.py",
        "validate_stage": "scripts/validate_stage.py",
    }


def test_recommendation_does_not_mutate_the_shared_kit():
    recommend = _load("recommend_hdr_preset").main
    first = recommend(asset_type="insect_macro", gray_linear_reflectance=0.3, ground_shadow_enabled=False)
    second = recommend(asset_type="insect_macro")["context"]["profile"]

    assert first["context"]["profile"]["reference_spheres"]["gray_18"]["material"]["base_color_linear"] == [0.3] * 3
    assert second["reference_spheres"]["gray_18"]["material"]["base_color_linear"] == [0.18, 0.18, 0.18]
    assert second["ground_shadow"]["enabled"] is True


def test_hdr_overrides_and_pbr_validation_fail_closed():
    profile = _load("recommend_hdr_preset").main(
        asset_type="insect_macro",
        hdri_id="kloofendal_overcast",
        rotation_degrees=42,
        exposure_ev=0.5,
        white_balance_kelvin=5200,
        ground_shadow_enabled=False,
        gray_linear_reflectance=0.2,
        chrome_roughness=0.08,
    )["context"]["profile"]
    assert profile["hdri_id"] == "kloofendal_overcast"
    assert profile["hdri"]["id"] == "kloofendal_overcast"
    assert profile["rotation_degrees"] == 42
    assert profile["exposure_ev"] == 0.5
    assert profile["white_balance_kelvin"] == 5200
    assert profile["color_pipeline"]["white_balance_kelvin"] == 5200
    assert profile["ground_shadow"]["enabled"] is False
    assert profile["reference_spheres"]["gray_18"]["material"]["base_color_linear"] == [0.2, 0.2, 0.2]
    assert profile["reference_spheres"]["chrome_mirror"]["material"]["roughness"] == 0.08

    wrong = _standard()
    wrong.update(
        pbr_validation_mode=True,
        stylized_tint_enabled=True,
        hdri_contains_sun=True,
        additional_sun_lights=1,
    )
    failures = _load("validate_stage").main(**wrong)["context"]["failures"]
    assert "stylized_tint_enabled must be false in PBR validation mode" in failures
    assert "additional_sun_lights must equal 0 when the HDRI contains the sun" in failures


def test_unknown_asset_type_or_hdri_is_a_tool_error():
    recommend = _load("recommend_hdr_preset").main

    unknown_asset = recommend(asset_type="spaceship")
    unknown_hdri = recommend(asset_type="vegetation", hdri_id="not_a_real_hdri")

    assert unknown_asset["success"] is False
    assert "spaceship" in unknown_asset["message"]
    assert unknown_hdri["success"] is False
    assert "not_a_real_hdri" in unknown_hdri["message"]


def test_sun_in_hdri_forbids_an_extra_sun_light():
    recommend = _load("recommend_hdr_preset").main
    with_sun = recommend(asset_type="environment")["context"]["profile"]
    without_sun = recommend(asset_type="hard_surface_product", hdri_id="studio_small_09")["context"]["profile"]

    assert with_sun["hdri"]["contains_sun"] is True
    assert with_sun["pbr_validation"]["additional_sun_allowed"] is False
    assert without_sun["pbr_validation"]["additional_sun_allowed"] is True


def test_hdri_descriptors_point_only_at_cc0_poly_haven_downloads():
    kit = json.loads((SKILL_DIR / "assets" / "reference-kit.json").read_text(encoding="utf-8"))

    for hdri in kit["hdri_presets"]:
        assert hdri["license"] == "CC0"
        assert hdri["source_url"] == f"https://polyhaven.com/a/{hdri['id']}"
        assert hdri["download_url"].startswith("https://dl.polyhaven.org/file/ph-assets/HDRIs/hdr/2k/")
    referenced = {preset["hdri_id"] for preset in kit["asset_type_presets"]}
    assert referenced <= {hdri["id"] for hdri in kit["hdri_presets"]}
    assert {preset["asset_type"] for preset in kit["asset_type_presets"]} == set(ASSET_TYPES)


# ── Stage gate ────────────────────────────────────────────────────────────


def test_camera_facing_and_render_integrity_fail_closed():
    wrong = _standard()
    wrong["chart_plane_view_axis_degrees"] = 75
    wrong["visible_light_geometry"] = True
    wrong["synthetic_interpolation_used"] = True
    result = _load("validate_stage").main(**wrong)

    assert result["success"] is True
    assert result["context"]["passed"] is False
    assert "chart_plane_view_axis_degrees must be 90 ± 1" in result["context"]["failures"]
    assert "visible_light_geometry must be false" in result["context"]["failures"]
    assert "synthetic_interpolation_used must be false" in result["context"]["failures"]


def test_ocio_and_exposure_evidence_fail_closed():
    wrong = _standard()
    wrong.update(
        ocio_config_id="",
        working_space="scene-linear Rec.709-sRGB",
        output_encoding_count=2,
        gray_rendered_linear_luminance=0.42,
        highlight_clipping_fraction=0.08,
        color_texture_intent_valid=False,
        data_texture_intent_valid=False,
    )

    failures = _load("validate_stage").main(**wrong)["context"]["failures"]
    assert "ocio_config_id must identify the active OCIO config" in failures
    assert "working_space must equal ACEScg" in failures
    assert "output_encoding_count must equal 1" in failures
    assert "gray_rendered_linear_luminance must be between 0.14 and 0.22" in failures
    assert "highlight_clipping_fraction must be at most 0.005" in failures
    assert "color_texture_intent_valid must be true" in failures
    assert "data_texture_intent_valid must be true" in failures


def test_display_reference_contract_fails_closed():
    wrong = _standard()
    wrong.update(
        chart_emission_enabled=False,
        chart_inverse_view_calibrated=False,
        chart_light_variant_max_rgb_delta=0.05,
        reference_spheres_lit=False,
        reference_spheres_emission_enabled=True,
        reference_sphere_materials_valid=False,
        chrome_reflection_visible=False,
    )

    failures = _load("validate_stage").main(**wrong)["context"]["failures"]
    assert "chart_emission_enabled must be true for technical_unlit" in failures
    assert "chart_inverse_view_calibrated must be true for technical_unlit" in failures
    assert "chart_light_variant_max_rgb_delta must be at most 2/255 for technical_unlit" in failures
    assert "reference_spheres_lit must be true" in failures
    assert "reference_spheres_emission_enabled must be false" in failures
    assert "reference_sphere_materials_valid must be true" in failures
    assert "chrome_reflection_visible must be true" in failures


def test_measured_chart_is_lit_and_non_emissive():
    validate = _load("validate_stage").main
    measured = _standard()
    measured.update(
        chart_reference_mode="measured_lit",
        chart_emission_enabled=False,
        chart_inverse_view_calibrated=False,
        chart_light_variant_max_rgb_delta=0.2,
    )
    assert validate(**measured)["context"]["passed"] is True

    measured["chart_emission_enabled"] = True
    assert validate(**measured)["context"]["failures"] == ["chart_emission_enabled must be false for measured_lit"]


def test_indexed_media_reference_palette_contract_passes():
    indexed = _standard()
    indexed.update(
        encoded_media_has_indexed_palette=True,
        encoded_media_shared_palette=True,
        encoded_media_chart_and_reference_entries_reserved=True,
        encoded_media_dither_enabled=False,
        encoded_chart_temporal_max_rgb_delta=2.0 / 255.0,
        encoded_chart_source_max_rgb_error=4.0 / 255.0,
    )

    assert _load("validate_stage").main(**indexed)["context"]["passed"] is True


def test_encoded_media_reference_contract_fails_closed():
    wrong = _standard()
    wrong.update(
        encoded_media_decoded_for_validation=False,
        encoded_reference_measurement_space="scene_linear",
        encoded_media_has_indexed_palette=True,
        encoded_media_shared_palette=False,
        encoded_media_chart_and_reference_entries_reserved=False,
        encoded_media_dither_enabled=True,
        encoded_chart_temporal_max_rgb_delta=3.0 / 255.0,
        encoded_chart_source_max_rgb_error=5.0 / 255.0,
    )

    failures = _load("validate_stage").main(**wrong)["context"]["failures"]
    assert "encoded_media_decoded_for_validation must be true" in failures
    assert "encoded_reference_measurement_space must equal display_encoded" in failures
    assert "encoded_media_shared_palette must be true for indexed media" in failures
    assert "encoded_media_chart_and_reference_entries_reserved must be true for indexed media" in failures
    assert "encoded_media_dither_enabled must be false for indexed media" in failures
    assert "encoded_chart_temporal_max_rgb_delta must be at most 2/255 for technical_unlit" in failures
    assert "encoded_chart_source_max_rgb_error must be at most 4/255" in failures


def test_missing_measurement_is_a_tool_error_not_a_pass():
    partial = _standard()
    del partial["ocio_config_id"]

    result = _load("validate_stage").main(**partial)

    assert result["success"] is False
    assert "ocio_config_id" in result["message"]


# ── Registration and dispatch ─────────────────────────────────────────────


def test_tools_yaml_registers_complete_validation_schema():
    registry = meshy_dcc_core.ToolRegistry()
    catalog = meshy_dcc_core.SkillCatalog(registry)
    catalog.discover(extra_paths=[str(SKILL_DIR.parent)])
    catalog.load_skill("lookdev-turntable")

    tools = {item["name"]: item for item in registry.list_actions()}
    assert {
        "lookdev_turntable__get_preset",
        "lookdev_turntable__recommend_hdr_preset",
        "lookdev_turntable__validate_stage",
    } <= set(tools)

    schema = tools["lookdev_turntable__validate_stage"]["input_schema"]
    if isinstance(schema, str):
        schema = json.loads(schema)
    properties = schema["properties"]
    assert len(properties) == 58
    assert len(schema["required"]) == 54
    for name in (
        "lighting_transform_tracks",
        "native_rendered_frame_count",
        "ocio_config_id",
        "gray_rendered_linear_luminance",
        "chart_reference_mode",
        "encoded_reference_measurement_space",
        "encoded_media_shared_palette",
        "encoded_chart_source_max_rgb_error",
        "reference_spheres_lit",
    ):
        assert name in properties
    assert set(schema["required"]) == set(_standard())

    recommend_schema = tools["lookdev_turntable__recommend_hdr_preset"]["input_schema"]
    if isinstance(recommend_schema, str):
        recommend_schema = json.loads(recommend_schema)
    assert recommend_schema["required"] == ["asset_type"]
    assert recommend_schema["properties"]["asset_type"]["enum"] == list(ASSET_TYPES)


def test_tools_run_through_the_skill_script_runner():
    """The runner every adapter uses calls each declared script's ``main``."""
    preset = run_skill_script(str(SCRIPTS / "get_preset.py"), {})
    profile = run_skill_script(str(SCRIPTS / "recommend_hdr_preset.py"), {"asset_type": "hard_surface_product"})
    passed = run_skill_script(str(SCRIPTS / "validate_stage.py"), _standard())
    failed = run_skill_script(str(SCRIPTS / "validate_stage.py"), {**_standard(), "fps": 24})

    assert preset["context"]["preset"]["output_frame_count"] == 360
    assert profile["context"]["profile"]["hdri_id"] == "studio_garden"
    assert passed["context"] == {"passed": True, "failures": []}
    assert failed["success"] is True
    assert failed["context"]["failures"] == ["fps must equal 30"]
    assert "_lookdev_preset" not in sys.modules


def test_reference_docs_are_listed_and_readable():
    meta = meshy_dcc_core.parse_skill_md(str(SKILL_DIR))
    assert meta is not None
    skills = {meta.name: meta}

    listed = _handle_list(skills, {"skill": meta.name})
    assert listed["success"] is True
    assert {item["path"] for item in listed["context"]["files"]} == {
        "references/HOST_ROUTING.md",
        "references/STANDARD.md",
    }

    read = _handle_read(skills, {"skill": meta.name, "path": "references/STANDARD.md"})
    assert read["success"] is True
    assert read["context"]["content"].startswith("# LookDev Turntable Standard")
