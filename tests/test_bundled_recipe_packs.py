"""Contract tests for the recipe packs of the bundled cross-DCC skills.

``lookdev-turntable`` and ``modeling-spec`` each ship one outcome-level recipe
in ``RECIPES.yaml``, served by ``recipes__list`` / ``recipes__get`` /
``recipes__validate`` / ``recipes__apply``. Each pack must be:

* loadable by the core recipe runtime and reachable from the skill's
  ``metadata.meshy-dcc.recipes`` key;
* published with Draft 2020-12 ``inputs_schema`` and ``output_contract``
  schemas that declare ``required`` and can actually fail;
* routed only through ``tool_routing`` or an explicit scripting fallback, with
  every ``${param}`` placeholder naming a required or defaulted input;
* carrying an ``undo`` contract with concrete rollback steps, at least three
  natural-language ``examplePrompts`` and at least one executable ``recovery``.

``validate_recipe_entry`` is the single gate for both the shipped recipes and
the mutated copies in ``NEGATIVE_CASES``, so every rule is shown to fail.
"""

from __future__ import annotations

import copy
import json
from pathlib import Path
import re
from typing import Any
from typing import Callable

from jsonschema import Draft202012Validator
from jsonschema import ValidationError
import pytest

import meshy_dcc_core
from meshy_dcc_core import yaml_loads
from meshy_dcc_core._server.inprocess_executor import run_skill_script
from meshy_dcc_core.recipes import _recipes_handle_apply
from meshy_dcc_core.recipes import _recipes_handle_validate
from meshy_dcc_core.recipes import find_recipe_entry
from meshy_dcc_core.recipes import list_recipe_entries
from meshy_dcc_core.recipes import load_recipe_pack

SKILLS_ROOT = Path(__file__).resolve().parents[1] / "python" / "meshy_dcc_core" / "skills"

UNDO_ENUM = {"single-step", "none", "manual"}

#: Recovery ``next`` values that are no-ops rather than executable steps.
NO_OP_RECOVERY = {"retry", "try again", "re-run", "rerun"}

#: ``output_contract`` keys that count as mechanically checkable evidence.
EVIDENCE_PATTERN = re.compile(r"count|sha|digest|hash|path", re.IGNORECASE)

PLACEHOLDER_PATTERN = re.compile(r"\$\{([^}]+)\}")

#: Fields the packs declare that the served recipe payload does not carry.
#: The pack file stays their source of truth (``undo`` is mirrored in
#: SKILL.md); this pins the set so a change to the payload is noticed.
PACK_ONLY_FIELDS = ["examplePrompts", "recovery", "side_effects", "undo", "undo_steps"]

_INGEST_SPEC: dict[str, Any] = {
    "spec_version": "2.0",
    "asset": {"name": "Scout Rotorcraft", "linear_unit": "cm", "purpose": "review", "reference_ids": []},
    "parts": [],
    "never": [],
    "proportions": [],
    "hierarchy": {"root": "asset_root", "nodes": []},
    "materials": [],
    "quality_priority": [],
    "uncertainties": [],
    "acceptance": {
        "stages": [
            {"id": "blockout", "checks": ["all_required_parts"]},
            {"id": "final", "checks": ["uv_coverage", "material_bindings"]},
        ],
        "max_corrections_per_stage": 3,
        "max_total_corrections": 8,
    },
}

_INGEST_SCENE: dict[str, Any] = {
    "parts": [{"id": "hull", "parent": "asset_root", "pivot": "asset_root", "material_slots": ["hull_mat"]}],
    "meshes": [
        {
            "part_id": "hull",
            "uv_coverage": 0.94,
            "unbound_material_slots": 0,
            "non_manifold_edges": 0,
            "euler_characteristic": 2,
        },
    ],
    "proportions": {},
}

_SHEET_RECEIPT: dict[str, Any] = {
    "asset_type": "hard_surface_product",
    "lighting_variant_count": 2,
    "rendered_exr_count": 2,
    "sheet_path": "/proj/lookdev/scout/scout-lighting-sheet.exr",
    "sheet_sha256": "c" * 64,
    "camera_fixed": True,
    "working_space": "ACEScg",
    "output_encoding_count": 1,
    "variants": [
        {
            "name": "studio_small_09",
            "exr_path": "/proj/lookdev/scout/variants/studio_small_09.exr",
            "exr_sha256": "a" * 64,
        },
        {
            "name": "cloudy_vondelpark",
            "exr_path": "/proj/lookdev/scout/variants/cloudy_vondelpark.exr",
            "exr_sha256": "b" * 64,
        },
    ],
}

