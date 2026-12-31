# Installing and removing connectors

A connector is the Meshy adapter for one host. Install or remove one only when the user
asks, and with the host (or that project) closed.

## Install

```sh
meshy-dcc install --dcc-type blender --execute --json
meshy-dcc install --dcc-type unity --project /absolute/project --execute --json
```

Unity, Godot, Unreal, OpenSCAD, Material Maker, FreeCAD and OpenUSD install into each
project (`--project`); see their references. Blender, Maya, Houdini, Substance 3D Painter,
TouchDesigner and SketchUp install once per computer, 3ds Max once per Windows user and
3ds Max version, with the app closed.

On Linux (x86_64) there are connectors for Blender, Unity, Godot, FreeCAD, OpenSCAD and
OpenUSD only. Unity's is not tested in a running Linux Editor: tell the user that before
installing it, and read back every change you make with it.

Roblox Studio and ZBrush install once per computer, without `--project`, from Meshy DCC
Core 0.4.2 (`meshy-dcc --version`). On an earlier Core, or if `install` asks for
`--project`, pass the project folder. If it says the connector requires a newer
`meshy-dcc-core`, `--project` does not help: update Core.

`meshy-dcc dcc-types --json` marks a connector `"experimental": true` when it was built
and tested without the host itself. Tell the user that before installing it, and read
back every change you make with it.

- `required_core_version` on a `dcc-types` entry or in an install's `error`: Meshy DCC Core is
  too old for this connector. Offer to update it first, then install. `next_steps` of the failed install has
  the command: `meshy-dcc update apply`, or npm's when Meshy DCC Core came from npm.
- Any other connector whose `dcc-types` entry has `catalog_install_available: false` is not
  published yet, or not for this system. Tell the user it cannot be installed now instead of trying.
- `status` `ok` or `partial` is a normal install: the host registers when it starts.
- `error.code` `DCC_PATH_REQUIRED`: the host was not found in its usual places, or more
  than one copy was. `error.message` lists any copies found. Ask the user which app to
  use and run again with `--dcc-path`, for example
  `--dcc-path "/Applications/Blender 4.5.app"`.
- Any other failure explains itself in `steps[].message`; pass it on.

## Remove

There is no uninstall command. With the user's go-ahead and the host closed:

| Host | Remove |
|---|---|
| Blender | Run `<Blender executable> --command extension remove user_default.meshy_dcc_blender` (on macOS the executable is `Blender.app/Contents/MacOS/Blender`) |
| Unity | The project's `Packages/ai.meshy.dcc` and `.meshy-dcc` folders |
| Godot | The project's `addons/meshy_dcc_godot` and `.meshy-dcc` folders; in `project.godot`, `res://addons/meshy_dcc_godot/plugin.cfg` from `[editor_plugins] enabled` and the `MeshyDccRuntimePeer` line from `[autoload]` |
| Unreal | The project's `Plugins/MeshyDccUnreal` and `.meshy-dcc` folders |
| OpenSCAD | The project's `.meshy-dcc` folder |
| Material Maker | The material folder's `.meshy-dcc` folder |
| FreeCAD | The project's `.meshy-dcc` folder |
| ZBrush | Once per computer: run `<package>/bin/meshy-dcc-zbrush uninstall-global --dcc-path <ZBrush> --yes --json` (Windows: `.cmd`), which removes its launch plan. A project install: the project's `.meshy-dcc` folder |
| OpenUSD | The project's `.meshy-dcc` folder |
| Roblox Studio | `<roblox-cli>` is `<package>/python/bin/python3.11 -I -m meshy_dcc_roblox` (Windows: `<package>\python\python.exe -I -m meshy_dcc_roblox`). Once per computer: `<roblox-cli> uninstall --global` removes the launch plan and `MeshyDcc.lua` from Studio's Plugins folder. A project install: the project's `.meshy-dcc` folder; `<roblox-cli> uninstall --plugin` also removes `MeshyDcc.lua`, so run it only when nothing else uses the plugin |
| Maya | Run `<package>/bin/meshy-dcc-maya uninstall --json` (Windows: `.cmd`), which removes the `meshy_dcc_maya.mod` it wrote |
| Houdini | Run `<package>/bin/meshy-dcc-houdini uninstall --dcc-path <houdini executable> --json` (Windows: `.cmd`) |
| Substance 3D Painter | Run `<package>/bin/meshy-dcc-substance3d-painter uninstall --yes --json` (Windows: `.cmd`) |
| 3ds Max | Run `<package>\bin\meshy-dcc-3dsmax.cmd uninstall --dcc-path "<3dsmax.exe>" --json` |
| TouchDesigner | Run `<package>/bin/meshy-dcc-touchdesigner uninstall --yes --json` (Windows: `.cmd`), which deletes the files it wrote under `~/.meshy-dcc/touchdesigner`. The Execute DAT lives in the user's projects and is not removed: they delete it from each connected project and save |
| SketchUp | Run `<package>/bin/meshy-dcc-sketchup-sidecar uninstall --dcc-path <SketchUp> --json --yes` (Windows: `.cmd`), which removes the extension from the Plugins folder |

`<package>` is the connector's folder in the data directory (below):
`adapters/meshy-dcc-<host>/<version>/meshy-dcc-<host>-<macos-arm64, windows-x64 or linux-x64>`.
After the host's uninstall step, delete that folder too.

Then delete the install record so the Meshy DCC Core window stops listing it: the file
in the `installs` folder of the data directory (`MESHY_DCC_DATA_DIR`, otherwise
`~/Library/Application Support/meshy-dcc` on macOS, `%APPDATA%\meshy-dcc` on Windows and
`~/.local/share/meshy-dcc` on Linux, or `meshy-dcc` in `XDG_DATA_HOME` when that is set)
named `<host>.json`, or for a project `<host>-<hash>.json` whose `project` field is that
project.

If you set `MESHY_DCC_DATA_DIR` on Windows, choose a short path: models are stored there
for import, and some applications fail on long file paths.

Blender, Maya, 3ds Max, Houdini, Substance 3D Painter and SketchUp also have a launch
plan, which Meshy DCC Core uses to start the app: delete `blender.json`, `maya.json`,
`3dsmax.json`, `houdini.json`, `substance3d_painter.json` or `sketchup.json` from
`~/.meshy-dcc/registry/launch-plans` (`launch-plans` in `MESHY_DCC_REGISTRY_DIR` when that
is set, otherwise `registry/launch-plans` in `MESHY_DCC_DATA_DIR` when that is set).
Installed once per computer, ZBrush and Roblox Studio have one too, which their uninstall
commands above remove. The other connectors have none.

Delete only the paths listed here, and list them to the user first.

To remove Meshy DCC Core itself: `meshy-dcc agent-skill --remove --execute`, then
delete `meshy-dcc` and `meshy-dcc-server` from `~/.local/bin` (or
`npm uninstall -g meshy-dcc`). `~/.meshy-dcc` holds the user's settings and own skills;
delete it only if they say so.
