"""Shared loader and invariants for the Python support contract."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

CONTRACT_RELATIVE_PATH = Path("compatibility") / "python.json"


class ContractError(ValueError):
    """Raised when the Python support contract is malformed."""


def repository_root() -> Path:
    """Return the repository root for scripts executed from any directory."""
    return Path(__file__).resolve().parents[2]


def load_contract(root: Path | None = None) -> dict[str, Any]:
    """Load and validate the machine-readable Python support contract."""
    repo_root = Path(root) if root is not None else repository_root()
    path = repo_root / CONTRACT_RELATIVE_PATH
    try:
        contract = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise ContractError(f"cannot load {path}: {exc}") from exc
    validate_contract(contract)
    return contract


def validate_contract(contract: dict[str, Any]) -> None:
    """Validate internal relationships before consumers use the contract."""
    if contract.get("schema_version") != 2:
        raise ContractError("schema_version must be 2")

    try:
        support = contract["support"]
        build = contract["build"]
        smoke = contract["runtime_smoke"]
        distributions = contract["distributions"]
        optional_dependencies = contract["optional_dependencies"]
        wheel_profiles = contract["wheel_profiles"]
        projections = contract["projections"]
        versions = support["tested_versions"]
        minimum = support["minimum_python"]
        maximum = support["maximum_tested_python"]
    except (KeyError, TypeError) as exc:
        raise ContractError(f"missing required contract field: {exc}") from exc

    if minimum != "3.9":
        raise ContractError("schema_version 2 requires Python 3.9 as the minimum baseline")
    if not versions or versions[0] != minimum or versions[-1] != maximum:
        raise ContractError("tested_versions must span minimum_python through maximum_tested_python")
    if len(versions) != len(set(versions)):
        raise ContractError("tested_versions must not contain duplicates")
    try:
        minimum_minor = int(minimum.split(".")[1])
        maximum_minor = int(maximum.split(".")[1])
    except (IndexError, ValueError) as exc:
        raise ContractError("Python support versions must use major.minor form") from exc
    expected_versions = [f"3.{minor}" for minor in range(minimum_minor, maximum_minor + 1)]
    if versions != expected_versions:
        raise ContractError("tested_versions must be contiguous from minimum to maximum")

    abi3 = build.get("abi3", {})
    if abi3.get("wheel_profile") != "abi3":
        raise ContractError("abi3 must reference its wheel profile")
    if abi3.get("minimum_python") != minimum or abi3.get("feature") != "abi3-py38":
        raise ContractError("the wheel profile must target minimum_python with abi3-py38")

    expected_distributions = {
        "meshy-dcc-core": "pyproject.toml",
    }
    if not isinstance(distributions, dict) or set(distributions) != set(expected_distributions):
        raise ContractError("all released Python distributions must be declared")
    for name, pyproject in expected_distributions.items():
        row = distributions.get(name, {})
        if row.get("pyproject") != pyproject:
            raise ContractError(f"distribution {name} must point to {pyproject}")
        resources = row.get("wheel_resources", [])
        if not isinstance(resources, list) or not all(isinstance(resource, dict) for resource in resources):
            raise ContractError(f"distribution {name} wheel_resources must be a list of objects")
        for resource in resources:
            for key in ("member", "source", "canonical_url", "sha256"):
                if not isinstance(resource.get(key), str) or not resource[key]:
                    raise ContractError(f"distribution {name} wheel resource {key} must be a non-empty string")
            digest = resource["sha256"]
            if len(digest) != 64 or digest != digest.lower() or any(char not in "0123456789abcdef" for char in digest):
                raise ContractError(f"distribution {name} wheel resource sha256 must be lowercase hex")
            if not resource["canonical_url"].startswith("https://"):
                raise ContractError(f"distribution {name} wheel resource canonical_url must use HTTPS")
        forbidden_dependencies = row.get("forbidden_runtime_dependencies", [])
        if not isinstance(forbidden_dependencies, list) or not all(
            isinstance(dependency, dict) for dependency in forbidden_dependencies
        ):
            raise ContractError(f"distribution {name} forbidden_runtime_dependencies must be a list of objects")
        for dependency in forbidden_dependencies:
            if not isinstance(dependency.get("name"), str) or not dependency["name"]:
                raise ContractError(f"distribution {name} forbidden runtime dependency name must be non-empty")
            if not isinstance(dependency.get("from_version"), str) or not dependency["from_version"]:
                raise ContractError(f"distribution {name} forbidden runtime dependency version must be non-empty")

    semantic = optional_dependencies.get("semantic", {})
    if semantic.get("owner_distribution") != "meshy-dcc-core":
        raise ContractError("semantic extra must belong to meshy-dcc-core")
    if semantic.get("python_fallback_dependency") != "fastembed":
        raise ContractError("semantic extra must identify fastembed as its backend")

    _validate_wheel_profiles(wheel_profiles)

    for key in ("requires_python_globs", "calendar_policy_globs"):
        values = projections.get(key)
        if not isinstance(values, list) or not values or not all(isinstance(value, str) for value in values):
            raise ContractError(f"projections.{key} must be a non-empty list of paths")
    exemptions = projections.get("requires_python_exemptions")
    if not isinstance(exemptions, list) or not all(isinstance(value, str) for value in exemptions):
        raise ContractError("projections.requires_python_exemptions must be a list of paths")

    abi3_smoke = smoke.get("abi3")
    if not isinstance(abi3_smoke, list) or "meshy_dcc_core._core" not in abi3_smoke:
        raise ContractError("runtime_smoke.abi3 must import meshy_dcc_core._core")


def _validate_wheel_profiles(wheel_profiles: Any) -> None:
    """Validate artifact-specific Python, ABI, and platform compatibility."""
    if not isinstance(wheel_profiles, dict):
        raise ContractError("wheel_profiles must be an object")
    if set(wheel_profiles) != {"abi3"}:
        raise ContractError("wheel_profiles must declare the core abi3 release profile")

    abi3 = wheel_profiles["abi3"]
    if abi3.get("wheel_tag") != "cp38-abi3":
        raise ContractError("wheel profile abi3 must use cp38-abi3")
    if not isinstance(abi3.get("root_is_purelib"), bool):
        raise ContractError("wheel profile abi3 must declare root_is_purelib")
    if not isinstance(abi3.get("expects_extension"), bool):
        raise ContractError("wheel profile abi3 must declare expects_extension")
    if not isinstance(abi3.get("extension_module"), str):
        raise ContractError("wheel profile abi3 must declare the extension module to inspect")
    if (
        abi3.get("distribution") != "meshy-dcc-core"
        or abi3.get("extension_module") != "meshy_dcc_core/_core"
        or abi3.get("root_is_purelib") is not False
        or abi3.get("expects_extension") is not True
    ):
        raise ContractError("abi3 must validate the native meshy-dcc-core extension")

    platforms = abi3.get("platforms")
    if not isinstance(platforms, dict) or not platforms:
        raise ContractError("wheel profile abi3 must declare platforms")
    for platform, policy in platforms.items():
        if not isinstance(platform, str) or not isinstance(policy, dict):
            raise ContractError("wheel profile abi3 has an invalid platform policy")
        allowed = policy.get("allowed_platform_tags", [])
        patterns = policy.get("allowed_platform_tag_patterns", [])
        if not allowed and not patterns:
            raise ContractError(f"wheel profile abi3 platform {platform} has no allowed tags")
        if not all(isinstance(value, str) for value in [*allowed, *patterns]):
            raise ContractError(f"wheel profile abi3 platform {platform} tags must be strings")

    expected_abi3_platforms = {
        "linux-x86_64",
        "windows-x86_64",
        "macos-universal2",
        "macos-native",
    }
    if set(platforms) != expected_abi3_platforms:
        raise ContractError("abi3 must cover Linux, Windows, and both macOS wheel shapes")
    linux_abi3 = platforms["linux-x86_64"]
    if set(linux_abi3.get("allowed_platform_tags", [])) != {
        "manylinux_2_17_x86_64",
        "manylinux2014_x86_64",
    } or linux_abi3.get("allowed_platform_tag_patterns"):
        raise ContractError("abi3 Linux must retain the manylinux2014 / glibc 2.17 baseline")
    universal_patterns = set(platforms["macos-universal2"].get("allowed_platform_tag_patterns", []))
    if universal_patterns != {
        "macosx_*_universal2",
        "macosx_*_x86_64",
        "macosx_*_arm64",
    }:
        raise ContractError("abi3 macOS universal2 must accept all compressed compatibility tags")
    required_universal = set(platforms["macos-universal2"].get("required_platform_tag_patterns", []))
    if required_universal != {"macosx_*_universal2"}:
        raise ContractError("abi3 macOS universal2 must require a universal2 compatibility tag")
    native_patterns = set(platforms["macos-native"].get("allowed_platform_tag_patterns", []))
    if native_patterns != {"macosx_*_x86_64", "macosx_*_arm64"}:
        raise ContractError("abi3 macOS native must accept hosted runner architectures")


def minimum_python_spec(contract: dict[str, Any]) -> str:
    """Return the canonical Requires-Python lower bound."""
    return f">={contract['support']['minimum_python']}"