_INGEST_RECEIPT: dict[str, Any] = {
    "asset_name": "Scout Rotorcraft",
    "normalized_linear_unit": "cm",
    "imported_mesh_count": 1,
    "source_sha256": "a" * 64,
    "report_path": "/proj/reports/scout-ingest.json",
    "report_sha256": "b" * 64,
    "unbound_material_slots": 0,
    "uv_coverage_min": 0.94,
    "spec_passed": True,
    "scene_passed": True,
    "material_bindings": [{"part_id": "hull", "material_id": "hull_mat", "bound": True}],
    "findings": [],
}


def _without(receipt: dict[str, Any], key: str) -> dict[str, Any]:
    return {name: value for name, value in receipt.items() if name != key}


#: One entry per bundled pack: its recipe, a materialized input payload, an
#: observed receipt that meets the contract, and receipts that must not.
PACKS: dict[str, dict[str, Any]] = {
    "lookdev-turntable": {
        "recipe": "lookdev_sheet",
        "required_inputs": {"asset_type", "lighting_variants", "variants_dir", "sheet_path"},
        "valid_inputs": {
            "asset_type": "hard_surface_product",
            "lighting_variants": ["studio_small_09", "cloudy_vondelpark"],
            "variants_dir": "/proj/lookdev/scout/variants",
            "sheet_path": "/proj/lookdev/scout/scout-lighting-sheet.exr",
        },
        "receipt": _SHEET_RECEIPT,
        # A sheet needs two variants to compare anything; the three STANDARD.md
        # gates are re-expressed as constants.
        "broken_receipts": [
            {**_SHEET_RECEIPT, "rendered_exr_count": 1},
            {**_SHEET_RECEIPT, "lighting_variant_count": 1},
            {**_SHEET_RECEIPT, "sheet_sha256": "not-a-digest"},
            {**_SHEET_RECEIPT, "camera_fixed": False},
            {**_SHEET_RECEIPT, "working_space": "sRGB"},
            {**_SHEET_RECEIPT, "output_encoding_count": 2},
            _without(_SHEET_RECEIPT, "rendered_exr_count"),
        ],
        # Step 0 (`get_preset`) takes no arguments; step 1 does.
        "placeholder_step": 1,
    },
    "modeling-spec": {
        "recipe": "asset_ingest",
        "required_inputs": {"source_path", "asset_name", "linear_unit", "report_path", "spec", "scene"},
        "valid_inputs": {
            "source_path": "/proj/inbox/scout.glb",
            "asset_name": "Scout Rotorcraft",
            "linear_unit": "cm",
            "report_path": "/proj/reports/scout-ingest.json",
            "spec": _INGEST_SPEC,
            "scene": _INGEST_SCENE,
        },
        "receipt": _INGEST_RECEIPT,
        # A failed gate is a valid, reportable outcome, so `spec_passed: false`
        # must pass; a receipt that measured or wrote nothing must not.
        "broken_receipts": [
            {**_INGEST_RECEIPT, "imported_mesh_count": 0},
            {**_INGEST_RECEIPT, "report_sha256": "not-a-digest"},
            {**_INGEST_RECEIPT, "source_sha256": "not-a-digest"},
            {**_INGEST_RECEIPT, "normalized_linear_unit": "parsec"},
            {**_INGEST_RECEIPT, "uv_coverage_min": 1.5},
            _without(_INGEST_RECEIPT, "uv_coverage_min"),
        ],
        "placeholder_step": 0,
    },
}

SKILLS = sorted(PACKS)


def _skill_dir(skill: str) -> Path:
    return SKILLS_ROOT / skill


def _pack_document(skill: str) -> dict[str, Any]:
    return yaml_loads((_skill_dir(skill) / "RECIPES.yaml").read_text(encoding="utf-8"))


def _recipe(skill: str) -> dict[str, Any]:
    recipes = _pack_document(skill)["recipes"]
    return next(recipe for recipe in recipes if recipe["name"] == PACKS[skill]["recipe"])


def _routed_verbs(skill: str) -> set[str]:
    return set(_pack_document(skill)["tool_routing"]["tools"])


def _skill_metadata(skill: str):
    meta = meshy_dcc_core.parse_skill_md(str(_skill_dir(skill)))
    assert meta is not None
    return meta


