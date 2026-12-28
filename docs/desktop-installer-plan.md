# Meshy DCC Core — Phase 3 Signed Desktop Installer Technical Plan

**Status**: Stage 1 built in 0.3.0 (section 0): the macOS app and disk image and the Windows per-user installer, the Windows one published by the release workflow. The tray / menu-bar shell, Windows signing and the signed macOS release are still planned.  
**Targets**: macOS (Apple Silicon / Universal2 signed & notarized `.dmg`) and Windows x64 (Authenticode-signed `.exe` / `.msi`)  
**Product Goal**: Zero-terminal installation, persistent system tray / menu-bar presence, native `meshy-dcc://` protocol handling, and signed silent auto-updates without sacrificing Core's single-version-line or security invariants.

---

## 0. Stage 1 as built (0.3.0)

Stage 1 gives artists a download that sets everything up without a terminal. It has no tray icon yet. The pieces:

| | macOS | Windows |
|---|---|---|
| Download | `meshy-dcc-installer-macos-arm64.dmg`: `Meshy DCC.app` and an Applications link | `meshy-dcc-installer-windows-x86_64.exe` (NSIS, per user, no administrator rights) |
| Build | `scripts/release/build_macos_app.sh --bin-dir <dir>` | `scripts/release/build_windows_installer.sh --bin-dir <dir>` (makensis runs on Windows, macOS or Linux) |
| Sources | `packaging/macos/MeshyDCC.applescript`, `packaging/macos/AppIcon.icns` | `packaging/windows/meshy-dcc.nsi`, `packaging/windows/meshy-dcc.ico` |
| Where the binaries run from | `~/.local/bin` (copied out of the app) | `%LOCALAPPDATA%\Programs\Meshy DCC` |
| Link handler | the app itself (`CFBundleURLTypes`, bundle ID `ai.meshy.dcc.desktop`) | `meshy-dcc-launcher.exe handle-url -- "%1"`; the launcher refuses any other argument |
| Start at sign-in | LaunchAgent `ai.meshy.dcc.gateway` | `HKCU\...\Run\MeshyDccGateway` through the launcher |
| Gateway lifetime | `gateway --gateway-persist --standby`, run by launchd itself: keeps running with no DCC app connected, restarts after a crash, stops on `service uninstall`; while a DCC app with an older connector hosts the gateway it waits and takes the port over once that app closes (current connectors never host it) | `gateway --daemon --gateway-persist`: keeps running with no DCC app connected |
| Signing | Developer ID + hardened runtime + notarization when credentials are given; ad hoc otherwise | not signed yet |
| Release | not yet: Developer ID signing is not set up (below) | built in the `build` job |
| Published as | `meshy-dcc-installer-macos-arm64.dmg`, once signed | GitHub: `meshy-dcc-installer-windows-x86_64.exe`; CDN: `meshy-dcc-installer-windows-x64.exe`, in each version's directory and, always the latest stable release, at `https://cdn.meshy.ai/meshy-dcc-core/meshy-dcc-installer-windows-x64.exe` (same path on `cdn.meshy.cn`) |

Decisions:

