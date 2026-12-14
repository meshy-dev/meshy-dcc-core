"""Regression tests for the machine-readable Python support contract."""

from __future__ import annotations

from pathlib import Path

import pytest
from scripts.ci.python_support_contract import ContractError
from scripts.ci.python_support_contract import load_contract
from scripts.ci.python_support_contract import minimum_python_spec
from scripts.ci.python_support_contract import validate_contract

_REPO_ROOT = Path(__file__).resolve().parents[1]


def test_contract_declares_py39_minimum_and_core_only_distribution() -> None:
    contract = load_contract(_REPO_ROOT)
    assert minimum_python_spec(contract) == ">=3.9"
    assert set(contract["distributions"]) == {"meshy-dcc-core"}
    assert set(contract["wheel_profiles"]) == {"abi3"}


def test_schema_v2_rejects_baseline_tag_and_version_gaps() -> None:
    contract = load_contract(_REPO_ROOT)
    contract["support"]["minimum_python"] = "3.8"
    contract["support"]["tested_versions"] = ["3.8", *contract["support"]["tested_versions"]]
    with pytest.raises(ContractError, match=r"requires Python 3\.9"):
        validate_contract(contract)

    contract = load_contract(_REPO_ROOT)
    contract["wheel_profiles"]["abi3"]["wheel_tag"] = "cp38"
    with pytest.raises(ContractError, match="cp38-abi3"):
        validate_contract(contract)

    contract = load_contract(_REPO_ROOT)
    contract["support"]["tested_versions"].remove("3.10")
    with pytest.raises(ContractError, match="must be contiguous"):
        validate_contract(contract)


def test_contract_rejects_relaxed_core_linux_baseline() -> None:
    contract = load_contract(_REPO_ROOT)
    contract["wheel_profiles"]["abi3"]["platforms"]["linux-x86_64"] = {
        "allowed_platform_tags": ["manylinux_2_28_x86_64"]
    }
    with pytest.raises(ContractError, match="manylinux2014"):
        validate_contract(contract)
