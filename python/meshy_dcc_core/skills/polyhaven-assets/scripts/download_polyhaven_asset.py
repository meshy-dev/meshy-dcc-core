"""Download one Poly Haven file variant and return a CC0 AssetDescriptor."""

from __future__ import annotations

from pathlib import Path
import re
from typing import Any
from typing import Dict
from typing import List
import urllib.error

import _polyhaven as polyhaven

from meshy_dcc_core.asset_import import AssetAttribution
from meshy_dcc_core.asset_import import AssetDescriptor
from meshy_dcc_core.asset_import import AssetFileVariant
from meshy_dcc_core.asset_import import AssetFormat
from meshy_dcc_core.skill import skill_entry
from meshy_dcc_core.skill import skill_error
from meshy_dcc_core.skill import skill_exception
from meshy_dcc_core.skill import skill_success

_KEY = re.compile(r"[A-Za-z0-9_]{1,32}")


def asset_descriptor(asset_id: str, local_path: str, dependencies: List[str]) -> Dict[str, Any]:
    """Build a validated CC0 descriptor for a downloaded Poly Haven file."""
    suffix = Path(local_path).suffix.lstrip(".").lower()
    descriptor = AssetDescriptor(
        asset_id=f"polyhaven:{asset_id}",
        variants=[
            AssetFileVariant(
                local_path=local_path,
                format=AssetFormat.USD if suffix in {"usda", "usdc"} else suffix or AssetFormat.UNKNOWN,
                preferred=True,
            )
        ],
        attribution=AssetAttribution(
            source_url=f"https://polyhaven.com/a/{asset_id}",
            license_spdx="CC0-1.0",
            attribution_text="Poly Haven asset — CC0 1.0 Universal.",
        ),
        extra={"dependencies": dependencies},
    )
    descriptor.validate()
    return descriptor.to_dict()


def _available(data: Dict[str, Any], file_type: str) -> Dict[str, List[str]]:
    files = polyhaven.downloadable_files(data)
    return {"available_file_types": sorted(files), "available_resolutions": files.get(file_type, [])}


def _refused(exc: Exception) -> Dict[str, Any]:
    return skill_error(
        "Poly Haven download refused",
        "download-refused",
        prompt=str(exc),
        possible_solutions=[
            "Use an asset id from search_polyhaven_assets and an absolute output_dir in the bound project.",
            "Pick a smaller resolution if the file or the dependencies exceed the size limits.",
            "Pass overwrite=true only to replace files this skill downloaded before.",
        ],
        reason=str(exc),
    )


@skill_entry
def main(
    asset_id: str = "",
    output_dir: str = "",
    file_type: str = "gltf",
    resolution: str = "2k",
    include_dependencies: bool = True,
    overwrite: bool = False,
    **_: Any,
) -> Dict[str, Any]:
    """Download one Poly Haven variant, its dependencies if asked, all or nothing."""
    try:
        polyhaven.validate_asset_id(asset_id)
        batch = polyhaven.DownloadBatch(output_dir, overwrite=overwrite is True)
        for name, value in (("file_type", file_type), ("resolution", resolution)):
            if not isinstance(value, str) or not _KEY.fullmatch(value):
                raise polyhaven.RefusedRequest(f"{name} must be a short name such as 'hdr' or '2k'")
        for name, value in (("include_dependencies", include_dependencies), ("overwrite", overwrite)):
            if not isinstance(value, bool):
                raise polyhaven.RefusedRequest(f"{name} must be true or false")
    except polyhaven.RefusedRequest as exc:
        return _refused(exc)

    try:
        data = polyhaven.asset_files(asset_id)
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return skill_error("Poly Haven asset not found", "asset-not-found", asset_id=asset_id)
        return skill_exception(exc, message="Failed to read the Poly Haven file list")
    except polyhaven.RefusedRequest as exc:
        return _refused(exc)
    except Exception as exc:
        return skill_exception(exc, message="Failed to read the Poly Haven file list")

    if not isinstance(data, dict):
        return skill_error("Unexpected Poly Haven file list", "unexpected-response", asset_id=asset_id)
    family = data.get("hdri" if file_type in polyhaven.HDRI_FILE_TYPES else file_type)
    by_resolution = family.get(resolution) if isinstance(family, dict) else None
    variant = by_resolution.get(file_type) if isinstance(by_resolution, dict) else None
    if not isinstance(variant, dict) or not isinstance(variant.get("url"), str):
        return skill_error(
            "Poly Haven variant not found",
            "variant-not-found",
            prompt=f"{asset_id} has no {file_type} file at {resolution}.",
            asset_id=asset_id,
            **_available(data, file_type),
        )

    try:
        batch.add(variant["url"], polyhaven.url_file_name(variant["url"]), variant.get("size"))
        include = variant.get("include") if include_dependencies else None
        if include is not None and not isinstance(include, dict):
            raise polyhaven.RefusedRequest("Dependency list is not a mapping")
        for relative_name, dependency in (include or {}).items():
            if not isinstance(dependency, dict):
                raise polyhaven.RefusedRequest(f"Dependency {relative_name!r} has no URL")
            batch.add(dependency.get("url"), relative_name, dependency.get("size"))
        downloaded, bytes_written = batch.run()
    except polyhaven.RefusedRequest as exc:
        return _refused(exc)
    except Exception as exc:
        return skill_exception(exc, message="Failed to download Poly Haven asset")

    return skill_success(
        "Poly Haven asset downloaded",
        files=downloaded,
        bytes_written=bytes_written,
        asset_id=asset_id,
        asset_descriptor=asset_descriptor(asset_id, downloaded[0], downloaded[1:]),
    )


if __name__ == "__main__":
    from meshy_dcc_core.skill import run_main

    run_main(main)
