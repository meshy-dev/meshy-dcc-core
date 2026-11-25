# Meshy DCC Core — Phase 3 Signed Desktop Installer Technical Plan

**Status**: Planned (Phase 3, following CLI + `service install` in 0.2.4)  
**Targets**: macOS (Apple Silicon / Universal2 signed & notarized `.dmg`) and Windows x64 (Authenticode-signed `.exe` / `.msi`)  
**Product Goal**: Zero-terminal installation, persistent system tray / menu-bar presence, native `meshy-dcc://` protocol handling, and signed silent auto-updates without sacrificing Core's single-version-line or security invariants.

---

## 1. Motivation & User Experience Goals

In 0.2.4, users install `meshy-dcc` and `meshy-dcc-server` through `install.sh` / `install.ps1` (which now auto-runs `meshy-dcc service install`). That works cleanly for developers and agent users, but mainstream 3D artists still encounter three friction points:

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
1. **Certificate**: EV Code Signing certificate or cloud HSM signing (e.g., Azure Trusted Signing / DigiCert KeyLocker) to establish immediate SmartScreen & Smart App Control reputation.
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
- [ ] Add tray icon live polling (`GET /admin/api/health` and `GET /webapp/v1/targets`) and clean shutdown.

### Milestone P3-B: Signed Packaging & CI Automation
- [ ] Add `scripts/release/build_macos_dmg.sh` (`.app` assembly, `codesign`, `.dmg`, `notarytool`, `stapler`, `spctl` gate).
- [ ] Add `scripts/release/build_windows_installer.ps1` (WiX v4 `.wxs` manifest, `signtool` payload + installer signing, `signtool verify /pa` gate).
- [ ] Extend `scripts/release/scrub_artifacts.py` to scan desktop shell binaries for build-host paths.
- [ ] Extend `.github/workflows/release.yml` to build, sign, notarize, verify, and publish `.dmg` and `.msi`/`.exe` alongside CLI binaries and update manifests on `cdn.meshy.ai` / `cdn.meshy.cn` / GitHub Releases.

### Milestone P3-C: Real-Machine Verification Gates (Before Public GA)
- [ ] **macOS clean VM**: Download `.dmg` from HTTPS (with `com.apple.quarantine` xattr), verify zero Gatekeeper warnings, launch app, click `meshy-dcc://open?tab=connectors` and `meshy-dcc://import?...` from Safari and Chrome, verify Confirmation Card appears and imports into Blender.
- [ ] **Windows 11 clean VM (SmartScreen + Smart App Control enabled)**: Download signed `.exe`/`.msi` with MOTW (`Zone.Identifier`), verify zero SmartScreen block, verify `HKCU\Software\Classes\meshy-dcc` and tray autostart, test `meshy-dcc://import` from Edge and Chrome, test clean uninstall leaves zero orphan registry keys or running processes.
- [ ] **Upgrade test**: Upgrade from CLI-only 0.2.4 (`install-cli.sh` / `install-cli.ps1` + `service install`) to Phase 3 Desktop Installer and confirm legacy LaunchAgent / `Run\MeshyDccGateway` is cleanly migrated without port `19765` conflicts.
