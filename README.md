# Meshy DCC Core

Turn your DCC instances into one creation pipeline, powered by Meshy and your
agent.

Meshy DCC Core gives an AI agent one local entry point to the 3D apps and game
engines you have open. Prepare a connector for each app and configure native projects where required; every call goes to
the exact running instance, and each app's tools load as skills when they are
needed, so one agent can carry a Meshy model through every app it touches.

Documentation: [docs.meshy.ai](https://docs.meshy.ai/en/webapp/plugins/meshy-dcc/introduction)

## Supported apps

| App | Versions |
|---|---|
| Blender | 4.5 – 5.2 |
| Unity | 2018.4 – 6000.6 |
| Godot | 4.4 – 4.7 |
| Unreal Engine | 5.0 – 5.9 (5.9 verified on Windows) |
| Maya | 2023 – 2027 |
| 3ds Max | 2023 – 2027 |
| Houdini | 20.5 – 22.0 |
| Substance 3D Painter | 10.0 – 12.2 (12.2 verified on Windows) |
| ZBrush | 2026.1 – 2027.1 (2027.1 verified on Windows) |
| Roblox Studio | current release |
| FreeCAD | 1.0 – 1.1 |
| OpenSCAD | 2021.01; 2026.09 – 2026.10 snapshots |
| Material Maker | 1.7 |
| OpenUSD | 26.8 bundled |
| TouchDesigner | 2025 with Python 3.11 |
| SketchUp | 2021 and newer |

On macOS (Apple Silicon) and Windows x64; 3ds Max on Windows only. On Linux
x86_64 (glibc 2.28 or newer, as in RHEL 8, Debian 10 and Ubuntu 20.04), Blender,
Godot, FreeCAD, OpenSCAD and OpenUSD have a connector. Unity's connector installs
there too, but is not yet tested in a running Linux Editor.

## Install

macOS and Linux:

```sh
curl -fsSL https://cdn.meshy.ai/meshy-dcc-core/install.sh | bash
```

To leave your shell profile unchanged, pipe to `MESHY_DCC_NO_MODIFY_PATH=1 bash`;
the installer then prints the PATH line to add.

Windows (PowerShell):

```powershell
irm https://cdn.meshy.ai/meshy-dcc-core/install.ps1 | iex
```

If you use the Windows installer, update with that installer. The script
will leave it in charge unless you specify another install directory.
Setup puts its folder first on the user PATH. It removes older script files
from `~\.local\bin` only when all remaining files match one known release.
If files are in use, close older processes and rerun setup to finish cleanup.
Uninstalling does not restore those files. You can run the script again after
uninstalling.

Restart terminals and agents after changing installations. If the version
still looks wrong, run the newer CLI by its full path. On Windows the default command is

```powershell
& "$env:LOCALAPPDATA\Programs\Meshy DCC\meshy-dcc.exe" doctor
```

Check `cli.path_conflict` for competing copies in PATH order and leftover
servers without a CLI in the same folder. Unknown versions are left blank.
Update or remove package-managed copies through their own package manager.

To install with npm, run

```sh
npm install -g meshy-dcc
meshy-dcc service install
meshy-dcc agent-skill --execute
```

Package-managed deployments leave global agent Skills unchanged on ordinary
invocations. Run `agent-skill --execute` explicitly to install or update them;
automatic refresh remains available for direct CLI installations.

If `meshy-dcc --version` reports `(client-only)`, use your original installation
channel to check for and install updates. For a source build, rebuild with the
same Cargo features. These clients skip desktop update checks and leave staged
desktop updates for the desktop installation.

In mainland China, use `cdn.meshy.cn` in place of `cdn.meshy.ai`.

Both install scripts also run `meshy-dcc service install`; with npm, run it
yourself. It registers two things for your user account:

- the gateway as a sign-in item. It starts immediately and at each sign-in
  (a LaunchAgent, `ai.meshy.dcc.gateway`, on macOS; a `Run` entry,
  `MeshyDccGateway`, on Windows; a systemd user service, `meshy-dcc-gateway`,
  on Linux);
- the handler for `meshy-dcc://` links (a small `Meshy DCC.app` in
  `~/Applications` on macOS; per-user registry entries on Windows; a desktop
  entry in `~/.local/share/applications` on Linux).

On Linux without systemd for your user (a container, WSL with systemd off), it
registers only the links; start the gateway with
`meshy-dcc gateway --daemon --gateway-persist`. To keep the service running
without a sign-in, as on a server, run `loginctl enable-linger`.

To skip both, pipe to `MESHY_DCC_NO_SERVICE=1 bash` (or `bash -s -- --no-service`)
on macOS and Linux, or set `$env:MESHY_DCC_NO_SERVICE = "1"` before running the
PowerShell command. To remove them later, run `meshy-dcc service uninstall`;
`meshy-dcc service status` shows what is registered.

**Updating from 0.4.2 or earlier on macOS:** save your work and quit the apps
that Meshy DCC opened first. The old version closes them when it stops. The
install script and the Meshy DCC app check for this and change nothing while
such an app is open; the old `meshy-dcc update apply --yes` does not check. Apps
you opened yourself stay open.

Then add a connector for each app, from `meshy-dcc ui` or with
`meshy-dcc install --dcc-type <app>`.

## Components

| Component | Role |
|---|---|
| `meshy-dcc` | CLI discovery, adapter preparation and project lifecycle, with the `meshy-dcc` agent Skill |
| `meshy-dcc-server` | The local MCP gateway for project lifecycle and exact-instance host execution |
| `meshy_dcc_core` | The Python runtime the connectors are built on |

Connectors live in [meshy-dcc-adapters](https://github.com/meshy-dev/meshy-dcc-adapters).

A model can come from any Meshy surface: Meshy's hosted tools
(`https://mcp.meshy.ai/mcp`), the
[`meshy` CLI](https://www.npmjs.com/package/meshy-cli) or the Meshy website.
`meshy-dcc` does not generate models. It brings one into the running application
by task ID when the account signed in with `meshy-dcc auth login` can see the
task, and by file path otherwise:

```sh
meshy-dcc auth status --verify   # the signed-in account and its plan
meshy-dcc import --instance-id <id> --task-id <task-id> --format glb
meshy-dcc import --instance-id <id> --path /absolute/model.glb
```

Gateway and adapter integrations use the [request metadata and deadline
contract](docs/request-metadata.md).
MCP and CLI clients use the [software preparation and project lifecycle contract](docs/session-lifecycle.md).
CLI clients can recover safe-stop ownership through the
[instance lifecycle contract](docs/instance-lifecycle.md).

## Usage telemetry

Meshy DCC Core reports its first start and sends anonymous daily usage counts
to Meshy's analytics service. Turn it off with `meshy-dcc telemetry off` or
`DO_NOT_TRACK=1`. See [docs/telemetry.md](docs/telemetry.md) for every field.

## Build

Requires Rust 1.95.

```sh
cargo build -p meshy-dcc -p meshy-dcc-server
cargo test -p meshy-dcc
```

Use `scripts/release/build_release.sh <output-directory>` for portable release
artifacts. It checks for build-machine paths, installs the exact wheel offline
in a temporary environment and initializes its native extension. With the
pinned Rust 1.95 toolchain, macOS wheel builds avoid its defective Mach-O
stripping pass; Apple's strip tool removes local/debug paths and the native
member is re-signed before its wheel checksum is updated. CLI and server
executable profiles retain their usual stripping. On Linux it builds in the
`manylinux_2_28` container, so it needs Docker and Node, and checks that nothing
asks for a glibc newer than 2.28.

## License

MIT; see [LICENSE](LICENSE) and [NOTICE](NOTICE).
