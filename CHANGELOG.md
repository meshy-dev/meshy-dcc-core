# Changelog

Meshy DCC Core release notes. Crates, the Python wheel and the product share
one version line.

## 0.4.3 (unreleased)

### Added

- The gateway has a read-only MCP tool, `lifecycle_read`, to list software,
  check or wait for a lifecycle operation and see active work. Clients that
  grant permission by tool name can allow it without a prompt. `lifecycle`
  keeps all its actions, and still needs permission to change anything.
- `meshy-dcc service install` works on Linux. A systemd user service starts
  Meshy DCC at sign-in and again after a crash, and `meshy-dcc://` links open
  it. Where systemd does not run user services, as in a container or in WSL with
  systemd off, only the links are registered and the command says how to start
  Meshy DCC yourself. `meshy-dcc doctor` and `meshy-dcc service status` report
  how the service is doing, and name the program that holds its port.
- Connectors can read the animations of a binary FBX file with
  `meshy_dcc_core.fbx_takes`: list them, write temporary copies that hold one
  each, or write a copy whose `Takes` section names them all, for apps that
  otherwise import one animation or none.
- Meshy DCC Core is published for Linux x86_64 with glibc 2.28 or newer: through
  `install.sh`, npm, and a `manylinux_2_28` wheel. No app has a Linux connector
  yet.
- Models sent from the Meshy website can bring several animations. Meshy DCC
  tells the connector which ones the file holds and whether it has a skeleton.
  When some of them do not arrive, the Meshy DCC window says so instead of
  showing a plain success, and the website learns how many did.
- Connectors can declare `accepts_multiple_animations`, which `/webapp/v1/status`
  reports, and check what they imported with
  `meshy_dcc_core.asset_import.check_imported_animations`.
- `meshy-dcc auth status --verify` asks Meshy for the email and plan of the
  account that imports use, also with `MESHY_API_KEY`; add `--region cn` for a
  meshy.cn key. It renews an expiring sign-in first. When Meshy cannot be asked, `account_error` says why and the
  rest of the status is still shown. Without `--verify`, `auth status` reads
  only this computer, as before.
- Failed calls to Meshy's cloud have error codes of their own in the structured
  output: `NOT_SIGNED_IN`, `ACCESS_DENIED`, `TASK_NOT_FOUND`, `PLAN_OR_CREDITS`,
  `RATE_LIMITED` and `MESHY_UNAVAILABLE`, in place of `GENERAL_ERROR`. The exit
  code stays 1.

### Changed

- The Windows installer starts installing when opened, without a welcome
  page. When done it sends you back to the web page to continue sending, and
  no longer opens the management page unless you tick "Open Meshy DCC".
- The Windows installer shows the Meshy DCC logo and uses the Windows system
  font, also in Chinese.
- Sending a model to an app that is not running asks for your Meshy account
  first when none is connected or it has to be connected again. The app
  starts by itself once you have connected, and stays closed if you cancel.
- A model with several animations is no longer sent to a connector that would
  import only some of them. The import stops before the download with
  `multiple_animations_not_supported` and says how to update the connector.
- When telemetry is turned off only in the current terminal, a gateway started
  there runs without the background service on macOS and Linux. The command now
  says so, and how to turn telemetry off for good and keep the service.
- When `meshy-dcc import --task-id` finds no such task, the error names the
  account it looked in and says how to import the file with `--path`.

### Fixed

- On macOS, updating from 0.4.2 or earlier no longer closes the apps that Meshy
  DCC opened. The install script, the Meshy DCC app, `meshy-dcc service install`
  and `meshy-dcc gateway restart` or `stop` name the open apps and leave the
  running version alone. Save your work, quit those apps, then do the same
  again. Apps you opened yourself are not affected.
  **Before you update from 0.4.2 or earlier with
  `meshy-dcc update apply --yes`, save your work and quit the apps that Meshy
  DCC opened.** That command is part of the old version and still closes them,
  and so does a crash of the old version. After "Update now" the page can say
  that Meshy DCC did not come back as the new version: quit those apps, then
  press the button again.
- On macOS, an app that Meshy DCC opened stays open, with its unsaved work, when
  the background service stops, restarts, crashes or is updated. Its connector
  finds the new service by itself. Before, the app was closed without asking.
  This covers apps opened by this release or a newer one.
- After a Windows script install, the Windows installer puts its copy first
  on the user PATH and removes verified older script binaries. Open a new
  terminal and restart agents. `meshy-dcc doctor` lists competing command
  paths and points out older versions that come first.
- On Windows, a connector using this release can find the newer registered
  gateway even if its app still has the old script directory first on PATH.
- `install.ps1` no longer stops before it sets up the background service when
  the step that installs the agent Skill ends very quickly.
- The Windows link handler identifies itself as Meshy DCC in browser prompts.
- Running an older CLI leaves an agent Skill updated by this release alone.
- The overview says the gateway keeps running when its idle timer is off.
- After an update from 0.4.1 or earlier, the background service reports that it
  keeps running (`persist` in `/admin/api/health`). It did keep running, but
  reported `false`.

- If a project launch times out before its connector registers, `start-instance`
  and MCP `lifecycle` report how to check the app without launching it again.
  After a verified late registration, `list` shows the original operation ID
  and `stop-instance --operation-id` can request a safe stop through the connector.
  An unregistered app stays open even with `--discard-unsaved`.
- `meshy-dcc start-instance` and the MCP `lifecycle` tool say what is wrong with
  a refused project path. `category` is `invalid_input`, and `reason` tells a
  missing path (`project_not_found`) from a file given in place of a folder
  (`project_not_directory`). The command now exits 2 with `INVALID_INPUT`
  instead of 3 with `UNAVAILABLE`, and starts neither the app nor the gateway.
- When an app was started but was not ready in time, `category` and `reason` are
  `outcome_unknown`, `retryable` is false, and the next action checks on the
  running app instead of starting it again. The exit status stays 3.
- On Linux, `meshy-dcc update apply` runs the new version right away and restarts
  the gateway onto it. Updates are staged in `~/.local/share/meshy-dcc`, and
  Meshy DCC works on systems without a `kill` program.
- `meshy-dcc service install` no longer asks for a gateway restart when the
  service it started comes up while it is being checked.
- `meshy-dcc import --path` waits for a connector whose app has just started
  instead of reporting that the connector has to be updated.
- When a connector refuses an import, the error of `meshy-dcc import` names the
  reason and carries the connector's own code in `details.connector_code`.
- On macOS, `meshy-dcc service install` no longer stops a gateway on the port
  in `MESHY_DCC_GATEWAY_PORT`: the service always uses the default port.
- `meshy-dcc gateway restart` fails with the next step when another gateway
  answers afterwards, instead of reporting success. After a restart that was
  cut short, the next gateway start within ten minutes keeps the options that
  were turned on or off.
- On/off variables such as `MESHY_DCC_NO_ADMIN` accept `1`, `yes` and `on` in
  every program, not only `true`.
- When a connector needs a newer Meshy DCC Core, `meshy-dcc install` says to
  update it first. The version is in `required_core_version`, also in
  `meshy-dcc dcc-types --json`.
- A gateway restart that waits for another start says so in plain text, without
  the system's own error message.
- Sending a model no longer opens a second, empty copy of an app that was
  already open when its connector was installed. The website and the Meshy
  Library ask you to save and restart the app instead, and an app that is
  still loading is waited for.