def _frontmatter(skill: str) -> dict[str, Any]:
    text = (_skill_dir(skill) / "SKILL.md").read_text(encoding="utf-8")
    assert text.startswith("---\n"), "SKILL.md has no YAML frontmatter"
    return yaml_loads(text[4 : text.index("\n---\n", 3)])


# ── The shared gate ───────────────────────────────────────────────────────


def _placeholder_errors(
    recipe_name: str,
    where: str,
    values: dict[str, Any],
    properties: dict[str, Any],
    required_inputs: set[str],
) -> list[str]:
    """Every ``${param}`` must name an input that is required or defaulted."""
    errors = []
    for key, value in values.items():
        if not isinstance(value, str):
            continue
        for param in PLACEHOLDER_PATTERN.findall(value):
            if param not in properties:
                errors.append(f"{recipe_name}: {where} '{key}' references unknown input '{param}'")
            elif param not in required_inputs and "default" not in (properties[param] or {}):
                errors.append(f"{recipe_name}: {where} '${{{param}}}' has no required/default")
    return errors


def validate_recipe_entry(entry: dict[str, Any], *, routed_verbs: set[str]) -> list[str]:
    """Return every acceptance violation of one recipe entry."""
    errors: list[str] = []
    name = entry.get("name") or "<unnamed>"
    schema = entry.get("inputs_schema") if isinstance(entry.get("inputs_schema"), dict) else {}
    properties = schema.get("properties") or {}
    required_inputs = set(schema.get("required") or [])

    if schema.get("type") != "object":
        errors.append(f"{name}: inputs_schema must be a Draft 2020-12 object")
    elif "required" not in schema:
        errors.append(f"{name}: inputs_schema must declare `required`")

    contract = entry.get("output_contract")
    if not isinstance(contract, dict) or contract.get("type") != "object":
        errors.append(f"{name}: output_contract must be a Draft 2020-12 object")
    else:
        if not contract.get("required"):
            errors.append(f"{name}: output_contract can never fail without `required`")
        has_evidence = any(
            EVIDENCE_PATTERN.search(key) or (isinstance(value, dict) and "const" in value)
            for key, value in (contract.get("properties") or {}).items()
        )
        if not has_evidence:
            errors.append(f"{name}: output_contract needs at least one count/hash/path/const evidence field")

    steps = entry.get("steps")
    if not isinstance(steps, list) or not steps:
        errors.append(f"{name}: steps must be a non-empty list")
        steps = []
    for step in steps:
        if not isinstance(step, dict):
            errors.append(f"{name}: step must be a mapping")
            continue
        tool = step.get("tool")
        verb = tool.split("__", 1)[1] if isinstance(tool, str) and "__" in tool else None
        if verb not in routed_verbs:
            errors.append(f"{name}: step tool '{tool}' is not declared in tool_routing")
        errors.extend(_placeholder_errors(name, "step", step.get("arguments") or {}, properties, required_inputs))

    undo = entry.get("undo")
    if undo not in UNDO_ENUM:
        errors.append(f"{name}: undo must be one of {sorted(UNDO_ENUM)}, got {undo!r}")
    undo_steps = [str(step) for step in (entry.get("undo_steps") or [])]
    if undo in {"single-step", "manual"} and not any(step.strip() for step in undo_steps):
        errors.append(f"{name}: undo={undo} requires concrete undo_steps")
    errors.extend(
        _placeholder_errors(
            name,
            "undo_step",
            {f"step_{index}": step for index, step in enumerate(undo_steps)},
            properties,
            required_inputs,
        ),
    )

    prompts = entry.get("examplePrompts") or []
    if len(prompts) < 3:
        errors.append(f"{name}: needs at least 3 examplePrompts")
    for prompt in prompts:
        if not isinstance(prompt, str) or len(prompt) < 8 or " " not in prompt:
            errors.append(f"{name}: examplePrompt is not a natural-language sentence: {prompt!r}")
        elif "__" in prompt:
            errors.append(f"{name}: examplePrompt must not list tool names: {prompt!r}")
    recoveries = entry.get("recovery") or []
    if not recoveries:
        errors.append(f"{name}: needs at least one recovery entry")
    for recovery in recoveries:
        when = str((recovery or {}).get("when") or "").strip()
        next_step = str((recovery or {}).get("next") or "").strip()
        if not when:
            errors.append(f"{name}: recovery entry has an empty `when`")
        if not next_step:
            errors.append(f"{name}: recovery entry has an empty `next`")
        elif next_step.lower() in NO_OP_RECOVERY:
            errors.append(f"{name}: recovery `next` is a no-op: {next_step!r}")
    return errors


