# SketchUp

Adapter `meshy-dcc-sketchup`, for SketchUp Desktop 2021 and later on macOS and Windows.
PBR materials need SketchUp 2025 or later; older versions read materials as classic.

**Experimental.** The adapter is verified against a stubbed SketchUp Ruby API only and has
not been run on a real SketchUp yet. Tell the user before installing it, and read back every
change you make.

- `meshy-dcc install --dcc-type sketchup` installs once per computer: a small Ruby
  extension (`meshy_dcc_sketchup.rb` and a `meshy_dcc_sketchup/` folder) goes into the user's
  versioned SketchUp `Plugins` folder, and a Python sidecar stays in the package. The user
  must have started that SketchUp version once, so its profile exists. Pass `--dcc-path`
  (the executable or the app bundle) when several versions are installed; it must match an
  existing versioned profile.
- Open or restart SketchUp after installing. The extension starts the sidecar, which exits
  when SketchUp does. Each SketchUp process is one instance (dcc type `sketchup`).
- A running sidecar or copied files do not prove the host works. Readiness is established
  only when SketchUp answers; `list` shows the instance once it does.
- Install exits `50` when an installed file is locked: close every SketchUp using that
  profile and repeat the same command.

## Tools used most

| Skill | Tools |
|---|---|
| `meshy-sketchup` | `import_model` (Meshy GLB or USDZ), `inspect_model` |
| `sketchup-session` | `get_status`, `inspect_model`, `list_entities`, `save_model`, `save_copy`, `validate_model`, `import_model`, `export_model` |
| `sketchup-modeling` | Box, cylinder, group, transform, rename, erase, select |
| `sketchup-materials` | List, create, update (SketchUp 2025+ PBR channels), assign, remove |
| `sketchup-scenes` | Scenes and Tags |

File paths must be absolute. Existing export and copy targets are refused unless
`overwrite=true`. Removing a material or Tag is refused while the model uses it.

## Meshy models

- SketchUp has no built-in OBJ or FBX importer: download Meshy's GLB or USDZ.
- `meshy-sketchup__import_model` checks the file first: GLB buffers and images must be
  embedded or inside the model's own folder, and USDZ entries must stay inside the archive.
  It imports the model as a component definition at the origin without the summary dialog,
  and binds the PBR texture files.
- Read back with `inspect_model`: entities, face counts, sizes and materials. Normal and
  ambient occlusion mapping need their texture; the texture is set first and the channel
  turned on after it.

## Saving and unsaved work

- Every change is one named undo step, and the adapter reads the target back before it
  reports success. Changes stay in the open model until `save_model` or `save_copy`.
- `meshy-dcc stop-instance` works only on a SketchUp started by `start-instance`. It is
  refused with `unsaved_changes` while the focused model has unsaved changes, unless the user
  agreed to discard (`--discard-unsaved`). On macOS another model window with unsaved changes
  can still show SketchUp's own save prompt (`save_prompt_possible: true`), and SketchUp stays
  up until the user answers it. Check `meshy-dcc list` to see whether it quit.

## Gotchas

- With no model focused, `get_status` fails with "No active SketchUp model".
- The file tools act with the user's own file access and are not sandboxed to a folder;
  write only where the user asked.
- Installation refuses (exit `10`, stage `ownership`) when the extension folder or its
  receipt is a symbolic link or junction. Ask the user to remove the link.
