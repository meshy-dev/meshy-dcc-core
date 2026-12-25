# Roblox Studio

Adapter `meshy-dcc-roblox`, for Roblox Studio on macOS and Windows.

- The adapter is a Studio plugin plus a sidecar. Install writes the plugin into Studio's
  local plugins folder; the user restarts an open Studio and allows local connections if
  asked. Each instance is one place.
- From Meshy DCC Core 0.4.2 it installs once per computer:
  `meshy-dcc install --dcc-type roblox --execute --json`. Then
  `meshy-dcc start-instance --dcc-type roblox --project <folder> --wait-ready --yes`
  connects to an open place, or starts Studio when none connects. The user opens a place
  in edit mode. The first place to connect owns the instance, so check its name with
  `session` before changing anything.
- On an earlier Core, or if `install` asks for `--project`, use a project install:
  `meshy-dcc install --dcc-type roblox --project <dir> --execute --json`, where `<dir>`
  holds exactly one place file (`.rbxl` or `.rbxlx`).
- After a once-per-computer install, bind one particular place with the connector's own
  command, `<roblox-cli> install --project <dir>`; for a published place add
  `--place-id <id> --universe-id <id>`. `<roblox-cli>` is
  `<package>/python/bin/python3.11 -I -m meshy_dcc_roblox` (Windows:
  `<package>\python\python.exe -I -m meshy_dcc_roblox`), with `<package>` as in
  [Installing and removing connectors](connectors.md#remove). Do not use
  `meshy-dcc install --project` for this: it binds nothing there, and `start-instance` then
  takes whichever open place connects first.
- With either kind of project binding, `start-instance --project <dir>` opens that place,
  and the instance accepts only a Studio window with the matching file name or PlaceId.
  Check it with `session`. Existing project installs keep working.
- `session` reports the place name, PlaceId, Studio version and whether Luau is allowed. For
  a local file the place name is the file name with its extension (`MyPlace.rbxlx`).
- Studio may update itself when `start-instance` launches it; the first start after an
  update can outlast the wait, and the updated Studio reopens the place on its own. Close
  that window and run `start-instance` again.

## Tools used most

| Skill | Tools |
|---|---|
| `roblox-scene` | `session`, `get_scene_tree`, `inspect_instance` (read-only); `create_instance`, `set_properties`, `move_instance`, `delete_instance`; `import_model` (absolute `.glb` path); `execute_luau` (off unless the user allows it) |
| `meshy-roblox` | `inspect_model`; `import_model` (older name of the `roblox-scene` tool) |

- Instances are addressed by path, such as `Workspace/Castle/Gate`. A path with two
  siblings of the same name is refused; names you create must be free among siblings.
- Positions are studs, `[x, y, z]`, +Y up. Property values: `[x, y, z]` for Vector3,
  `[r, g, b]` (0-1) or `"#rrggbb"` for Color3, the item name for an Enum (`"Neon"`).
- Each change is one Studio undo step and returns a readback; read the tree again
  after a change before reporting it.
- `import_model` builds a Model of MeshParts (split above 20,000 triangles) with a
  SurfaceAppearance (color, normal, metalness, roughness, at most 1024 px). glTF metres
  become studs (3.571 per metre). Read it back with `inspect_model`.

## Saving and unsaved work

- A plugin cannot save a place or tell whether it has unsaved changes; `dirty` is always
  `null`. Ask the user to save in Studio (File > Save to File, or Publish).
- An imported model lasts only for the Studio session (`persistent: false`): Roblox does
  not save editable meshes with a place. After a save and reopen the Model and its
  MeshPart are still there but empty; `inspect_model` shows `mesh_source: "None"` and no
  maps. Parts made with the scene tools keep their properties.
- Studio may mark a freshly opened place as changed (for example after migrating its
  lighting), so expect its save prompt even when nothing was edited. `publish: true` uploads the meshes and images to
  the logged-in user's Roblox inventory first and builds from those assets, which saves
  with the place. Ask the user before every upload; uploads that finished stay in their
  inventory even if the import fails later. On Studio 0.743 Roblox refuses it ("CreateAssetAsync
  and CreateAssetVersionAsync are not available yet"): nothing is uploaded and the import is
  rolled back, so tell the user the model cannot be kept with the place for now.
- `stop-instance` always answers `unsaved_changes`. Stop with `--discard-unsaved` only
  after the user saved or agreed to lose the changes; it then ends the Studio process that
  `start-instance` launched (Studio ignores the polite stop, so it is ended after about
  15 s and may leave an auto-recovery copy of the place in its AutoSaves folder).

## Luau

`execute_luau` (`code`) is refused until the user clicks **Allow Luau** in Studio's Meshy DCC
toolbar (Plugins tab); `session` shows `luau_allowed`. Prefer the typed tools; do not ask the
user to allow Luau to work around a tool that exists.

- `print` and `warn` come back in `output`; return values come back as strings in
  `returned`, so a table arrives as `"table: 0x…"`. Return a string, or
  `game:GetService("HttpService"):JSONEncode(t)`.
- A run is one undo step. If it errors, its changes are rolled back.