## 0.4.2 (2026-12-25)

### Added

- Installing a Unity, Godot or Unreal Engine connector lists your recent
  projects, so you can install or update it with one click. You can still
  enter a folder yourself.
- On macOS and Windows, the Connectors page can pick a project folder or an
  app in the system dialog, and remembers the last folder for each connector.
- The Connectors page shows which projects have a connector and at which
  version, and offers the apps it finds on this computer. A failed install
  says what to do next and has error details you can copy.
- When an import from the Meshy website fails, the website now receives the
  reason as a fixed code, with the app and connector versions. The code carries
  no connector messages, file names or paths.
- `meshy-dcc://open?quiet=1` starts the background service without opening
  the management page.
- `meshy-dcc doctor` names the program that holds the gateway port when it is
  not Meshy DCC. A command or link that cannot start the service says whether
  the port is taken or the service did not start.
- The Windows installer has a download link that always serves the latest
  release:
  `https://cdn.meshy.ai/meshy-dcc-core/meshy-dcc-installer-windows-x64.exe`.
  In mainland China, use `cdn.meshy.cn` in place of `cdn.meshy.ai`.
- Anonymous usage statistics now count website imports and connector
  installs, and report the first start on its own. They still hold no paths,
  scene names or prompts, and the same settings turn them off.

### Changed

- The Connectors page lists installed, available and upcoming connectors
  separately, searches all of them and shows the app versions each supports.
  It also says when a connector needs another system, such as 3ds Max on a
  Mac, or a newer Meshy DCC Core.
- Install progress and results stay when you switch pages. While Meshy DCC
  Core does not answer, connector installs are paused with a note on how to
  start it.
- The management page has refreshed navigation and controls, and the Library
  shows models closer to the top. Its fonts are built in, so it no longer
  loads fonts from the internet.
- The dropdowns on the management page share one look, with the arrow evenly
  spaced inside the box. Opened, they show long app and project names in full.
- With the background service installed, the gateway stays on when
  `meshy-dcc ui`, a link or a connector built on 0.4.2 or later started it;
  update your connectors to get this. Without the service it still stops
  when idle.
- Imports from the Meshy website use the same connector catalog as the
  management page, so a connector that no longer needs a project folder is
  recognized without updating Meshy DCC.
- The Roblox Studio and ZBrush connectors now install once per computer, with
  no project folder. This needs Meshy DCC Core 0.4.2; existing project
  installs are kept.

### Fixed

- After a connector switches from project installs to one global install, the
  management page offers the update and the website offers the install until
  the global one is in place. Existing project installs are kept.
- On macOS the background service keeps running under launchd after an update
  or `meshy-dcc gateway restart`, so it starts again after a crash.
- Restarting the gateway keeps options that were turned on or off explicitly,
  such as `MESHY_DCC_NO_ADMIN=1`, also when another command or a connector
  looks for the gateway during the restart.
- Another program that answers on the gateway port is no longer taken for
  Meshy DCC.
- The Library page no longer shows an error when you filter it. Its text box,
  which Meshy could not search with, is now a menu that shows all, untextured,
  textured or animated models, and the list stays when a filter fails to load.
- When the Library cannot load or send a model, it says what to do next, such
  as signing in again, checking your connection or updating Meshy DCC Core,
  instead of showing the server's error.
- After you switch Meshy accounts, also in a terminal or another tab, the
  Library never shows the previous account's models as the new account's.

## 0.4.1 (2026-12-18)

### Added

- The website's status check now includes the address of the local
  management page and whether the linked Meshy account can import right
  now, so the website can ask you to sign in again before sending a model.
  The existing fields keep their meaning.
- Meshy DCC prompts when Send To needs a connector update and reminds you
  to restart the app. Connector links highlight the requested app and
  open its project field when needed.

### Fixed

- A Meshy sign-in whose token cannot be renewed no longer looks usable.
  When the access token is due and the last renewal failed, or there is
  nothing to renew it with, the website and the connection page ask you to
  sign in again. The next successful renewal or sign-in clears this.
- Overview checks installed connectors alongside Core and offers updates
  for each outdated connector or project. The connector list uses running
  versions and checks the Blender extension on disk.
- Meshy DCC starts the background service during installation so Send To
  works without signing out and back in. Both install scripts explain how
  to sign in to Meshy and send a model. Successful setup on Windows no
  longer prints a startup log or a false warning in PowerShell 5.1.
  The installer also verifies downloads when `Get-FileHash` is unavailable.
- Connectors with their own installer now check app compatibility before
  replacing an existing installation.
- Connectors without job storage support warn and continue when
  `MESHY_DCC_JOB_STORAGE_PATH` is set globally.

## 0.4.0 (2026-12-15)

### Added

- Meshy DCC tells the website which apps are ready for Send To, which
  need to open first and which need a connector update. It redeems an
  import ticket with the linked Meshy account. Meshy picks a file format
  the selected connector supports, so import links can omit the format.
- A local connection page lets you sign in or switch Meshy accounts while
  an import waits. Waiting imports resume automatically after sign-in.
  The connection and sign-in result pages follow your system theme.
- Send To waits while Meshy prepares a model or animation and retries
  temporary download failures. You can cancel during app startup,
  sign-in, file preparation or download.
- The connector catalog now offers OpenUSD on Apple silicon and Windows x64,
  and SketchUp and TouchDesigner on Apple silicon.

### Changed

- Website imports are on by default. Meshy DCC checks the exact browser
  origin and accepts website imports only on this computer. Only the
  local management page can change settings from a browser.
- Website and local imports use each connector's standard scene import
  tool. Meshy DCC sends textures by material channel and checks which
  objects the connector imported. If an app opens for an import, only
  that instance receives the model.
- The Multi-Call `meshy-dcc` executable runs the CLI, server and sidecar.
  A client-only build is available for use with a separate server. It
  skips desktop self-updates.
- The Meshy DCC window manages connectors and agent skills without
  starting a separate CLI process. Developer Mode panels load on demand,
  and switching pages preserves your selections.
- The smaller default Python wheel requires Python 3.9 or later. USD and
  shared memory bindings are optional for custom builds.
- Connectors no longer run the gateway inside the DCC app. They start the
  installed `meshy-dcc` gateway and register with it. When `meshy-dcc` is
  not installed, the connector still loads and its log explains how to
  install Meshy DCC to enable the gateway, website imports and the Meshy
  DCC window.

### Fixed

- Importing a local model preserves its original materials. Meshy DCC
  only looks for textures alongside the model when you ask it to, so a
  nearby preview image no longer replaces those materials.
- Meshy sign-in and downloads respect proxy settings. Local connections
  to DCC apps bypass the proxy.
- Send To reports an open project conflict instead of waiting for an
  answer the website cannot provide. The Meshy DCC window still asks
  before replacing an open project.
- USDZ and 3MF files are imported as models without unpacking them as
  ZIP archives.
- Updates keep the `meshy-dcc-server` command available even after an
  interruption. Connectors retry inconclusive version checks and prefer
  a verified server.
- Meshy DCC reuses recent readiness checks. A late response from a
  disconnected app can no longer mark it ready again.
- Meshy DCC retries sending unsent anonymous usage summaries to the
  analytics service at startup and hourly. Turning telemetry off stops
  retries.
- A connector replaces an older running gateway only when a newer
  `meshy-dcc` is available to take its place. Send To and the Meshy DCC
  window no longer disappear after opening an app with a newer
  connector, and an older `meshy-dcc` on PATH no longer makes the
  gateway restart every half minute.
