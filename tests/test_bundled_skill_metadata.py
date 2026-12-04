"""Metadata contract tests for official and bundled skills."""

from __future__ import annotations

from pathlib import Path
from types import SimpleNamespace

from conftest import REPO_ROOT
import meshy_dcc_core
from meshy_dcc_core import skill as skill_module
from meshy_dcc_core._server import skill_discovery

SKILL_ROOTS = [
    REPO_ROOT / "python" / "meshy_dcc_core" / "skills" / "ui-control",
    REPO_ROOT / "python" / "meshy_dcc_core" / "skills" / "dcc-diagnostics",
    REPO_ROOT / "python" / "meshy_dcc_core" / "skills" / "media",
    REPO_ROOT / "python" / "meshy_dcc_core" / "skills" / "workflow",
    REPO_ROOT / "python" / "meshy_dcc_core" / "skills" / "lookdev-turntable",
    REPO_ROOT / "python" / "meshy_dcc_core" / "skills" / "modeling-spec",
    REPO_ROOT / "python" / "meshy_dcc_core" / "skills" / "polyhaven-assets",
]

#: Bundled cross-DCC skills and the tools each one must register.
CROSS_DCC_SKILL_TOOLS = {
    "lookdev-turntable": {
        "lookdev_turntable__get_preset",
        "lookdev_turntable__recommend_hdr_preset",
        "lookdev_turntable__validate_stage",
    },
    "modeling-spec": {
        "modeling_spec__get_spec_template",
        "modeling_spec__validate_spec",
        "modeling_spec__validate_scene_vs_spec",
        "modeling_spec__make_comparison_sheet",
        "modeling_spec__image_stats",
    },
    "polyhaven-assets": {
        "polyhaven_assets__search_polyhaven_assets",
        "polyhaven_assets__list_polyhaven_files",
        "polyhaven_assets__download_polyhaven_asset",
    },
}


def test_removed_app_ui_skill_is_not_bundled() -> None:
    bundled = REPO_ROOT / "python" / "meshy_dcc_core" / "skills"

    assert (bundled / "ui-control").is_dir()
    assert not (bundled / "app-ui").exists()


def test_ui_control_metadata_uses_current_dcc_cua_scope_variables() -> None:
    tools_path = REPO_ROOT / "python" / "meshy_dcc_core" / "skills" / "ui-control" / "tools.yaml"
    content = tools_path.read_text(encoding="utf-8")

    assert "MESHY_DCC_UI_CONTROL_PROCESS_ID" in content
    assert "MESHY_DCC_UI_CONTROL_WINDOW_HANDLE" in content
    assert "MESHY_DCC_UI_CONTROL_UIA_" not in content
    assert "MESHY_DCC_APP_UI_" not in content


def test_bundled_api_keeps_root_contract_while_internal_discovery_ignores_upgrade_leftovers(
    tmp_path, monkeypatch
) -> None:
    bundled = tmp_path / "skills"
    for name in ("ui-control", "app-ui"):
        skill_dir = bundled / name
        skill_dir.mkdir(parents=True)
        (skill_dir / "SKILL.md").write_text(f"---\nname: {name}\ndescription: test\n---\n", encoding="utf-8")
    monkeypatch.setattr(skill_module, "_BUNDLED_SKILLS_DIR", bundled)
    monkeypatch.setattr(skill_discovery, "_default_skill_paths_disabled", lambda: True)
    monkeypatch.setattr(skill_discovery, "get_app_skill_paths_from_env", lambda _dcc_name: [])
    monkeypatch.setattr(skill_discovery, "get_skill_paths_from_env", lambda: [])

    public_paths = skill_module.get_bundled_skill_paths()
    owner = SimpleNamespace(_builtin_skills_dir=tmp_path / "missing", _dcc_name="unity")
    discovery_paths = skill_discovery.SkillDiscoveryController(owner).collect_skill_search_paths(
        filter_existing=True,
        include_admin_custom=False,
    )

    assert public_paths == [str(bundled)]
    assert [Path(path).name for path in discovery_paths] == ["ui-control"]


def test_core_runtime_skills_validate_clean() -> None:
    for skill_dir in SKILL_ROOTS:
        report = meshy_dcc_core.validate_skill(str(skill_dir))
        assert report.is_clean, (skill_dir, [(issue.severity, issue.message) for issue in report.issues])


def test_bundled_tool_declarations_include_execution_and_affinity() -> None:
    for skill_dir in SKILL_ROOTS:
        meta = meshy_dcc_core.parse_skill_md(str(skill_dir))
        assert meta is not None, skill_dir
        for tool in meta.tools:
            assert tool.execution in ("sync", "async"), (skill_dir, tool.name)
            assert tool.enforce_thread_affinity is True, (skill_dir, tool.name)


def test_cross_dcc_skills_are_discovered_from_the_wheel(monkeypatch) -> None:
    monkeypatch.setattr(skill_discovery, "_default_skill_paths_disabled", lambda: True)
    monkeypatch.setattr(skill_discovery, "get_app_skill_paths_from_env", lambda _dcc_name: [])
    monkeypatch.setattr(skill_discovery, "get_skill_paths_from_env", lambda: [])
    owner = SimpleNamespace(_builtin_skills_dir=REPO_ROOT / "missing", _dcc_name="blender")

    discovery_paths = skill_discovery.SkillDiscoveryController(owner).collect_skill_search_paths(
        filter_existing=True,
        include_admin_custom=False,
    )

    assert set(CROSS_DCC_SKILL_TOOLS) <= {Path(path).name for path in discovery_paths}


def test_cross_dcc_skills_register_every_tool_from_bundled_paths() -> None:
    registry = meshy_dcc_core.ToolRegistry()
    catalog = meshy_dcc_core.SkillCatalog(registry)
    catalog.set_in_process_executor(meshy_dcc_core.HostExecutionBridge().as_inprocess_executor())
    catalog.discover(extra_paths=skill_module._get_bundled_skill_discovery_paths())

    for skill_name, expected in CROSS_DCC_SKILL_TOOLS.items():
        catalog.load_skill(skill_name)
        registered = {action["name"] for action in registry.list_actions()}
        assert expected <= registered, (skill_name, sorted(expected - registered))
