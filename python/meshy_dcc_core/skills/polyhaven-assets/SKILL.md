---
name: polyhaven-assets
description: >-
  Search, inspect, and download Poly Haven CC0 HDRIs, PBR texture sets, and models as
  validated AssetDescriptors. Use when a scene needs environment lighting, a ground or wall
  material, or a stock prop from Poly Haven; downloads are HTTPS-only, size-limited, and kept
  inside the output directory.
license: MIT
compatibility: "meshy-dcc-core 0.2+, Python 3.7+, in-process skill executor, network access to Poly Haven"
metadata:
  meshy-dcc:
    version: "0.1.0"
    dcc: python
    layer: domain
    tags:
      - asset
      - polyhaven
      - cc0
      - hdris
      - textures
      - models
      - download
    search-hint: "poly haven, polyhaven, cc0 assets, hdri download, environment lighting, pbr texture download, material, model download, gltf, blend, fbx"
    produces: [asset_descriptor]
    tools: tools.yaml
---

# Poly Haven Assets

Find and download free CC0 assets from Poly Haven. The skill is host-neutral: it
writes files to a directory and returns an `asset_descriptor`; it never imports
anything into a scene. Hand the descriptor or its `local_path` to the host's own
tools.

Reach for it first for **HDRI environment lighting** (for example with the
`lookdev-turntable` skill) and **PBR surface materials** for grounds, walls, and
backdrops around a model. It can also download Poly Haven models when the user
asks for a stock prop.

## Tools

| Tool | Use |
| --- | --- |
| `search_polyhaven_assets` | Search by text; `asset_type` is `hdris` by default, or `textures`, `models`, `all`. |
| `list_polyhaven_files` | The `file_type` values `download_polyhaven_asset` accepts for one asset id, with their resolutions. |
| `download_polyhaven_asset` | Download one variant, plus the textures and buffers it references, and return a CC0 `asset_descriptor`. |

## Typical flow

1. `search_polyhaven_assets {"query": "studio", "limit": 3}` and pick an id.
2. `list_polyhaven_files {"asset_id": "<id>"}` to see what exists.
3. `download_polyhaven_asset` with an absolute `output_dir` inside the project
   bound at launch or recorded in the instance registry. For a standalone script invocation,
   set `MESHY_DCC_START_PROJECT` to the existing project directory before running it.
   - HDRI: `"file_type": "hdr"` (or `exr`) and a resolution such as `"1k"` or `"2k"`;
   - texture set or model: `"file_type": "gltf"` (or `blend`, `fbx`, `usd`); the
     referenced textures land under the same directory, at the relative paths the
     main file expects.
4. Wait for the download job to succeed (`meshy-dcc call --wait` or poll the job).
   Pass `asset_descriptor.variants[0].local_path` to the host: a world or
   environment lighting tool for an HDRI, an import tool for a model or texture set.
   Read the scene back afterwards.

Start with `1k` or `2k`. If the job times out after two minutes of execution,
retry with a lower resolution or download independent assets in separate jobs.

## Safety limits

- Requests go only to `https://api.polyhaven.com` and the Poly Haven file hosts
  `dl.polyhaven.org` and `cdn.polyhaven.org`, over HTTPS on the default port. Every
  redirect is checked the same way, and at most three are followed.
- Asset ids must be letters, digits, `_` or `-`. File names from Poly Haven must be
  plain relative paths; absolute paths, `..`, drive letters, backslashes, control
  characters, and symbolic links in the output directory are refused.
- One file may be at most 256 MiB, and one call at most 512 MiB in total. API
  responses are capped at 16 MiB.
- Files stream into temporary `.part` files and are moved into place only when every
  file of the call is complete. A refused, failed, or interrupted call removes its
  temporary files and any directories it created, and puts back any file it had
  started to replace. If the process is killed outright, the next download into the
  same targets removes its matching `.part` files left untouched for ten minutes,
  even with `overwrite` off. Partials without a target-specific name are kept.
- Existing files are never replaced unless `overwrite` is true; symbolic links are
  never replaced. `output_dir` must be absolute, must not contain `..`, and must
  resolve inside the bound project.

## License

Poly Haven assets are CC0 1.0 (`attribution.license_spdx` is `CC0-1.0`). Attribution
is not required, but the descriptor carries the source page so hosts can keep it.