- Connectors find `meshy-dcc` in its install locations when the app was
  started from the Dock, Finder or a launcher without your shell's PATH.
- Handing the gateway over to a newer version on macOS and Linux no longer
  leaves it unreachable for about 30 seconds.
- `meshy-dcc list` shows the version of connectors that report it only
  as their server version.
- On Windows, local imports pass model and texture paths without the
  `\\?\` prefix, so 3ds Max keeps the textures of OBJ models and
  Houdini opens GLB files.
- Tool calls and imports no longer time out with connectors whose host
  returns numeric request IDs as decimals, such as Godot.

### Removed

- Website imports and import links no longer accept direct download URLs.
  The CLI still accepts Meshy download URLs.
- The separate `meshy-dcc-core-semantic` package has been removed from
  the source tree. The Python semantic search extra uses FastEmbed.
- The default Python wheel no longer includes SQLite job history. Updated
  connectors for Blender, Maya, 3ds Max, Houdini, OpenUSD and TouchDesigner
  warn if you set a job database path and keep history in memory for the
  current session. Clear the path if another connector fails to start.

## 0.3.0 (2026-12-05)

### Added

- OpenUSD, TouchDesigner and SketchUp are registered: the Connectors page
  shows them, and the bundled agent skill covers all three. They become
  installable when their connectors are published.
- The bundled `polyhaven-assets` skill can search Poly Haven, list available
  files, and download CC0 HDRIs, textures, and models.
- The bundled `lookdev-turntable` and `modeling-spec` skills help prepare
  lighting and material reviews, check scenes against a modeling spec, and
  create comparison sheets across DCC apps.
- During upgrades, Core can still read the old registry
  (`$TMPDIR/meshy-dcc-registry`). On Unix, the directory and records must belong
  to the current user, with write access restricted to that user. On Windows,
  the directory must be under the user's profile. Core skips unreadable records,
  gives precedence to the new registry, and never writes to the old one.
  `meshy-dcc doctor` counts running instances that still register there and
  suggests updating their connectors.
- The `acquire_dcc_instance` and `release_dcc_instance` MCP tools return
  `instance_in_previous_registry` for instances found only in the old registry.
- Website imports are off by default. The gateway serves a separate
  `/webapp/v1` surface for the Meshy website only (exact Meshy origins, CORS
  preflight), on its loopback address only, never on a LAN listener: it lists
  the connected apps and imports a model from an allowlisted Meshy CDN URL
  into the chosen instance, then reads the result back. Substance 3D Painter
  asks before replacing an open project. Start the gateway with
  `MESHY_DCC_WEBAPP_IMPORT=1` to enable imports.
  The window's Meshy Library and `meshy-dcc import --url` / `--task-id` use
  the same import path and are off with it. While it is off, the import
  routes answer `import_not_enabled` and `/webapp/v1/status` reports
  `import_enabled: false`.
- `meshy-dcc://` links. `meshy-dcc://open` opens a panel of the Meshy DCC
  window; `meshy-dcc://import` checks the URL against the Meshy CDN allowlist
  before anything starts, then asks for confirmation in the window before it
  imports (it also needs `MESHY_DCC_WEBAPP_IMPORT=1`). `meshy-dcc handle-url`
  handles them. Only `--yes` skips the confirmation; a link reaches it as a
  single argument after `--`, so nothing in a link can add options. It uses
  the gateway recorded in `gateway.json` only while that process runs and
  answers `/health`.
- `meshy-dcc service install | status | uninstall` registers the gateway to
  start at sign-in and the `meshy-dcc://` link handler (a LaunchAgent and a
  small handler app on macOS; per-user registry entries on Windows). The
  install scripts run it unless told not to (`--no-service`,
  `MESHY_DCC_NO_SERVICE=1`, or `-NoService` on Windows). On macOS launchd runs
  the gateway itself: it restarts the gateway after a crash, stops it on
  `service uninstall`, and keeps its output in `~/Library/Logs/meshy-dcc`.
  When a DCC app already hosts the gateway at sign-in, the service's gateway
  (`gateway --standby`) waits and takes the port over a few seconds after
  that app closes.
- Sign in with Meshy (`meshy-dcc auth login`, browser or device code;
  `auth status`, `auth logout`). Tokens are stored for the user only and never
  printed, logged or sent in bug reports or telemetry. Discovered OAuth
  metadata is used only when it names the configured issuer and keeps every
  endpoint on that issuer over HTTPS; otherwise sign-in uses the known
  endpoints.
- `meshy-dcc assets list` and the window's Meshy Library list the models on
  your Meshy account; `meshy-dcc import` imports a Meshy task, a Meshy CDN URL
  or a local file into a live instance. In a browser, only the gateway's own
  window can see the sign-in state, sign in or out, read the library, get
  download links, or list, queue, confirm and dismiss link imports; other
  pages on this computer are refused whatever
  `MESHY_DCC_GATEWAY_ALLOWED_ORIGINS` or `MESHY_DCC_GATEWAY_ALLOWED_HOSTS`
  allow.
- Installers. A macOS app (`Meshy DCC.app`, in a disk image) and a Windows
  per-user installer set up the gateway service and link handler without a
  terminal. The macOS app copies the binaries to `~/.local/bin`, where
  `meshy-dcc update` keeps them current. On Windows, `meshy-dcc-launcher.exe`
  runs link and startup commands without opening a console window. The
  Windows installer is attached to each GitHub Release and copied to the Meshy
  CDN; `install.ps1` installs the launcher too. The macOS app is not published
  yet: it ships once it is signed and notarized.
- `install.sh` takes `MESHY_DCC_NO_MODIFY_PATH=1`, or `--no-modify-path`, to
  leave shell profiles unchanged; it prints the PATH line instead.

### Changed

- `service install` never replaces or removes an app it did not generate:
  with the Meshy DCC app installed, the app handles `meshy-dcc://` links and the
  generated handler app is removed.
- The gateway the service starts at sign-in keeps running when the last DCC app
  disconnects, so `meshy-dcc://open` links can still open the window.
  `service install` also restarts a standalone gateway of another version (one
  an earlier install started) onto the version just installed.
- The `meshy_dcc_core` wheel requires `meshy-dcc-server` 0.3.x, the server of
  the same release.
- Usage statistics now go to one analytics service.
- The bundled catalog updates 13 connectors to version 0.1.3.

### Fixed

- The Developer Skills view shows one row per skill across connected DCC
  instances, with a count of distinct live instances, a combined load state,
  and a deduplicated tool list. You can switch instances in the skill details.
- `start-instance` waits for an earlier launch of the same project instead of
  starting a duplicate, and keeps the original launch record linked to the
  instance. Detailed instance listings show the launch ID, parent process ID,
  role, and start time when connectors supply them.
- The gateway gives in-flight requests up to five seconds to finish when it
  yields, idles out, or receives a termination signal on Unix.
- `meshy-dcc doctor` bounds adapter import probes and cleans up helper processes
  so they cannot leave diagnostics hanging.
- `meshy-dcc install` rejects missing or invalid local catalogs before it runs
  any steps. Git, ZIP, and local-path installs leave no partial destination when
  acquisition fails.
- Marketplace search returns the same results for `--target dcc:<host>` and
  `--dcc <host>`. Install and uninstall errors explain missing or ambiguous
  host targets, and packages can be installed for every host they declare.
  The publishing skill handles more YAML frontmatter formats and reports
  invalid fields before writing to the catalog.
