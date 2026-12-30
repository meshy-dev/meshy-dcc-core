# OpenUSD

Adapter `meshy-dcc-openusd`, on macOS (Apple Silicon), Windows x64 and Linux x86_64. It
authors and reads USD files with Pixar's `usd-core` 26.8 (`pxr`).

- There is no application to open. The adapter is a headless service, and the package
  carries its own Python and `usd-core`. Nothing is installed into any other app.
- It installs per project: `install --dcc-type openusd --project <dir>`, then
  `start-instance` with the same `--project`. No `--dcc-path` is needed. The project
  directory is the instance's first workspace root and working directory.
- Stages, assets and packages are written only inside the workspace roots. A path outside
  them is refused with `path_outside_roots`.
- After `start-instance --dcc-type openusd --project <dir>`, `list` shows the project
  directory as `scene`. If the adapter is started manually without `--project`,
  `list` shows `scene: null`.

## Tools used most

| Skill | Tools |
|---|---|
| `meshy-openusd` | `import_model`, `inspect_model`, `validate_and_package` |
| `openusd-project` | Project folders and snapshots |
| `openusd-stage` | Create stages, list prims, define xforms and meshes, author UVs, add references |
| `openusd-validate` | `validate_stage`, `package_usdz` (USDZ packaging with dependency checks) |
| `openusd-material` | Materials and UsdPreviewSurface shaders, UV textures, bindings |
| `openusd-light-camera` | Cameras and distant, dome and sphere lights |
| `openusd-animation`, `openusd-composition` | Time samples; sublayers, payloads, variant sets |

## Meshy models

- Download the model from Meshy as USDZ. `.usdz`, `.usd`, `.usda` and `.usdc` are accepted.
  A `.glb` or `.gltf` is refused with `unsupported_format`.
- `import_model` copies the model into `assets/` and references it at `/World/<name>` in
  `scene.usda`, which it creates with the model's up axis and units when missing. A loose
  layer is packaged into one USDZ with its textures first.
- Import loose USD files only from a source the user trusts. A USDZ is copied as it is.
- Read back with `inspect_model`: mesh, point and face counts, UV primvars, bound materials,
  UsdPreviewSurface parameters, and each texture with whether its file resolves.
- `validate_and_package` refuses errors, unresolved references, unbound materials and
  missing textures, writes `packages/<stage>.usdz`, and reopens it to confirm everything
  reads back from inside the package. Packages carry USD layers and images only; other files
  are listed in `skipped_dependencies`.

## Saving and unsaved work

- Every tool saves what it changes before it returns. There is no unsaved state and no
  separate save tool.
- `stop-instance` needs no `--discard-unsaved`.

## Gotchas

- Without `pxr` (a source install without `usd-core`) the adapter falls back to bounded
  text authoring and reports `runtime: "text-fallback"`. Materials, lights, cameras,
  animation, composition and the `meshy-openusd` tools need `pxr`. The installed package
  carries `usd-core`, so this appears only in a development setup.
- `openusd-timeline` needs `opentimelineio`, which the package does not carry.