# ── Reachable through the core recipe runtime ─────────────────────────────


@pytest.mark.parametrize("skill", SKILLS)
def test_pack_shape_matches_the_core_recipe_pack_contract(skill: str) -> None:
    """Core returns ``[]`` for a pack it cannot read, which looks like no pack at all."""
    document = _pack_document(skill)
    assert document["pack"]["name"] == skill
    assert [recipe["name"] for recipe in document["recipes"]] == [PACKS[skill]["recipe"]]
    for item in document["recipes"]:
        assert str(item.get("name") or "").strip()
        assert isinstance(item.get("steps"), list)
        assert isinstance(item.get("inputs_schema"), dict)
        assert isinstance(item.get("output_contract"), dict)


@pytest.mark.parametrize("skill", SKILLS)
def test_core_recipe_runtime_loads_the_pack(skill: str) -> None:
    loaded = load_recipe_pack(str(_skill_dir(skill) / "RECIPES.yaml"), skill_name=skill)

    assert [recipe.name for recipe in loaded] == [PACKS[skill]["recipe"]]
    assert set(loaded[0].inputs_schema["required"]) == PACKS[skill]["required_inputs"]
    assert loaded[0].output_contract["required"], "core must see a contract that can fail"
    assert len(loaded[0].steps) == 5, "the plan must stay a five-step dispatch"


@pytest.mark.parametrize("skill", SKILLS)
def test_core_lists_the_recipe_through_skill_metadata(skill: str) -> None:
    """``recipes__list`` / ``recipes__get`` resolve the pack from SKILL.md."""
    meta = _skill_metadata(skill)

    entries = list_recipe_entries(meta)
    found = find_recipe_entry(meta, PACKS[skill]["recipe"])

    assert [entry["name"] for entry in entries] == [PACKS[skill]["recipe"]]
    assert found is not None
    assert found["provenance"] == {
        "skill": skill,
        "path": str(_skill_dir(skill) / "RECIPES.yaml"),
        "format": "recipe-pack",
    }


@pytest.mark.parametrize("skill", SKILLS)
def test_recipes_validate_and_apply_accept_valid_inputs_only(skill: str) -> None:
    skills = {skill: _skill_metadata(skill)}
    recipe = PACKS[skill]["recipe"]
    valid = PACKS[skill]["valid_inputs"]
    missing_one = dict(list(valid.items())[1:])

    validated = _recipes_handle_validate(skills, {"skill": skill, "recipe": recipe, "inputs": valid})
    applied = _recipes_handle_apply(skills, {"skill": skill, "recipe": recipe, "inputs": valid})
    rejected = _recipes_handle_apply(skills, {"skill": skill, "recipe": recipe, "inputs": missing_one})

    assert validated["success"] is True, validated
    assert applied["success"] is True, applied
    assert applied["context"]["steps"] == _recipe(skill)["steps"]
    assert rejected["success"] is False


@pytest.mark.parametrize("skill", SKILLS)
def test_routed_skill_tools_are_declared_by_the_skill(skill: str) -> None:
    routing = _pack_document(skill)["tool_routing"]
    prefix = skill.replace("-", "_") + "__"
    declared = {prefix + tool.name for tool in _skill_metadata(skill).tools}

    routed = {tool for per_adapter in routing["tools"].values() for tool in per_adapter.values() if tool}
    assert routed
    assert routed <= declared
    assert set(routing["scripting_fallback"].values()) == {
        f"{adapter}_scripting__execute_python" for adapter in routing["adapters"]
    }


@pytest.mark.parametrize("skill", SKILLS)
def test_skill_frontmatter_declares_and_mirrors_the_recipe_pack(skill: str) -> None:
    meshy_dcc = _frontmatter(skill)["metadata"]["meshy-dcc"]

    assert meshy_dcc["recipes"] == "RECIPES.yaml"
    assert meshy_dcc["recipes_undo"] == {PACKS[skill]["recipe"]: _recipe(skill)["undo"]}


@pytest.mark.parametrize("skill", SKILLS)
def test_served_payload_omits_exactly_the_pack_only_fields(skill: str) -> None:
    """Core serves a fixed field set; the pack-only fields stay in the file."""
    direct = _recipe(skill)
    served = load_recipe_pack(str(_skill_dir(skill) / "RECIPES.yaml"), skill_name=skill)[0].to_dict()

    assert sorted(set(direct) - set(served)) == PACK_ONLY_FIELDS
    assert sorted(key for key in set(direct) & set(served) if direct[key] != served[key]) == []