- Windows self-updates can run again while a process still holds the binary
  from an earlier update.
- Qt-based connectors recover after a dropped connection and ignore late
  responses from abandoned calls. `meshy-dcc-server translate --stdio`
  preserves quoted arguments, including paths with spaces and empty values.
- Skill search, details, and loading use the same discovery endpoint when one
  is advertised. Legacy health responses no longer show stale readiness.
  With SQLite trace storage enabled, trace views briefly wait for pending writes.
- Image verification decodes binary PNM images correctly. UI control keeps
  free-form errors out of operation logs. The Python bridge handles timeouts on
  Python 3.7–3.10, and Python adapters forward their declared adapter version
  to the registry.
- Python adapters surface native startup failures earlier, accept compatible
  Python server configurations, and support dotted DCC namespaces in listings,
  searches, and signatures.
- A malformed bug report no longer blocks processing of later reports.
- The instance registry now defaults to `~/.meshy-dcc/registry`, or
  `$MESHY_DCC_DATA_DIR/registry` when set. Desktop-launched apps and agents
  now use the same registry. `MESHY_DCC_REGISTRY_DIR` still overrides the
  default, and `start-instance` passes the selected directory to older
  connectors. If Core cannot resolve the default directory, set
  `MESHY_DCC_REGISTRY_DIR` to an absolute path. `doctor` and `gateway` also
  accept `--registry-dir`.
- If a gateway from an earlier release is still running after the upgrade, run
  `meshy-dcc gateway restart` once so it can see instances in the new registry.
  The CLI leaves the old gateway running and can report
  `gateway_restart_pending` with the reason `legacy_registry_gateway` in JSON.
  When stopping or restarting a gateway found in the old registry, the CLI
  checks that the recorded process is listening on the gateway port.
- Status and diagnostic commands leave staged updates in place, including
  when they start a CLI helper or gateway. A later command that needs the
  gateway can restart it to pick up the update when no hosts are live or
  starting and no calls, jobs, lifecycle operations or admin writes are in
  progress. When website imports are enabled, running imports and those
  awaiting user action also defer the restart. If the gateway is busy or its
  activity cannot be confirmed, the command leaves it running and prints a
  restart hint. Successful JSON output can include `gateway_restart_pending`.
- Local `meshy-dcc list` falls back to a read-only registry snapshot when
  the registry cannot be written. Slow registry-lock waits produce at most
  one warning per minute per directory, with a count of suppressed warnings.
- A symlinked `meshy-dcc` finds the gateway and companion components beside
  the real executable.
- On Linux and macOS, a Maya `maya.bin` path recommends the adjacent `mayapy`
  interpreter. On Windows, `DccLauncher` starts DCC processes without opening
  a console window.
- Usage statistics no longer count ordinary tool errors as timeouts.
- `install.sh` makes a relative `--install-dir` or `MESHY_DCC_INSTALL_DIR`,
  and a leading `~`, absolute before adding it to PATH, so the line works from
  any folder; a trailing `/` no longer hides that the folder is already on
  PATH. A relative line left by an earlier install is pointed out, not
  changed.
- The PATH line quotes the install folder for the shell: `$`, quotes,
  backticks and backslashes in it no longer run or break at every shell start,
  and a folder with `:` or a line break is refused. Messages print the folder
  as is, and a backslash in it no longer fails the SHA-256 check.
- A commented-out PATH line no longer counts as already added. When the line
  is already there, `install.sh` names the file instead of asking for a new
  terminal.
- A shell profile that can't be written no longer fails the install;
  `install.sh` prints the line to add.
- With `ZDOTDIR` set, the zsh line goes to `$ZDOTDIR/.zshrc`, which zsh reads.

### Security

- Updated `rustls` to 0.23.46 to address TLS security advisories.

## 0.2.4 (2026-11-09)

### Changed

- Usage statistics now go to Statsig as well as PostHog. Each destination is
  tracked on its own: a day one of them accepted is never sent to it again, and
  one that can't be reached doesn't hold up the other. Statsig receives the
  request's IP address; see `docs/telemetry.md`. `meshy-dcc telemetry preview`
  shows both requests, and `telemetry status` lists `destinations` in place of
  `host`.

### Fixed

- A DCC app's sidecar of the same Core version no longer takes over the
  standalone gateway and drops its connected clients. The gateway's boolean
  environment variables accept `1/0`, `true/false`, `yes/no` and `on/off`.
- Calling a tool that a live instance doesn't have returns `unknown-slug` with
  candidates instead of reporting the instance as offline. A bare tool name and
  `<skill>__<tool>` resolve to each other; more than one match is `ambiguous`.
  Candidates never include capabilities the gateway policy hides.
- A bridge call that may already have reached the plugin is reported as an
  unknown outcome and never replayed on another channel; a request that timed
  out while queued is never sent.
- A server that declines the readiness probe is no longer reported as having
  published it.
- A skill script whose `main` takes one scalar parameter fails with a clear
  error on unknown arguments instead of receiving the whole request.
- A failed skill rescan (for example a dependency cycle) is reported and keeps
  the previous catalog instead of counting as no change.
- Importing `meshy_dcc_core.dcc_server` first in a fresh interpreter no longer
  fails with a circular import.
- A package-managed install reached through a symbolic link is recognized and
  not self-updated.
- Gateway readiness probes use the address calls are dispatched to, and
  `/v1/readyz` reports why each instance's probe failed.
- Tool handlers no longer receive an empty `_meta` when the caller sent no
  metadata.
- `meshy-dcc install` no longer fails a connector package that takes more
  than 30 seconds to download. Downloads now allow up to 10 minutes, and give
  up on a source that does not connect within 15 seconds.
- A gateway started with `--no-admin` no longer skips the daily rollup; it
  sends it without tool-call counts.

### Security

- zip 9.5 (from 2.4) fixes the advisories in archive parsing, symlink
  extraction and AES entry authentication. Adapter, host-package, marketplace
  and component archives must now have matching local and central headers, and
  an absolute or escaping entry name still refuses the whole archive.

## 0.2.3 (2026-11-03)

### Added

- Native MCP project lifecycle shares the CLI implementation: prepare an
  adapter, configure a native project, open or reuse its exact host, observe
  the original launch, and safely close a verified owned instance. Projects
  remain ordinary files; unknown outcomes are not replayed.
- Software detection and project-free adapter preparation for all 13 released
  connectors. Observations cover known installation layouts, multiple editor
  versions and valid custom paths retained from previous preparation.
- MCP resources and request context for managed clients, including original
  Session/Run association, bounded call deadlines and scoped active-work
  observations. Cross-application calls retain exact instance routing.

### Changed

- Externally package-managed deployments leave global Agent Skills unchanged
  until explicitly installed or updated with `agent-skill --execute`.
- Passive software and lifecycle inspection reads the authenticated local
  catalog without network refresh or staged-update side effects. Explicit
  preparation retains catalog expiry, rollback and withdrawal checks.

### Fixed

- Clear inherited UI target selectors when launching a gateway or host, so a
  new process is not accidentally bound to its parent application. Preserve
  explicit editor choices and reject contradictory project metadata.
- Build macOS native wheels with Apple strip/sign tooling and repaired wheel
  RECORD metadata, avoiding invalid Mach-O layouts from the pinned Rust
  toolchain. Release validation loads the exact wheel in a fresh interpreter.

