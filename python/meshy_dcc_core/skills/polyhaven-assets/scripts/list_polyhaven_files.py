"""List the downloadable files of one Poly Haven asset."""

from __future__ import annotations

from typing import Any
from typing import Dict
import urllib.error

import _polyhaven as polyhaven

from meshy_dcc_core.skill import skill_entry
from meshy_dcc_core.skill import skill_error
from meshy_dcc_core.skill import skill_exception
from meshy_dcc_core.skill import skill_success


@skill_entry
def main(asset_id: str = "", include_raw: bool = False, **_: Any) -> Dict[str, Any]:
    """List each file type download_polyhaven_asset accepts and its resolutions."""
    try:
        data = polyhaven.asset_files(asset_id)
        if not isinstance(data, dict):
            return skill_error("Unexpected Poly Haven file list", "unexpected-response", asset_id=asset_id)
        files = polyhaven.downloadable_files(data)
        if include_raw is True:
            return skill_success("Poly Haven files listed", asset_id=asset_id, files=files, raw=data)
        return skill_success("Poly Haven files listed", asset_id=asset_id, files=files)
    except urllib.error.HTTPError as exc:
        if exc.code == 404:
            return skill_error("Poly Haven asset not found", "asset-not-found", asset_id=asset_id)
        return skill_exception(exc, message="Failed to list Poly Haven files")
    except polyhaven.RefusedRequest as exc:
        return skill_error("Poly Haven request refused", "request-refused", prompt=str(exc), reason=str(exc))
    except Exception as exc:
        return skill_exception(exc, message="Failed to list Poly Haven files")


if __name__ == "__main__":
    from meshy_dcc_core.skill import run_main

    run_main(main)
