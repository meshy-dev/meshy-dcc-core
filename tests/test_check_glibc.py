"""The glibc a Linux build needs, read from ``objdump -p``."""

from __future__ import annotations

import pytest
from scripts.ci.check_glibc import too_new

REFERENCES = """
Dynamic Section:
  NEEDED               libc.so.6

Version References:
  required from libgcc_s.so.1:
    0x0b792650 0x00 05 GCC_3.0
  required from libc.so.6:
    0x09691a75 0x00 03 GLIBC_2.2.5
    0x06969188 0x00 02 {version}
"""


@pytest.mark.parametrize("version", ["GLIBC_2.28", "GLIBC_2.4"])
def test_versions_up_to_the_baseline_are_accepted(version: str) -> None:
    assert too_new(REFERENCES.format(version=version)) == []


# GLIBC_ABI_DT_RELR marks relocations that glibc 2.36 and newer can load.
@pytest.mark.parametrize("version", ["GLIBC_2.29", "GLIBC_2.100", "GLIBC_3.0", "GLIBC_ABI_DT_RELR", "GLIBC_PRIVATE"])
def test_anything_else_is_reported(version: str) -> None:
    assert too_new(REFERENCES.format(version=version)) == [version]


def test_output_without_version_references_is_an_error() -> None:
    with pytest.raises(ValueError, match="no glibc"):
        too_new("a.out: file format elf64-x86-64\n")