## 0.2.2 (2026-10-28)

### Upgrading from 0.2.1

Run `meshy-dcc update apply --yes`, then `meshy-dcc gateway restart` once. The
update from 0.2.1 is still done by the 0.2.1 CLI, which does not restart the
gateway; from 0.2.2 on, `update apply` (and **Update now** in the window)
restarts it for you.

### Added

- Anonymous usage telemetry, on by default. Once a day the gateway sends one
  aggregate event to Meshy's PostHog: versions, OS, installed connectors, live
  instances per app and major version, tool-call counts per app, skill and
  outcome with latency buckets, and a few counts (searches, bug reports sent,
  agent kinds, window opened). A skill is named only when it came with an
  installed connector (its folder is inside the connector's package folder,
  which the install receipt records) or from the marketplace; every other
  skill, including ones you wrote, is sent as `custom`. It never
  sends tool arguments or outputs, paths, scene or project names, IDs or
  prompts, and asks PostHog to store no IP, location or person profile. The
  first CLI command prints a one-time notice and the window shows a banner.
  Turn it off with `meshy-dcc telemetry off`, the Settings switch,
  `DO_NOT_TRACK=1` or `MESHY_DCC_TELEMETRY=0`; it is off in CI.
  `meshy-dcc telemetry preview` prints the exact next request. Every field is
  listed in `docs/telemetry.md`.
- The Skill tells agents to set `MESHY_CLI_CLIENT="meshy-dcc/<version> (<dcc_type>)"`
  on each `meshy` call, so Meshy can tell those calls apart (meshy-cli adds it
  to its User-Agent; older versions ignore it).
- `meshy-dcc update apply --yes` restarts the local gateway after it updates
  the CLI and the server, so the new server runs at once. It restarts only the
  standalone gateway on this computer, never one an app started, and checks
  that the gateway comes back with the new version. The result reports
  `server_update` and `gateway_restart` (`restarted`, `not_needed`, `skipped`,
  `not_running`, `failed` or `unknown`, with the old and new version).
  `--no-restart` leaves the gateway running. The update from 0.2.1 itself is
  done by the 0.2.1 CLI, which does not restart; run
  `meshy-dcc gateway restart` once after it.
- `meshy-dcc gateway restart`, the same as `gateway daemon restart`.
- **Update now** in the window's Overview, when an update is available. It
  shows "Updating…" while Meshy DCC Core restarts, then reloads on the new
  version, or says why the update failed.
- Pull requests and pushes to main run the Rust, admin UI and Python tests.

### Changed

- A `call` or `call --batch` that reaches the CLI's request timeout now reports
  `retryable: false` with `details.reason` `outcome_unknown`: the host may
  still run the call, so read the scene back before repeating it. It used to
  report `retryable: true`. Other request timeouts stay retryable.
- `call`, `call-batch`, `search`, `describe`, `list` and `load-skill` no longer
  wait up to 750 ms for the marketplace update check. Other commands still
  show its notice.
- The server download that `update apply` starts stops after 10 minutes and
  is reported as `unknown`, instead of waiting forever.
- Releases: the workflow loads the built wheel and binaries on the newest
  macOS runner, and upgrades from the previous release on macOS and Windows
  before it writes `latest.txt`. Every action is pinned by commit.

### Fixed

- Windows: updating a program that is running reported a failure after the
  files had already been swapped, because Windows does not let a running
  program delete its own old copy. The first command after `update apply` ran
  the old CLI with a warning, `update apply --yes` reported
  `gateway_restart: failed` and left `*.meshy-dcc-backup` files, and
  **Update now** in the window gave up after two minutes. The old copy is now
  removed on a later start. After the update from 0.2.1, one
  `meshy-dcc gateway restart` starts the new server: the CLI applies the
  staged server update itself before it starts the gateway.
- A main-thread tool call that timed out could still run later and change the
  scene after the caller was told it failed (Blender, Maya, 3ds Max, Houdini,
  Substance 3D Painter). The caller's deadline now reaches the host: `call` and
  `call --batch` send their `--timeout-secs` (less a margin) as
  `meshy-dcc/timeout_ms` in the call's `meta`, and the gateway forwards what is
  left, bounded by its own call timeout. The Rust main-thread dispatcher (GUI
  Blender and Maya) drops a call that has not started by then: it reports
  `details.reason` `not_applied` with `retryable: true`. A call already
  running reports `outcome_unknown` with `retryable: false`, so read the
  scene back before retrying, and its late finish is never reported as a
  success. A gateway that stops waiting for the host also reports
  `outcome_unknown`. The Python dispatcher (hosts without the Rust one) does
  not see this deadline: it drops an unstarted call, and reports a running one
  as `status: unknown`, when its own wait (the tool's timeout hint, 30 s by
  default) runs out. Connectors built on 0.2.0 or 0.2.1 ignore the deadline
  and behave as before.
- A registry reload could briefly show no instances to a concurrent reader,
  which then reported a false "no instance".
- Reloading skills kept only the bundled skill folders and dropped the ones the
  connector registered.
- An explicit `enforce_thread_affinity: false` in a skill came back as `true`.
- `search_tools` could return twice the requested `limit`; tools and skill
  candidates now share one page, callable tools first.
- Search split "2D" and "3D" into two tokens, so a query such as `motion-2d`
  missed skills described as "2D motion".
- `meshy-dcc doctor` and `meshy-dcc gateway status` changed the registry while
  reading it; they now only read, and `doctor` lists dead rows under
  `inventory.dead`.
- In windows narrower than 760 px the window's sidebar scrolled away with long
  pages.
- In windows narrower than about 760 px, an agent whose skills folder is
  shared with several other agents widened the Agents page, which then
  scrolled sideways.
- `meshy-dcc gateway stop` returned while the old gateway was still
  registered, so a restart could wait about 30 seconds and report a failure.

### Security

- rmcp 2.1 (from 1.7) and PyO3 0.29 (from 0.28) fix the advisories in the MCP
  server transport, its OAuth metadata handling and redirect headers, and in
  PyO3's list and tuple iterators. Connectors pick this up when they are
  rebuilt on this release. An `initialize` request whose
  `MCP-Protocol-Version` header differs from its `protocolVersion` is now
  refused with 400. Native builds for CPython 3.7 are no longer possible; the
  released wheel needs Python 3.8 or later, as before.

## 0.2.1 (2026-10-27)

### Upgrading from 0.2.0

The 0.2.0 gateway cannot apply its own update, so `meshy-dcc update apply`
leaves it on 0.2.0. Install 0.2.1 again instead, which replaces both the CLI
and the gateway:

- macOS: `curl -fsSL https://cdn.meshy.ai/meshy-dcc-core/install.sh | bash`
- Windows: run `meshy-dcc gateway daemon stop` first, then
  `irm https://cdn.meshy.ai/meshy-dcc-core/install.ps1 | iex`
- npm: `npm install -g meshy-dcc@latest`

Then run `meshy-dcc gateway daemon restart` so the gateway runs 0.2.1.

### Added

- `meshy-dcc report --summary "..."` sends a bug report, and **Report a problem**
  in the window does the same from a form. Both show the exact report first and
  send nothing without `--yes` or a click on **Send**. A report holds the
  description, the versions and OS, a diagnostic summary without paths or IDs,
  and the agent error reports of the last 24 hours. A bot turns each report into
  an issue labelled `user-report` in meshy-dev/meshy-dcc-core; the raw report is
  kept privately for 90 days. The Skill tells agents to offer a report when Meshy
  DCC Core itself misbehaves, and to send it only after the user agrees.