- **The macOS app copies its binaries out.** Opening the app runs the bundled `meshy-dcc service install --app <app>`. That copies `meshy-dcc` and `meshy-dcc-server` to `~/.local/bin` (the CLI install's directory) unless the same or a newer version is already there. It points the LaunchAgent at the copy, registers the app for `meshy-dcc://`, and adds `~/.local/bin` to the login shell's profile when missing. Then it restarts a standalone gateway of another version onto the copy. `meshy-dcc update` replaces the copy as it does for a CLI install, so nothing ever writes into the signed app: changing it would break its seal, and macOS blocks other programs from modifying apps. Opening the app again only opens the window; it restarts nothing that is unchanged.
- **The macOS app is an AppleScript applet.** An applet receives `meshy-dcc://` links through its `open location` handler, which a plain Rust binary cannot do without AppKit code. The applet only runs `meshy-dcc` commands and shows their errors in an alert. It refuses to set up from the disk image or from a translocated copy, and asks the user to move it to Applications first. The tray shell (section 3) replaces it later under the same bundle ID.
- **`service install` never touches an app it did not generate.** Only an app with the generated handler's bundle ID (`ai.meshy.dcc.urlhandler`) is replaced or removed. When the Meshy DCC app is in `/Applications` or `~/Applications`, the CLI's `service install` leaves link handling to it, and `service uninstall` keeps it.
- **Windows uses NSIS, not WiX.** NSIS builds on any OS, makes a per-user installer with an uninstaller and an Add/Remove Programs entry in one script, and produces a single `.exe`. An `.msi` for managed deployment can come later.
- **`meshy-dcc-launcher.exe`** (`crates/meshy-dcc-launcher`) is a GUI-subsystem program that runs the `meshy-dcc.exe` next to it with no console window. `meshy-dcc.exe` is a console program, so starting it from a link, the Run key or a shortcut would open a console window. When `service install` finds the launcher next to the CLI, it registers the launcher. A failed `handle-url` or `ui` shows its error in a message box.
- **Windows installer steps:** stop an earlier gateway, replace the files (a file in use is renamed), run `service install`, add the folder to the user PATH, add a Start menu shortcut (`launcher ui`) and an uninstall entry, then start the gateway. There is no welcome page: opening the installer installs. The finish page sends the user back to the web page they came from, names the Start menu entry and offers to open the window (not chosen, so it does not cover that page). Uninstalling reverses each step and keeps `~\.meshy-dcc`.
- **The service's gateway is persistent.** Without `--gateway-persist` the gateway stops 30 s after the last DCC app disconnects, and Send To from the website would find nothing listening. `service install` also restarts a standalone gateway of another version (an earlier install's) onto what it installed; a gateway a DCC app hosts is left alone.
- **The CLI install gets the launcher too.** On Windows the update manifest lists `meshy-dcc-launcher`, and `install.ps1` installs it next to the CLI before `service install`, so a CLI install also opens no console window. `meshy-dcc update` does not replace the launcher; it changes rarely, and the installer or `install.ps1` refreshes it.
- **Release wiring.** The `build` job builds both installers; the Windows one ships from there, with build provenance. The ad hoc signed macOS one stays a run artifact, because an unnotarized app downloaded from the web is blocked by Gatekeeper. The website links to `https://github.com/meshy-dev/meshy-dcc-core/releases/latest/download/<name>`.
- **No Apple credentials in the release workflow yet.** The release workflow holds no Apple signing credential, so the macOS installer is not signed with Developer ID, notarized or published. `build_macos_app.sh --sign` with a notary key does the signing steps once credentials are set up.

Open in stage 1:

- **Signed macOS release.** Developer ID signing and notarization in the release workflow, and publishing the signed disk image, are still to be set up. Notarization has not run with real credentials yet.
- **Windows signing.** No route yet; see 4.3.
- **Windows real-host check:** `docs/windows-validation.md` 6.2.

---

## 1. Motivation & User Experience Goals

With the CLI scripts, users install `meshy-dcc` and `meshy-dcc-server` through `install.sh` / `install.ps1` (which now auto-runs `meshy-dcc service install`). That works cleanly for developers and agent users, but mainstream 3D artists still encounter three friction points:

1. **Terminal friction**: Artists coming from the Meshy web app expect a standard double-click `.dmg` or `.exe` / `.msi` installer rather than pasting a shell command.
2. **OS security warnings**: Unsigned binaries trigger macOS Gatekeeper quarantine prompts and Windows SmartScreen / Smart App Control blocks.
3. **Background visibility & protocol dispatch**: Artists want a menu-bar / system-tray indicator showing connected DCC apps, 1-click access to `meshy-dcc ui`, and native `meshy-dcc://` deep-link handling (especially on macOS, where LaunchServices delivers custom URL schemes via Apple Events `kAEGetURL` rather than POSIX `argv`).

---

## 2. Shared Architecture & Invariants

The desktop installer wraps — rather than forks — the existing Rust runtime (`meshy-dcc` + `meshy-dcc-server`):

```text
Signed Desktop Shell (Menu Bar / System Tray + Native URL Handler)
  ├── Manages resident `meshy-dcc-server` daemon (127.0.0.1:19765, dynamic port fallback -> gateway.json)
  ├── Handles OS `meshy-dcc://open` and `meshy-dcc://import` events natively -> local Confirmation Card
  ├── Opens `meshy-dcc ui` (embedded React UI served by local gateway, or lightweight WebView window)
  └── Exposes `meshy-dcc` CLI on PATH (optional symlink / PATH entry) for AI agents & power users