# ── Schemas that can fail ─────────────────────────────────────────────────


@pytest.mark.parametrize("skill", SKILLS)
def test_inputs_schema_is_a_draft_2020_12_object_with_required(skill: str) -> None:
    schema = _recipe(skill)["inputs_schema"]

    Draft202012Validator.check_schema(schema)
    assert schema["type"] == "object"
    assert schema["required"]
    Draft202012Validator(schema).validate(PACKS[skill]["valid_inputs"])


@pytest.mark.parametrize("skill", SKILLS)
def test_output_contract_accepts_a_valid_receipt_and_carries_evidence(skill: str) -> None:
    contract = _recipe(skill)["output_contract"]

    Draft202012Validator.check_schema(contract)
    assert contract["type"] == "object"
    assert len(contract["required"]) > 1
    assert any(
        EVIDENCE_PATTERN.search(key) or (isinstance(value, dict) and "const" in value)
        for key, value in contract["properties"].items()
    )
    Draft202012Validator(contract).validate(PACKS[skill]["receipt"])


@pytest.mark.parametrize("skill", SKILLS)
def test_output_contract_rejects_receipts_that_prove_nothing(skill: str) -> None:
    validator = Draft202012Validator(_recipe(skill)["output_contract"])

    for broken in PACKS[skill]["broken_receipts"]:
        with pytest.raises(ValidationError):
            validator.validate(broken)


def test_ingest_contract_accepts_a_failed_gate() -> None:
    contract = _recipe("modeling-spec")["output_contract"]

    Draft202012Validator(contract).validate({**_INGEST_RECEIPT, "spec_passed": False, "scene_passed": False})


# ── Defaults the caller fills in reach the tools intact ───────────────────


def _materialized_arguments(skill: str, tool: str) -> dict[str, Any]:
    """Fill one step as SKILL.md says: the caller's input, else the schema default."""
    recipe = _recipe(skill)
    properties = recipe["inputs_schema"]["properties"]
    inputs = PACKS[skill]["valid_inputs"]
    step = next(step for step in recipe["steps"] if step["tool"] == tool)
    filled = {}
    for key, value in step["arguments"].items():
        match = PLACEHOLDER_PATTERN.fullmatch(value)
        assert match is not None, (tool, key, value)
        name = match.group(1)
        filled[key] = inputs[name] if name in inputs else properties[name]["default"]
    return filled


def test_sheet_keeps_the_lighting_recommended_for_the_asset_type() -> None:
    skill_dir = _skill_dir("lookdev-turntable")
    arguments = _materialized_arguments("lookdev-turntable", "lookdev_turntable__recommend_hdr_preset")
    kit = json.loads((skill_dir / "assets" / "reference-kit.json").read_text(encoding="utf-8"))
    preset = next(item for item in kit["asset_type_presets"] if item["asset_type"] == arguments["asset_type"])

    result = run_skill_script(str(skill_dir / "scripts" / "recommend_hdr_preset.py"), arguments)

    assert result["success"] is True, result
    assert result["context"]["profile"]["exposure_ev"] == preset["exposure_ev"]
    assert result["context"]["profile"]["white_balance_kelvin"] == preset["white_balance_kelvin"]


def test_ingest_checks_a_stage_the_template_declares() -> None:
    skill_dir = _skill_dir("modeling-spec")
    arguments = _materialized_arguments("modeling-spec", "modeling_spec__validate_scene_vs_spec")
    template = run_skill_script(str(skill_dir / "scripts" / "get_spec_template.py"), {"asset_name": "Scout Rotorcraft"})

    declared = [stage["id"] for stage in template["context"]["spec"]["acceptance"]["stages"]]

    assert arguments["stage"] in declared


# ── Routing, placeholders, undo, prompts, recovery ────────────────────────


@pytest.mark.parametrize("skill", SKILLS)
def test_steps_are_routed_or_declared_scripting_fallback(skill: str) -> None:
    routing = _pack_document(skill)["tool_routing"]
    adapters = set(routing["adapters"])

    assert set(routing["scripting_fallback"]) == adapters
    for step in _recipe(skill)["steps"]:
        verb = step["tool"].split("__", 1)[1]
        assert verb in routing["tools"], f"unrouted verb '{verb}'"
        per_adapter = routing["tools"][verb]
        assert set(per_adapter) == adapters, f"'{verb}' routing does not cover every adapter"
        for adapter in adapters:
            if per_adapter.get(adapter) is None:
                assert routing["scripting_fallback"][adapter]


