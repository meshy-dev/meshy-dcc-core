# TouchDesigner

Adapter `meshy-dcc-touchdesigner`, for TouchDesigner 2025 and later on macOS (Apple Silicon)
and Windows (x64). It runs inside TouchDesigner's own Python; nothing is installed into it.

- `meshy-dcc install --dcc-type touchdesigner` writes three files under `~/.meshy-dcc/`:
  `touchdesigner/bootstrap.py`, `touchdesigner/execute_dat.py` and a receipt. It installs
  once per computer. Pass `--dcc-path` (the executable, `TouchDesigner.app` or the Windows
  install folder) when TouchDesigner is not found.
- TouchDesigner keeps startup code in each project, so **each project is connected once** by
  the user: add an Execute DAT, paste `~/.meshy-dcc/touchdesigner/execute_dat.py` into it,
  turn on **Start** and **Exit**, and save. Opening that project then registers an instance
  (dcc type `touchdesigner`). To connect the project that is already open, the user runs
  `import runpy; runpy.run_path("<home>/.meshy-dcc/touchdesigner/bootstrap.py")` in the
  Textport. You cannot do this step for them.
- If `list` shows no TouchDesigner instance after the app is open, the project is probably
  not connected, or the Execute DAT's Start parameter is off.
- A reinstall or upgrade keeps working Execute DATs: they only name `bootstrap.py`. The user
  reopens TouchDesigner to load the new version.

## Tools used most

| Skill | Tools |
|---|---|
| `meshy-touchdesigner` | `import_model`, `inspect_model` |
| `touchdesigner-scripting` | `get_project_info`, `list_operators`, `inspect_operator`, `inspect_connections`, `get_op_parameters` (read-only); `create_operator`, `connect_operators`, `disconnect_operator_input`, `set_op_parameter`, `pulse_op_parameter`, `set_operator_flags`, `set_operator_layout`, `get_dat_content`, `set_dat_content`, `get_timeline_state`, `set_timeline_state`, `capture_top`, `save_project`, `delete_operator` |

Operator paths are exact; pattern characters are refused. Deleting `/` is rejected.

## Meshy models

- `import_model` takes one local `.glb`/`.gltf`, `.fbx` or `.usdz`/`.usd`/`.usda`/`.usdc` and
  imports it with TouchDesigner's glTF In, FBX or USD COMP (under `/project1` by default).
  GLB from Meshy is the recommended format.
- A glTF/GLB whose buffers or images point outside its own folder is refused, as is a USDZ
  with entries outside the package. FBX and loose USD files are not checked: TouchDesigner
  resolves their texture and layer paths itself.
- Read back with `inspect_model`: the Geometry COMPs and their meshes, each material's
  texture maps (`basecolormap`, `normalmap`, `roughnessmap`, `metallicmap`, ...) with the TOP
  and resolution they resolve to, and whether the wiring is complete.

## Saving and unsaved work

- Changes live in the open project until `save_project` writes it. `save_project` and
  `capture_top` need an explicit absolute path and refuse to overwrite unless
  `overwrite=true`. `save_project` replaces the `.toe` and the `.1.toe` copy TouchDesigner
  opens without a prompt, so get the user's OK before overwriting.
- The adapter does not edit a project file on disk; it works on the open project.

## Gotchas

- No tool runs Python or an expression you give it, but the graph tools are not a sandbox:
  they can build operators that run scripts, read and write files or use the network.
  `create_operator`, `set_op_parameter`, `pulse_op_parameter` and `set_dat_content` are
  marked destructive for that reason. Create only what the user asked for.
- `set_dat_content` edits only Text and Table DATs; pass the SHA-256 you read to avoid
  overwriting a change.