```

### Non-Negotiable Invariants
- **Single version line**: Desktop bundle version, `meshy-dcc --version`, `meshy-dcc-server --version`, and `meshy_dcc_core` wheel share one semver tag (`vX.Y.Z`).
- **Loopback isolation**: Gateway binds strictly to `127.0.0.1` by default. `/mcp`, `/v1/*`, `/admin/*`, and `/marketplace/ws` remain loopback-only; only `/webapp/v1/*` accepts exact allowlisted Meshy web origins.
- **No credential duplication**: Desktop shell reuses `~/.meshy-dcc/auth.json` (`0600`, single-flight `fs4` refresh lock) via `crates/meshy-dcc-cloud`. Tokens never enter WebView JS context, logs, crash reports, or telemetry.
- **CDN allowlist + explicit confirmation**: `meshy-dcc://import` validates `assets.meshy.ai` / `cdn.meshy.ai` / `assets.meshy.cn` / `cdn.meshy.cn` before starting or invoking any DCC action, and routes through the local Confirmation Card in `meshy-dcc ui` before mutating any scene.
- **Zero-elevation default**: Per-user install (`~/Applications` or `/Applications` drag-to-install on macOS; `%LOCALAPPDATA%\Programs\Meshy DCC` + `HKCU` on Windows) requires no administrator privileges.

---

## 3. macOS Signed & Notarized `.dmg`

### 3.1 Bundle Layout (`Meshy DCC.app`)
- **Bundle ID**: `ai.meshy.dcc.desktop` (supersedes the lightweight `ai.meshy.dcc.urlhandler` helper cleanly on install).
- **Architecture**: `arm64` (Apple Silicon primary; optional Universal2 `lipo` wrapper if x86_64 support is later added).
- **Contents**:
  - `Contents/MacOS/MeshyDCC` — lightweight native Rust binary (AppKit `NSStatusItem` menu-bar tray + `NSAppleEventManager` `kInternetEventClass`/`kAEGetURL` URL handler + child-process supervisor for `meshy-dcc-server`).
  - `Contents/MacOS/meshy-dcc` & `Contents/MacOS/meshy-dcc-server` — co-located CLI and gateway binaries (verified by identical code signature).
  - `Contents/Info.plist` — `LSUIElement = true` (menu-bar app without dock clutter), `CFBundleURLTypes` registering `meshy-dcc`, `LSMinimumSystemVersion = 13.0`.
  - `Contents/Resources/AppIcon.icns` + monochrome template tray icons (`trayTemplate.png`, `trayTemplate@2x.png`).

### 3.2 Native URL Scheme & Login Item
- **Native `kAEGetURL` dispatch**: `NSAppleEventManager` intercepts `meshy-dcc://import?...` and `meshy-dcc://open?...` both on cold launch and while already running, validates the URL with `meshy-dcc-cloud::validate_meshy_cdn_url`, ensures `meshy-dcc-server` is healthy (reading `gateway.json`), enqueues the pending confirmation via `POST /admin/api/pending-imports`, and opens/focuses `meshy-dcc ui`.
- **Login item**: Register via `SMAppService.mainApp` (macOS 13+) with fallback to `~/Library/LaunchAgents/ai.meshy.dcc.gateway.plist`, automatically migrating and removing any legacy CLI LaunchAgent plist to prevent duplicate gateway processes.

### 3.3 Menu-Bar Tray Menu
- Live status line: `Meshy DCC vX.Y.Z · Running (N apps connected)`
- Connected DCC list (Blender, Maya, Substance 3D Painter, etc. — clicking opens Overview)
- **Open Meshy DCC UI** (`http://127.0.0.1:<port>/admin`)
- **Meshy Library** (`http://127.0.0.1:<port>/admin?panel=library`)
- **Manage Connectors** (`http://127.0.0.1:<port>/admin?panel=connectors`)
- **Check for Updates…** / **Launch at Login** toggle
- **Quit Meshy DCC** (gracefully yields/stops the managed gateway daemon)

### 3.4 Code Signing, Notarization & `.dmg` Packaging
1. **Certificates**: Apple Developer ID Application (`Developer ID Application: ...`) stored in CI keychain (ephemeral per job, cleaned up on exit).
2. **Hardened Runtime**: Sign inner binaries first (`meshy-dcc`, `meshy-dcc-server`), then `MeshyDCC`, then the outer `.app` bundle with `codesign --force --options runtime --timestamp --sign "$APPLE_SIGN_IDENTITY"`.
3. **DMG assembly**: Create compressed UDZO `.dmg` (`hdiutil` or `create-dmg`) with `/Applications` symlink and custom volume icon; sign the `.dmg` itself.
4. **Notarization & Stapling**:
   - `xcrun notarytool submit Meshy-DCC-<ver>-macos-arm64.dmg --wait`
   - `xcrun stapler staple Meshy-DCC-<ver>-macos-arm64.dmg`
   - Verify with `spctl --assess --type open --context context:primary-signature -vv Meshy-DCC-<ver>-macos-arm64.dmg`.

---

## 4. Windows Signed `.exe` / `.msi`

### 4.1 Installer & Runtime Layout
- **Install target (per-user, no UAC)**: `%LOCALAPPDATA%\Programs\Meshy DCC\`
  - `meshy-dcc-tray.exe` — Win32 / Rust system tray host (`Shell_NotifyIconW`, hidden message window, no console window via `#![windows_subsystem = "windows"]`).
  - `meshy-dcc.exe` & `meshy-dcc-server.exe` — co-located CLI and gateway binaries.
- **Packaging format**:
  - Primary: **WiX Toolset v4 `.msi`** (clean enterprise deployment, standard Add/Remove Programs uninstall, atomic rollback, `HKCU` registry writing without elevation) wrapped in an optional **Burn `.exe` bootstrapper** for branded 1-click onboarding.
  - Alternative lightweight path: **NSIS / Inno Setup** per-user `.exe` if smaller download size (<15 MB) is prioritized.
- **Registry & PATH registration (installer-managed, cleaned up on uninstall)**:
  - `HKCU\Software\Classes\meshy-dcc` (`(Default) = "URL:Meshy DCC Protocol"`, `URL Protocol = ""`)
  - `HKCU\Software\Classes\meshy-dcc\DefaultIcon` (`"<install>\meshy-dcc-tray.exe",0`)
  - `HKCU\Software\Classes\meshy-dcc\shell\open\command` (`"<install>\meshy-dcc.exe" handle-url "%1"`)
  - `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\MeshyDccTray` (`"<install>\meshy-dcc-tray.exe"`)
  - Append `%LOCALAPPDATA%\Programs\Meshy DCC` to user `PATH` (preserving existing entries; removing cleanly on uninstall) and broadcast `WM_SETTINGCHANGE`.
- **Legacy migration**: Installer removes any prior `HKCU\...\Run\MeshyDccGateway` entry created by CLI `service install` so the tray app is the sole daemon supervisor.

### 4.2 System Tray Behavior
- Uses Win32 `CREATE_NO_WINDOW` when spawning `meshy-dcc-server.exe` and closes inheritable stdout/stderr handles so no console flashes appear.
- Left-click opens `meshy-dcc ui` in the default browser; right-click shows the same menu structure as macOS (Status, Connected DCCs, Meshy Library, Manage Connectors, Check for Updates, Launch at Startup, Quit).
- Graceful shutdown sends `/gateway/yield` or terminates the child gateway cleanly before exiting.

### 4.3 Code Signing (Authenticode)
1. **Certificate**: an EV certificate no longer gives SmartScreen reputation at once; EV- and OV-signed files build reputation the same way over time. Microsoft recommends Azure Artifact Signing (formerly Trusted Signing), which needs a legal entity in the US, Canada, the EU or the UK with at least three years of tax history. Otherwise, an OV or EV certificate in a cloud HSM (for example DigiCert KeyLocker). Until one exists, the installer ships unsigned, and SmartScreen shows "Windows protected your PC" on first download (More info → Run anyway). Smart App Control blocks it outright.
2. **Sign order**:
   - Sign every payload binary (`meshy-dcc.exe`, `meshy-dcc-server.exe`, `meshy-dcc-tray.exe`) with SHA-256 + RFC 3161 timestamp (`signtool sign /fd SHA256 /tr http://timestamp.digicert.com /td SHA256`).
   - Build `.msi` / `.exe` installer.
   - Sign the final `.msi` and `.exe` installer artifact.
   - Verify with `signtool verify /pa /v <artifact>` in CI before upload.

---

## 5. Auto-Update & Zero-Terminal Onboarding

### 5.1 Auto-Update Integration
- Reuses Core's signed release manifest (`meshy-dcc-update-manifest-<platform>.json`) over `cdn.meshy.ai` / `cdn.meshy.cn` with GitHub Releases fallback and SHA-256 verification.
- **macOS**: Downloads verified update archive/binary, verifies Apple code signature (`codesign --verify`), replaces app bundle atomically, and relaunches tray + gateway.
- **Windows**: Reuses Core's proven rename-to-`.meshy-dcc-backup` + staged replacement flow (handling Windows locked running images without error 5) or launches silent `.msi /qn` upgrade when the tray shell itself changes.
- Respects `update_check` user preference in `~/.meshy-dcc/settings.json` and never silently updates while a DCC import job is actively running.

### 5.2 Zero-Terminal Onboarding Flow
1. User downloads signed installer from Meshy web app (or clicks "Install Meshy DCC" when Send To detects no local gateway).
2. Double-clicks `.dmg` (drags to Applications and opens) or runs `.exe` / `.msi` (auto-launches tray on finish).
3. First launch starts `meshy-dcc-server`, registers `meshy-dcc://`, and opens `http://127.0.0.1:19765/admin` directly to the onboarding checklist:
   - Step 1: Sign in with Meshy (OAuth 2.1 browser PKCE — optional for web Send To, unlocks Meshy Library).
   - Step 2: 1-click install connectors for detected local DCC apps (Blender, Maya, 3ds Max, Substance 3D Painter, Unity, Godot, Unreal, Houdini, etc.).
   - Step 3: Optional 1-click AI agent skill installation (`Claude Code`, `Codex`, `Cursor`, etc.).
4. User returns to the Meshy web app; Send To automatically detects `:19765` (or falls back to `meshy-dcc://import` with the local Confirmation Card) and imports immediately.

---

## 6. Engineering Implementation Checklist

### Milestone P3-A: Desktop Tray Shell & Native URL Handler
- [ ] Add `crates/meshy-dcc-tray` workspace crate (no new unvetted network listeners; talks strictly to local gateway HTTP endpoints).
- [ ] Implement macOS `NSStatusItem` + `NSAppleEventManager` (`kAEGetURL`) handler delegating `meshy-dcc://` to `handle-url` / `/admin/api/pending-imports`.
- [ ] Implement Windows `Shell_NotifyIconW` tray host + single-instance named mutex (`Local\MeshyDccTray`) + `CREATE_NO_WINDOW` gateway supervision.
- [ ] Add tray icon live polling (`GET /admin/api/health` and `GET /webapp/v1/status`) and clean shutdown.

### Milestone P3-B: Signed Packaging & CI Automation
- [x] Add `scripts/release/build_macos_app.sh` (`.app` assembly, `codesign`, `.dmg`, `notarytool`, `stapler`, `spctl` gate). Notarization runs when credentials are given; it has not run with real credentials yet.
- [x] Add `scripts/release/build_windows_installer.sh` (NSIS; see section 0). Not done: `signtool` signing and the `signtool verify /pa` gate, which wait for a signing route.
- [ ] Extend `scripts/release/scrub_artifacts.py` to scan desktop shell binaries for build-host paths.
- [x] Extend `.github/workflows/release.yml` to build both installers and publish the `.exe` with the CLI binaries to the GitHub Release and `cdn.meshy.ai` (section 0). Not done: Windows signing; signing and publishing the `.dmg`.

### Milestone P3-C: Real-Machine Verification Gates (Before Public GA)
- [ ] **macOS clean VM**: Download `.dmg` from HTTPS (with `com.apple.quarantine` xattr), verify zero Gatekeeper warnings, launch app, click `meshy-dcc://open?tab=connectors` and `meshy-dcc://import?...` from Safari and Chrome, verify Confirmation Card appears and imports into Blender.
- [ ] **Windows 11 clean VM (SmartScreen + Smart App Control enabled)**: Download signed `.exe`/`.msi` with MOTW (`Zone.Identifier`), verify zero SmartScreen block, verify `HKCU\Software\Classes\meshy-dcc` and tray autostart, test `meshy-dcc://import` from Edge and Chrome, test clean uninstall leaves zero orphan registry keys or running processes.
- [ ] **Upgrade test**: Upgrade from a CLI-only install (0.2.4, or 0.3.0 with `service install`) to Phase 3 Desktop Installer and confirm legacy LaunchAgent / `Run\MeshyDccGateway` is cleanly migrated without port `19765` conflicts.