@pytest.mark.parametrize("skill", SKILLS)
def test_placeholders_resolve_to_required_or_defaulted_inputs(skill: str) -> None:
    recipe = _recipe(skill)
    properties = recipe["inputs_schema"]["properties"]
    required = set(recipe["inputs_schema"]["required"])
    texts = [value for step in recipe["steps"] for value in step["arguments"].values() if isinstance(value, str)]
    texts.extend(str(step) for step in recipe["undo_steps"])

    params = [param for text in texts for param in PLACEHOLDER_PATTERN.findall(text)]
    assert params
    for param in params:
        assert param in properties, f"placeholder references unknown input '{param}'"
        assert param in required or "default" in properties[param], f"'${{{param}}}' is neither required nor defaulted"


@pytest.mark.parametrize("skill", SKILLS)
def test_recipe_declares_undo_prompts_and_recovery(skill: str) -> None:
    recipe = _recipe(skill)

    assert recipe["undo"] in UNDO_ENUM
    assert recipe["undo_steps"]
    assert len(recipe["examplePrompts"]) >= 3
    for prompt in recipe["examplePrompts"]:
        assert isinstance(prompt, str) and len(prompt) >= 8 and " " in prompt
        assert "__" not in prompt
    assert recipe["recovery"]
    for recovery in recipe["recovery"]:
        assert recovery["when"].strip()
        assert recovery["next"].strip()


# ── Every rule above must be able to fail ─────────────────────────────────


def _step_with_arguments(entry: dict[str, Any], skill: str) -> dict[str, Any]:
    return entry["steps"][PACKS[skill]["placeholder_step"]]["arguments"]


NEGATIVE_CASES: dict[str, Callable[[dict[str, Any], str], Any]] = {
    "missing_undo": lambda e, _s: e.pop("undo"),
    "undo_outside_enum": lambda e, _s: e.update(undo="maybe"),
    "undo_without_steps": lambda e, _s: e.update(undo="manual", undo_steps=[]),
    "output_contract_without_required": lambda e, _s: e["output_contract"].pop("required"),
    "output_contract_soft_success_only": lambda e, _s: e.update(
        output_contract={"type": "object", "required": ["success"], "properties": {"success": {"type": "boolean"}}},
    ),
    "inputs_schema_without_required": lambda e, _s: e["inputs_schema"].pop("required"),
    "unrouted_step_tool": lambda e, _s: e["steps"].append({"tool": f"{e['name']}__not_routed", "arguments": {}}),
    "dangling_placeholder": lambda e, s: _step_with_arguments(e, s).update(note="${not_an_input}"),
    "optional_placeholder_without_default": lambda e, s: (
        e["inputs_schema"]["properties"].update(optional_no_default={"type": "string"}),
        _step_with_arguments(e, s).update(note="${optional_no_default}"),
    ),
    "undo_step_dangling_placeholder": lambda e, _s: e.update(undo_steps=["delete ${nope}"]),
    "too_few_prompts": lambda e, _s: e.update(examplePrompts=["Check this scene"]),
    "tool_listing_prompt": lambda e, _s: e.update(
        examplePrompts=[*e["examplePrompts"][:2], f"run {e['steps'][-1]['tool']}"],
    ),
    "empty_recovery_next": lambda e, _s: e.update(recovery=[{"when": "the step fails", "next": "   "}]),
    "retry_only_recovery": lambda e, _s: e.update(recovery=[{"when": "it fails", "next": "retry"}]),
    "no_recovery": lambda e, _s: e.update(recovery=[]),
}


@pytest.mark.parametrize("skill", SKILLS)
def test_gate_accepts_the_shipped_recipes(skill: str) -> None:
    assert validate_recipe_entry(_recipe(skill), routed_verbs=_routed_verbs(skill)) == []


@pytest.mark.parametrize("case", sorted(NEGATIVE_CASES))
@pytest.mark.parametrize("skill", SKILLS)
def test_negative_cases_do_fail(skill: str, case: str) -> None:
    entry = copy.deepcopy(_recipe(skill))
    NEGATIVE_CASES[case](entry, skill)

    assert validate_recipe_entry(entry, routed_verbs=_routed_verbs(skill)), f"'{case}' was accepted by the gate"