### Changed

- The window shows real logos for Houdini, Substance 3D Painter, FreeCAD,
  OpenSCAD and Material Maker, and for the Pi, Amp and Kimi Code CLI agents.

### Fixed

- The first command after a staged update now returns its own output and exit
  status. It used to exit at once with no output and exit status 0, while the
  updated CLI ran on unattended.
- A gateway that applies a staged update keeps its process. Before, the first
  start after a server update failed with "gateway process exited before it
  became healthy".
- `meshy-dcc update apply --yes` also updates the `meshy-dcc-server` installed
  beside the CLI, and the gateway applies a staged update when it starts. Until
  now the gateway kept running the version that was first installed.
- `meshy-dcc-server` no longer updates itself when a package manager owns the
  installation, just as the CLI already did not.
- A package-managed CLI's update notice names the upgrade command for its
  package manager, not `update apply`, which it refuses.
- `MESHY_DCC_DISABLE_UPDATE_CHECK`, and `update_check: false` in settings, now
  also turn off the marketplace update check that ran on every command.

## 0.2.0 (2026-10-19)

Meshy DCC Core diverges completely from the project it was forked from. It no
longer tracks that project or takes patches from it, shares no names with it,
and is not runtime-compatible with it. Attribution stays in `LICENSE` and
`NOTICE`.

### Changed

- Everything is Meshy-named:
  - the CLI is `meshy-dcc` everywhere (binary, crate, install scripts, release
    assets and the PyPI wrapper); the other crates are `meshy-dcc-*`;
  - the Python package is `meshy_dcc_core`;
  - environment variables are `MESHY_DCC_*`;
  - registry and state directories are `meshy-dcc`;
  - the MCP identity, request headers and registry metadata keys use the
    Meshy names;
  - the default gateway port is 19765.
- One version line, 0.2.0. The separate internal compatibility version is
  gone, and gateway election compares Meshy components only.
- The bundled install catalog lists only Meshy adapters, 23 hosts in all. An
  entry stays `not_available` until its adapter is published; the signed
  catalog makes the published ones installable.
- The catalog is refreshed from `cdn.meshy.ai/meshy-dcc-core/catalog/`, or
  the same object on cdn.meshy.cn when cdn.meshy.ai cannot be reached, and
  must carry a Meshy signature. While the feed is unpublished, the CDN's 403
  counts as unavailable and the bundled catalog is used.
- The marketplace's default source is
  `cdn.meshy.ai/meshy-dcc-core/marketplace/` (signature
  `marketplace-sigstore.json`), with cdn.meshy.cn as the fallback host. Both
  feeds are replaced in place and published uncached.
- The gateway answers browsers only from its own origin. CORS used to allow
  every origin, so any web page could call the gateway, including its admin
  endpoints. A request that carries `Origin` must now come from the
  gateway's own address, a loopback page talking to a loopback gateway, or
  `MESHY_DCC_GATEWAY_ALLOWED_ORIGINS`; browser requests must also name the
  gateway by IP address or `localhost` (or a name in
  `MESHY_DCC_GATEWAY_ALLOWED_HOSTS`), which stops DNS rebinding. The CLI,
  adapters and other non-browser clients are not affected.
- The gateway no longer opens its remote (LAN) listener by default. Adapter
  processes used to bind `0.0.0.0:59765` with no authentication, so anyone on
  the network could list instances and call DCC tools. Set
  `MESHY_DCC_GATEWAY_REMOTE_PORT` (and `MESHY_DCC_GATEWAY_REMOTE_HOST`) to
  enable it; only loopback `127.0.0.1:19765` is served otherwise.
- Admin endpoints that put code on the computer or write its configuration
  answer loopback peers only, like the connector and agent installs: adding
  or removing a skill path, the marketplace's install, uninstall, source and
  update endpoints and its WebSocket, and saving or testing an integration.
  A remote viewer reads them and runs the CLI on the gateway's computer. A
  new skill path must be an existing folder given in full.
- A local `call` must name its instance, either with an instance slug or
  with `--instance-id`, even when only one instance is live. The only
  exception is a tool the host marks `readOnlyHint: true`. The CLI rejects
  the call before sending anything to the host.
- Agents reach hosts through the gateway. It is the CLI's default route, and
  the gateway routes each call to the instance the agent names. Only an
  explicit `--gateway local` talks to hosts directly, for diagnostics;
  `--require-gateway` is still accepted and changes nothing. The gateway is one resident process that the CLI starts on
  demand: `meshy-dcc-server` when it is installed next to the CLI, otherwise
  the CLI's own `meshy-dcc gateway`. `start-instance` starts it before it
  launches a host, so the host registers behind it. The CLI's direct-to-host
  local mode stays for diagnostics.
- Hosts no longer promote themselves to gateway after they start. The
  embedded election did that by restarting the host's server, which
  registered a new instance id and cut off the launch operation.
  `DccGatewayElection` is still importable; core no longer starts it.
- A gateway that has not seen a host yet waits 10 minutes before it leaves;
  once its last host is gone it still leaves after 30 seconds.
- Errors carry a code and `details.reason` instead of `INTERNAL_ERROR`:
  `NOT_FOUND`, `INVALID_INPUT`, `UNAVAILABLE` or `CONFLICT`, with reasons such
  as `instance_not_found`, `instance_required`, `skill_not_loaded` or
  `invalid_params`. The error envelope follows `--output`. The gateway passes
  a host's own refusal (bad arguments, skill not loaded) through with its kind,
  message and status instead of a 502 backend error, and the CLI reads the
  gateway's nested error into the envelope.
- Search returns the best match first: hosts score whole-word tool matches
  and mark exact ones, and the CLI keeps their order.
- A `next_action` command repeats the caller's global flags, and a retried
  `start-instance` keeps its `--launch-plan` and other options.
- `stop-instance` on a local host always uses the local lifecycle path, where
  the launch operation records ownership. It waits up to 10 seconds for a
  just-started host to publish its stop hook, and follows a host that
  registered again under the same launch operation.
- `meshy_dcc_server_version` and gateway election use the core version
  rather than the adapter's.
- Background update checks never start the gateway.

### Added

- Connectors for 13 hosts in the bundled catalog, installable once their
  builds are published: Blender, Unity, Godot, Unreal Engine, OpenSCAD,
  Material Maker, FreeCAD, Roblox Studio, Houdini, Maya, 3ds Max (Windows
  only), Substance 3D Painter and ZBrush. Cinema 4D is listed but not
  installable in this release.
- The release workflow publishes the signed install catalog
  (`catalog/install-catalog.json` on the CDN): run without a tag to publish
  it alone, and daily once `INSTALL_CATALOG_REFRESH` is on. Every installable
  build is downloaded from each of its URLs and checked first.
- A catalog entry tagged `experimental` is reported as
  `"experimental": true` by `dcc-types` and marked on the Connectors page.
- `skills/meshy-dcc`: the agent Skill for the `meshy-dcc` CLI. It covers
  choosing an instance, finding and loading tools, calling them, reading the
  scene back and handing off Meshy models.
- `type: host-package` install catalog entries for adapters whose payload is
  host-native. Their host commands run as argv without a shell, start with
  the operator's `--dcc-path`, and can write the start-instance launch plan.
