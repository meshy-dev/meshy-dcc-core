"""Regression tests for workspace dependency ownership."""

from __future__ import annotations

from pathlib import Path
import re

_ROOT = Path(__file__).resolve().parents[1]
# The CLI crate is plain `meshy-dcc`; every other internal crate is `meshy-dcc-*`.
_INTERNAL_NAME = re.compile(r'^name\s*=\s*"(meshy-dcc(?:-[^"]+)?)"', re.MULTILINE)
_DEPENDENCY_LINE = re.compile(r"^(meshy-dcc(?:-[a-z0-9-]+)?)\s*=\s*\{([^\n]+)\}", re.MULTILINE)
_SHARED_THIRD_PARTY = {
    "axum",
    "futures",
    "http",
    "rand",
    "sha2",
    "tempfile",
    "tower",
    "tower-http",
}
_DEFAULT_FEATURE_EXCEPTIONS = {
    ("meshy-dcc", "meshy-dcc-server"),
    ("meshy-dcc", "meshy-dcc-sidecar"),
    ("meshy-dcc-gateway", "meshy-dcc-cloud"),
    ("meshy-dcc-gateway", "meshy-dcc-db"),
    ("meshy-dcc-gateway", "meshy-dcc-lifecycle"),
    ("meshy-dcc-gateway", "meshy-dcc-skills"),
    ("meshy-dcc-gateway-admin", "meshy-dcc-db"),
    ("meshy-dcc-server", "meshy-dcc-http"),
    ("meshy-dcc-server", "meshy-dcc-sidecar"),
    ("meshy-dcc-webapp-bridge", "meshy-dcc-cloud"),
}
_WEBAPP_BRIDGE = "meshy-dcc-webapp-bridge"
# Only the CLI and the server binary serve the Meshy website's `/webapp/v1`
# entry point; each registers it once at startup. Libraries, the Python wheel
# included, never depend on it.
_WEBAPP_BRIDGE_USERS = {"meshy-dcc", "meshy-dcc-server"}
_WEBAPP_BRIDGE_REGISTRATIONS = {"crates/meshy-dcc/src/main.rs", "crates/meshy-dcc-server/src/main.rs"}
# A dependency line, a renamed dependency, or a `[dependencies.<name>]` table.
_WEBAPP_BRIDGE_DEPENDENCY = re.compile(
    rf"^(?:{_WEBAPP_BRIDGE}\s*=|[a-z0-9_-]+\s*=\s*\{{[^\n]*package\s*=\s*\"{_WEBAPP_BRIDGE}\""
    rf"|\[(?:target\.[^\]]+\.)?(?:dev-|build-)?dependencies\.{_WEBAPP_BRIDGE}\])",
    re.MULTILINE,
)


def _excluded_workspace_crates() -> set[str]:
    root_manifest = (_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    workspace_section = root_manifest.split("[workspace]", 1)[1].split("[workspace.", 1)[0]
    match = re.search(r"(?ms)^exclude\s*=\s*\[(.*?)\]", workspace_section)
    if not match:
        return set()
    return {Path(entry).name for entry in re.findall(r'"([^"]+)"', match.group(1))}


def _workspace_crate_manifests() -> list[Path]:
    excluded = _excluded_workspace_crates()
    return [
        manifest
        for manifest in sorted((_ROOT / "crates").glob("meshy-dcc*/Cargo.toml"))
        if manifest.parent.name not in excluded
    ]


def _workspace_dependency_names() -> set[str]:
    root_manifest = (_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    section = root_manifest.split("[workspace.dependencies]", 1)[1].split("[workspace.lints", 1)[0]
    return {match.group(1) for match in re.finditer(r"^(meshy-dcc(?:-[a-z0-9-]+)?)\s*=", section, re.MULTILINE)}


def test_every_internal_crate_has_a_workspace_dependency() -> None:
    workspace_dependencies = _workspace_dependency_names()
    crate_names = set()
    for manifest in _workspace_crate_manifests():
        match = _INTERNAL_NAME.search(manifest.read_text(encoding="utf-8"))
        assert match is not None, manifest
        crate_names.add(match.group(1))
    assert crate_names - workspace_dependencies == set()


def test_internal_paths_are_only_used_to_disable_workspace_defaults() -> None:
    exceptions = set()
    for manifest in _workspace_crate_manifests():
        crate_name = _INTERNAL_NAME.search(manifest.read_text(encoding="utf-8")).group(1)
        text = manifest.read_text(encoding="utf-8")
        for match in _DEPENDENCY_LINE.finditer(text):
            dependency, declaration = match.groups()
            if 'path = "../meshy-dcc-' not in declaration:
                continue
            assert "default-features = false" in declaration
            exceptions.add((crate_name, dependency))
    assert exceptions == _DEFAULT_FEATURE_EXCEPTIONS


def test_shared_third_party_dependencies_are_inherited() -> None:
    direct = []
    for manifest in _workspace_crate_manifests():
        text = manifest.read_text(encoding="utf-8")
        for name in _SHARED_THIRD_PARTY:
            match = re.search(rf"^{re.escape(name)}\s*=\s*(.+)$", text, re.MULTILINE)
            if match and "workspace = true" not in match.group(1):
                direct.append(f"{manifest.parent.name}:{name}")
    assert direct == []


def test_removed_manifest_noops_do_not_return() -> None:
    root_manifest = (_ROOT / "Cargo.toml").read_text(encoding="utf-8")
    lib_section = root_manifest.split("[lib]", 1)[1].split("[dependencies]", 1)[0]
    assert "required-features" not in lib_section

    server_manifest = (_ROOT / "crates/meshy-dcc-server/Cargo.toml").read_text(encoding="utf-8")
    assert not re.search(r"^tunnel-agent\s*=", server_manifest, re.MULTILINE)


def test_only_the_binaries_depend_on_the_webapp_bridge() -> None:
    root_manifest = _ROOT / "Cargo.toml"
    users = set()
    for manifest in [root_manifest, *(_ROOT / "crates").glob("meshy-dcc*/Cargo.toml")]:
        text = manifest.read_text(encoding="utf-8")
        if manifest == root_manifest:
            # The workspace dependency table declares the crate for members to use.
            table = text.split("[workspace.dependencies]", 1)[1].split("[workspace.lints", 1)[0]
            text = text.replace(table, "")
        if _WEBAPP_BRIDGE_DEPENDENCY.search(text):
            users.add(_INTERNAL_NAME.search(text).group(1))
    assert users == _WEBAPP_BRIDGE_USERS

    bridge_dir = _ROOT / "crates" / _WEBAPP_BRIDGE
    referencing = {
        source.relative_to(_ROOT).as_posix()
        for source in (_ROOT / "crates").glob("*/src/**/*.rs")
        if bridge_dir not in source.parents and "meshy_dcc_webapp_bridge" in source.read_text(encoding="utf-8")
    }
    assert referencing == _WEBAPP_BRIDGE_REGISTRATIONS
