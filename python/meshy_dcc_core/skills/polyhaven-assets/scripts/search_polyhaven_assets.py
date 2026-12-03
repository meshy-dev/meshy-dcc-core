"""Search Poly Haven assets by type and text."""

from __future__ import annotations

from typing import Any
from typing import Dict
from typing import Optional

import _polyhaven as polyhaven

from meshy_dcc_core.skill import skill_entry
from meshy_dcc_core.skill import skill_error
from meshy_dcc_core.skill import skill_exception
from meshy_dcc_core.skill import skill_success

ASSET_TYPES = ("hdris", "textures", "models", "all")
#: Poly Haven reports each asset's type as a number.
TYPE_NAMES = {0: "hdris", 1: "textures", 2: "models"}
MAX_LIMIT = 50
MAX_QUERY_CHARS = 200


def _text_list(value: Any) -> list:
    return [str(item) for item in value] if isinstance(value, list) else []


@skill_entry
def main(query: Optional[str] = None, asset_type: str = "hdris", limit: int = 10, **_: Any) -> Dict[str, Any]:
    """Search Poly Haven; HDRIs unless another asset type is asked for."""
    if asset_type not in ASSET_TYPES:
        return skill_error("Unknown Poly Haven asset type", "invalid-asset-type", allowed=list(ASSET_TYPES))
    if isinstance(limit, bool) or not isinstance(limit, int) or not 1 <= limit <= MAX_LIMIT:
        return skill_error("limit must be an integer from 1 to 50", "invalid-limit")
    if query is not None and (not isinstance(query, str) or len(query) > MAX_QUERY_CHARS):
        return skill_error("query must be text of at most 200 characters", "invalid-query")
    try:
        data = polyhaven.api("/assets", {} if asset_type == "all" else {"t": asset_type})
        if not isinstance(data, dict):
            return skill_error("Unexpected Poly Haven search response", "unexpected-response")
        needle = (query or "").strip().lower()
        items = []
        for asset_id, meta in data.items():
            if not isinstance(meta, dict):
                continue
            kind = meta.get("type")
            tags = _text_list(meta.get("tags"))
            categories = _text_list(meta.get("categories"))
            haystack = " ".join([asset_id, str(meta.get("name", "")), " ".join(tags), " ".join(categories)]).lower()
            if needle and needle not in haystack:
                continue
            items.append(
                {
                    "id": asset_id,
                    "name": meta.get("name"),
                    "type": TYPE_NAMES.get(kind, kind) if isinstance(kind, int) else kind,
                    "categories": categories,
                    "tags": tags[:12],
                    "thumbnail_url": meta.get("thumbnail_url"),
                }
            )
            if len(items) >= limit:
                break
        return skill_success("Poly Haven assets found", assets=items, count=len(items), asset_type=asset_type)
    except polyhaven.RefusedRequest as exc:
        return skill_error("Poly Haven search refused", "request-refused", prompt=str(exc), reason=str(exc))
    except Exception as exc:
        return skill_exception(exc, message="Failed to search Poly Haven")


if __name__ == "__main__":
    from meshy_dcc_core.skill import run_main

    run_main(main)