- `host-package` entries can set `host.extract` to unpack the zip into the
  Meshy DCC data directory (`{package_dir}`). Commands may then run a file
  inside the package as `{package_dir}/<relative path>`.
- `host.project_steps` and `install --project <root>` set up one project, for
  hosts whose plugins live in each project. The steps may use `{project}`.
- A failed `host-package` step now reports why it failed in the JSON report
  (`steps[].message`) and on stderr. Other step types still keep their errors
  out of the report, because those errors can carry credentials.
- `MESHY_DCC_DATA_DIR` overrides the data directory that holds extracted
  adapter packages.
- Meshy Unity adapter 0.1.0 in the bundled catalog (still `not_available`):
  it installs per project, and the Skill covers it
  (`skills/meshy-dcc/references/unity.md`).
- Meshy Godot adapter 0.1.0 in the bundled catalog (still `not_available`):
  it installs per project, and the Skill covers it
  (`skills/meshy-dcc/references/godot.md`).
- Meshy Unreal adapter 0.1.0 in the bundled catalog (still `not_available`):
  it installs per project and builds its C++ editor module there, and the
  Skill covers it (`skills/meshy-dcc/references/unreal.md`).
- `stop-instance --discard-unsaved` tells the host it may close even though
  work might be unsaved. Send it only after the user has agreed.
- `meshy_dcc_core.host.safe_stop.serve_safe_stop` serves a loopback endpoint that
  an adapter can advertise as `safe_stop_url`. It accepts JSON bodies only.
- The Skill covers `call --batch` (up to 25 calls in order, one result each),
  the gateway's result shapes, waited job results and the Unity source-write
  gate.
- Tool arguments are checked against JSON Schema `pattern`.
- A `not_available` catalog entry's error carries the catalog's reason.
- `scripts/install-cli.sh` (macOS, Apple Silicon) and `scripts/install-cli.ps1`
  (Windows x86_64) install `meshy-dcc` and `meshy-dcc-server` from
  `cdn.meshy.ai/meshy-dcc-core`: both are checked against the release
  manifest's URLs and SHA-256 digests before either replaces an installed
  file, then the installer shows and applies `meshy-dcc agent-skill`. Other
  platforms are refused before anything is downloaded. Both default to
  `~/.local/bin`. They no longer install dcc-cua. When cdn.meshy.ai cannot
  be reached they try cdn.meshy.cn (the same bucket, reachable in mainland
  China), then the GitHub Release. The
  latest version comes from `latest.txt` on the CDN (served uncached), or the
  GitHub Release when neither CDN host answers; the CDN keeps each release
  under its own version dir (`v0-2-0`) and never overwrites it, with names
  that follow the CDN rules (`windows-x64`). The README shows the one-line
  installs (`curl … | bash`, `irm … | iex`).
  `scripts/release/generate_update_manifest.py` writes the matching manifest
  and the binaries under their published names.
- The gateway self-update uses the same layout. It reads the latest version
  from `latest.txt` (cdn.meshy.ai, then cdn.meshy.cn, then the GitHub
  Release) and fetches that release's manifest and Sigstore bundle from its
  version dir on either CDN host, or from the GitHub Release: a source that
  cannot be reached moves on, a manifest that fails verification stops.
  GitHub Release manifests must carry the signature too. Each CDN manifest
  entry lists `mirrors` (cdn.meshy.cn, the GitHub Release) that
  `update apply` tries when a download fails; bytes that fail the SHA-256
  check stop the update.
- A platform build in the catalog can list `mirrors`: URLs serving the same
  bytes, tried in order when a download fails. A download whose bytes fail
  the SHA-256 check stops the install instead. The bundled catalog points
  each adapter build at its CDN copy (CDN names, version dirs) with
  cdn.meshy.cn and the GitHub Release of meshy-dcc-adapters (tagged
  `<host>-v<version>`, one repository for all adapters) as mirrors.
- Catalog `host-package` entries can list one build per platform under
  `install.platforms` (`macos-arm64`, `windows-x86_64`); `meshy-dcc` uses the
  running machine's build, and an entry with none for it is reported as
  `not_available` with the platforms it does have. The bundled catalog does
  this for the four adapters, each for macOS and Windows; a platform's build
  can bring its own host commands (the Windows launchers are `.cmd` files,
  and Godot's installer runs the package's Python directly).
- `.github/workflows/release.yml` publishes a release by hand from main for a
  given tag: it builds the CLI, the gateway and the core wheel natively on
  macOS (arm64) and Windows (MSVC), signs the release manifests, uploads
  everything to the GitHub Release, publishes the three npm packages
  (skipping versions already there) and copies the release to the CDN
  bucket (`scripts/release/sync_cdn.py`: release files written once,
  `latest.txt` last and only forward). No credentials live in GitHub: the
  workflow assumes an AWS role through OIDC and reads the npm token from
  AWS Secrets Manager (`scripts/release/aws/`).
- npm packaging: `meshy-dcc` holds a small launcher and lists one binary
  package per platform (`@meshy-ai/meshy-dcc-darwin-arm64`,
  `@meshy-ai/meshy-dcc-win32-x64`) as optional dependencies, so npm installs
  only the machine's own. Each carries both binaries and the package-manager
  marker, so `update apply` leaves upgrades to npm.
  `scripts/release/build_npm_packages.py` builds the tarballs.
- `meshy-dcc agent-skill` installs the `meshy-dcc` Skill, which is embedded in
  the CLI, into agents' skill directories: every agent in the skills.sh table
  that is installed on the computer (Claude Code, Codex, Cursor, Gemini CLI
  and about 70 more, each detected the way skills.sh does), the agents named
  with `--agent <id>` (`*` for all), or any `--dir`. Agents that read one
  folder (Codex, Cline, Warp, Zed and others share `~/.agents/skills`) are one
  target. It prints the plan unless `--execute` is given, writes only into
  `<skills dir>/meshy-dcc/`, records what it wrote, never overwrites a
  directory it did not write, and `--remove` deletes only its own files.
  Release builds update an installed copy when the CLI changes.
- `meshy-dcc ui` opens the Meshy DCC Core window in the browser (the gateway's
  `/admin` page), starting the local gateway first; `--no-open` only prints
  the address, and a remote gateway profile opens that gateway. The page is
  the user-facing product: Overview (core service, connected apps by
  instance, installed connectors and Skill), Connectors (install, or add to
  a project, and what is coming), Skills (what each connected instance has
  loaded, every skill it offers and whether it ships with Meshy, is the
  user's own or came from the marketplace, the user's skill folders with the
  state of each skill in them and a reload into the open apps, a prompt that
  has an agent write a skill, and marketplace packages when the marketplace
  lists any), Agents (turn the Skill on per agent),
  Settings, and a first-run checklist that goes away once a connector is
  installed, an agent has the Skill and a call has succeeded. Operations
  pages stay under a Developer section that Settings turns on. English,
  Simplified Chinese, Japanese and Korean. An open page keeps an idle
  standalone gateway running.
- New admin endpoints behind those pages run the `meshy-dcc` CLI installed
  next to the gateway: `GET /admin/api/connectors` (`dcc-types`),
  `POST /admin/api/connectors/install` (`install --execute`),
  `GET /admin/api/agents` and `POST /admin/api/agents/skill`
  (`agent-skill`). The two that change the computer answer loopback peers
  only. `GET /admin/api/skill-library` and `POST
  /admin/api/skill-library/reload` (loopback only) serve the Skills page. `/admin/api/health` adds `service`: who started the gateway, the LAN
  listener, whether authentication is on and the idle timeout.
