---
name: lookdev-turntable
description: >-
  Build and verify a standardized PBR LookDev stage with one centered subject,
  a camera-facing lower-left ColorChecker and three reference spheres, a visible HDRI,
  fixed camera/exposure, and one combined subject-then-lighting turntable.
  Use for repeatable material review across supported DCC hosts.
license: MIT-0
compatibility: "meshy-dcc-core 0.2+, typed scene/material/camera/animation/render tools"
allowed-tools: Bash Read Write
metadata:
  meshy-dcc:
    dcc: python
    version: "0.8.0"
    layer: domain
    stage: presentation
    tags: [lookdev, tt, pbr, turntable, hdri, color-management, render, lighting-sheet]
    search-hint: "TT lookdev, standard PBR lookdev stage, asset-type HDR recommendation, camera-facing lower-left ColorChecker, three spheres, combined subject then lighting turntable, fixed camera lighting comparison sheet"
    tools: tools.yaml
    recipes: RECIPES.yaml
    recipes_undo:
      lookdev_sheet: manual
    skill-reference-docs:
      - "references/*.md"
---

# LookDev Turntable

Use this Skill after the asset and PBR textures exist. It standardizes presentation;
it does not author the asset, invent chart values, or replace host-owned typed tools.

## Control path

1. Select one live DCC instance with `meshy-dcc list`.
2. For each intent, use `search -> describe/load-skill -> call`.
3. Keep one task session id through setup, preview, render, and validation.
4. If a required typed capability is absent, report it as a gap in the owning
   connector. Do not substitute open-ended UI automation or embed host-specific
   scripts here.

## Outcome recipes

`RECIPES.yaml` registers one outcome-level recipe with the core recipe runtime,
reachable through `recipes__list` / `recipes__get` / `recipes__validate` /
`recipes__apply`:

| Recipe | One-line ask | Deliverable | `undo` |
|---|---|---|---|
| `lookdev_sheet` | "Build me a lighting test sheet for this asset" | One EXR comparison sheet: the subject rendered under N lighting rigs from a single fixed camera, digest-backed | `manual` — remove the rendered frames and sheet, then restore the previous rig |

The sheet is the sibling of the turntable, not a replacement: the turntable
rotates the subject and the light over time, while the sheet holds the camera
absolutely fixed and swaps the rig. Both use the same `SubjectRoot` /
`CameraRoot` vocabulary below, and both reuse this skill's published preset
tools.

Each recipe carries `examplePrompts`, `recovery`, and an `undo` contract
(`single-step` \| `none` \| `manual`), mirrored in this file's
`metadata.meshy-dcc.recipes_undo`.

`recipes__apply` returns the plan verbatim and applies no schema defaults.
Before dispatching a step, replace every `${x}` placeholder with the matching
input, or with that input's schema default when the caller left it out.

The sheet renders every variant with the exposure and white balance that
`recommend_hdr_preset` returns for the asset type. To try other values, call
that tool directly with its overrides.

Steps routed to `null` in `tool_routing` (stage setup, rendering, building the
sheet) have no typed tool yet, so the pack names the host's scripting tool as
their declared fallback. Use a typed connector tool instead when `search` finds
one. This skill's own tools never run host code.

## Stage contract

- `SubjectRoot`: centered on the turntable pivot; rotates only during the first
  half of the sequence and remains fixed during the second half.
- `ReferenceRoot`: camera-space lower-left ColorChecker, 18% gray, 80% diffuse,
  and chrome spheres; never animated and always front-facing to the camera.
- `LightingRoot`: fixed during the first half and the only lighting transform
  animated during the second half.
- `EnvironmentRoot`: visible HDRI backdrop and environment lighting; fixed rotation,
  intensity, and exposure unless its lighting-only transform is owned by
  `LightingRoot`. Keep the visible backdrop fixed when the host can decouple it.
- `CameraRoot`: fixed transform, focal length, focus, and manual exposure.
- Ground: neutral, non-mirrored receiver. It may show contact shadow, not a second
  subject-like reflection.

Use the measured values, framing ratios, and render gates in
[STANDARD.md](references/STANDARD.md). Use
[HOST_ROUTING.md](references/HOST_ROUTING.md) to map the contract to the current
adapter without hard-coding one host's tool slugs.

## Workflow

1. Preflight the mesh, five PBR channels, texture color intent, and manual exposure.
2. Create or reuse a license-safe HDRI and a measured ColorChecker source. Record
   source URLs, licenses, and hashes. Never bundle an unlicensed chart or HDRI.
3. Build the five roots above. Parent only the subject to `SubjectRoot`.
4. Apply the built-in `camera-facing-lower-left-combined-turntable` preset through
   `lookdev_turntable__get_preset`. Its `reference_kit` includes procedural
   three-sphere materials, a license-safe digital chart, an external measured
   chart descriptor, and nine CC0 HDRI download descriptors.
   The shorthand intent `TT` should route to this Skill. Call
   `lookdev_turntable__recommend_hdr_preset` first for an asset-type default and
   pass explicit overrides only when the shot requires them.
5. Author one 12-second, 30 fps sequence. The first 180 output frames inspect
   materials with fixed lighting and `SubjectRoot` rotating linearly 0 to 360
   degrees. The final 180 inspect lighting with the subject fixed and
   `LightingRoot` rotating linearly 0 to 360 degrees.
6. Render preview frames from both halves. Reject overlap, clipping, duplicate
   subjects/reflections, visible light helpers, fallback materials, automatic
   exposure, invalid color transforms, or moving reference objects.
7. Render all 360 frames natively in the DCC, encode one H.264/BT.709 review video,
   and retain the display-encoded image sequence for pixel-level comparison. For
   any indexed derivative such as GIF, use one sequence-wide palette, explicitly
   reserve the 24 chart entries and three neutral reference entries, and disable
   dithering. Do not synthesize missing frames with optical flow.
8. Verify first/middle/last frames, frame count, transform ownership, the active
   OCIO config/working space/display/view, one output encoding, rendered linear
   gray luminance, highlight clipping, chart mode/light independence, true-lit
   non-emissive reference spheres, readable chrome reflection, texture color
   intent, media metadata, and decoded-media reference stability
   before reporting success. A caller-supplied `color_transform_valid=true` is
   compatibility context only and never sufficient evidence by itself.

The HDR recommender covers insect/macro, character/creature, hard-surface/product,
glass/translucent, vegetation, and environment assets. Every result includes the
CC0 HDR descriptor, orientation, manual exposure, white balance, ground/contact
shadow setup, and calibrated sphere parameters. PBR validation forbids stylized
light tint and rejects an extra sun when the selected HDRI already contains one.

Call `lookdev_turntable__validate_stage` with the measured scene/render facts as
the final host-neutral gate. A failed gate is a validation result, not a transport
error; fix the reported contract item and call it again.

## Honest boundaries

- A tone mapper is not an OCIO pipeline. Report host limitations explicitly.
- Substance Painter/Designer may produce or inspect materials, but the final
  reference stage requires a host that can place scene geometry and render it.
- Do not color-grade a wrong chart into looking correct. Fix source encoding,
  material intent, working space, or display transform at the owning boundary.
- A technical unlit chart and the three spheres have deliberately different
  contracts: the chart verifies display mapping; the spheres verify lighting and
  PBR response. Never make the spheres light-invariant.
- Encoded chart checks operate on display-encoded source and decoded review-media
  pixels. They are not scene-linear material values and cannot replace the
  scene-linear 18% gray-sphere exposure gate.