- The agent Skill has an authoring guide (`references/authoring.md`): where a
  user's own Blender skill goes, its `SKILL.md`, `tools.yaml` and script, and
  `lint`, `reload-skills`, `load-skill` and `call` to check it.
- A successful `install --execute` writes a receipt under the Meshy DCC data
  directory (`receipt_path` in the report); `dcc-types` lists them as
  `installed` and marks adapters that install per project (`per_project`).
- `dcc-types` reports an adapter the catalog lists but cannot install with
  `next_action.id: report_unavailable` and the catalog's reason, and no
  command. It used to point back at `dcc-types`, which sent agents in a loop.

### Fixed

- Each adapter version is extracted into its own directory. CDN file names
  carry no version, so an update used to replace the files of the running
  version, and on Windows failed on a loaded `_core.pyd`.
- An instance's heartbeat no longer cancels the gateway's status write, which
  could leave a ready instance `booting` (invisible to `list` and `call`).
  A request that reaches a `booting` instance probes it at once, so calls
  right after `start-instance` succeed.
- The gateway index keeps the tools of a DCC type with a hyphen
  (`material-maker`): its job status tool and preloaded skills used to drop
  out, so `call --wait` timed out.
- `call --wait` reports a stopped instance instead of retrying until its
  timeout; image detection reads MCP content blocks only; `--gateway local`
  reads the local registry even with `MESHY_DCC_BASE_URL` set.
- Stopping a server ends the skill scripts it started, with their child
  processes; their calls return `CANCELLED`.
- `gateway start`, `stop`, `status` and `doctor` find the gateway the other
  commands use (`MESHY_DCC_BASE_URL`, `MESHY_DCC_GATEWAY_PORT`) instead of
  assuming 19765.
- `start-instance` right after a stop waits for the host to exit and starts a
  new one; it used to reuse the closing host and report it ready.
- A tool that reports `success: false` is a tool result (`GENERAL_ERROR`,
  exit 1) instead of a backend failure (`UNAVAILABLE`, exit 3).
- Windows: the release build runs natively (admin UI `npm.cmd`, `python`,
  no build-machine paths from aws-lc's asserts), and the CLI and the gateway
  it starts no longer hand their standard handles to child processes, which
  kept an agent reading `meshy-dcc list` waiting for minutes.
- Adding or removing a skill path, or installing, updating or uninstalling a
  marketplace package, now makes the open apps re-scan their skill folders.
  The standalone gateway only refreshed its own index, so the apps saw the
  change after a restart or `meshy-dcc reload-skills`. Loaded skills stay
  loaded, and one whose files changed is reloaded.
- The admin Sessions page read a summary and row fields the gateway does not
  send and blanked the whole page; Back stayed blank until a reload. It now
  follows `GET /admin/api/sessions`, and a page that fails shows its error in
  place.
- The OTLP integration showed as active whenever `otlp.json` held an
  endpoint, though neither the dev nor the release build exports OTLP. It now
  reads "not in this build" unless `meshy-dcc-server` is built with
  `otlp-exporter`, which now also enables `telemetry`.
- The admin Skills tab inlined a 45 KB PNG icon in every row (about 2.8 MB of
  page for Blender's skills); hosts with a product logo use its small SVG.
- A host launched by `start-instance` now records its project and operation in
  its registry row, so `start-instance` can find and reuse that instance.
- When a `tools.yaml` entry sets `read_only`, `destructive` or `idempotent` to
  `true` and declares no `*_hint` key, the matching MCP annotation is now
  published.
- `stop-instance` with `--base-url` (or `MESHY_DCC_BASE_URL`) pointing at a
  gateway on this computer stops a `start-instance` host from its local
  operation record again. Any `--base-url` used to send the stop to the
  gateway, whose guarded stop needs `--expected-owner` and
  `--expected-session` and so refused. Passing those two still uses the
  gateway.
- `stop-instance --instance-id` right after `start-instance` waits for the
  host to publish its stop hook, as `--operation-id` already did; it used to
  refuse with `safe_stop_unavailable` when the host had not published it yet.
- When an adapter installer fails, `install` reports what it said: its
  stderr, or its JSON report on stdout when stderr is empty. The installer's
  stdout used to be discarded, so a Godot `ownership_conflict` showed only as
  `exit status: 30:`.
- A gateway started right after another one stopped no longer gives up: the
  port stays unbindable while TCP TIME_WAIT lasts (about 30 s on macOS, 60 s
  on Linux), and the new `meshy-dcc-server` used to exit at once, leaving the
  next host to run the gateway inside its own process. It now keeps
  contesting the port for up to 75 s, and the CLI waits up to 90 s for it,
  stopping early if the gateway process exits. The behavior is the same on
  every platform.
- `components ensure dcc-cua` downloads from the upstream `dcc-mcp/dcc-cua`
  releases again; the rename had pointed it at a repository that does not
  exist.
- Stopping a server now ends the skill scripts it is running as child
  processes, together with every process they started, and the waiting call
  returns a `CANCELLED: …` error. They used to run on after the stop and
  could write files after it.
- `gateway start|stop|status|ensure` and `gateway daemon …` without
  `--host`/`--port` act on the gateway the other commands use (`--base-url`,
  `MESHY_DCC_BASE_URL`), not always 127.0.0.1:19765. All commands also take
  the local gateway's port from `MESHY_DCC_GATEWAY_PORT` when neither a base
  URL nor a remote profile is chosen.
- With `MESHY_DCC_DATA_DIR` set, an adapter server writes everything under
  it: logs, the jobs database and host-error log in `log/` (unless
  `MESHY_DCC_LOG_DIR` is set), the gateway's admin database (unless
  `MESHY_DCC_GATEWAY_ADMIN_DB` is set), and the local skills folder, checkpoints,
  loaded-skill state, materialized scripts and embedding cache in
  `<dcc>/…` instead of `~/.meshy-dcc`. Unset, nothing moves.

### Removed

- The inherited documentation site, agent guides, release tooling
  configuration and patch workflow.
- The `asset-source` demo skill, which returned placeholder assets.
- The release tooling inherited from upstream for PyPI and release-please: the
  PyPI wrapper packages for the CLI and the gateway (`pkg/meshy-dcc-bin`,
  `pkg/meshy-dcc-server-bin`), the wheel retagging, PyPI cleanup and
  size-budget scripts, the GitHub release bundle builders, and the
  release-please, release-notes, release-asset and distribution-set checks,
  with their tests. Releases go out as a GitHub Release plus npm.
- The CLI no longer downloads `meshy-dcc-server` from the release channel or
  runs a cached copy: it ran that binary without verifying it. With no
  `meshy-dcc-server` beside it, the CLI runs the gateway itself, as it already
  did whenever the download failed.

## 0.1.0 (2026-09-28)

First Meshy release line.

### Changed

- Binaries are `meshy-dcc` (CLI) and `meshy-dcc-server` (gateway/sidecar).
- Self-update and gateway download use the Meshy release channel at
  `cdn.meshy.ai/meshy-dcc-core`. Official manifests require a Sigstore bundle
  from the Meshy release workflow and fail closed until one is published.
- `--version` reports the Meshy product version.

### Removed

- `feedback` is disabled; nothing is submitted off the machine.
- GitHub workflows inherited from the fork source are not carried over.
