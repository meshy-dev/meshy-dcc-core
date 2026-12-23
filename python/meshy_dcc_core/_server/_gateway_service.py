"""The background service that ``meshy-dcc service install`` registers.

With a service registered for the gateway's endpoint, a gateway a host starts
stays up after the host closes, and on macOS launchd runs it, so it comes back
after a crash. The Rust launchers follow the same rules
(``crates/meshy-dcc-gateway-ensure/src/registered_service.rs``).
"""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
import sys

from meshy_dcc_core._server._gateway_server_bin import _MACOS_LAUNCH_AGENT_PLIST
from meshy_dcc_core._server._gateway_server_bin import _WINDOWS_RUN_KEY
from meshy_dcc_core._server._gateway_server_bin import _WINDOWS_RUN_VALUE_NAME
from meshy_dcc_core.constants import ENV_DISCOVER_MDNS
from meshy_dcc_core.constants import ENV_GATEWAY_REMOTE_PORT
from meshy_dcc_core.constants import ENV_NO_ADMIN
from meshy_dcc_core.constants import ENV_SEMANTIC_SEARCH_ENABLED
from meshy_dcc_core.constants import ENV_SETTINGS_FILE
from meshy_dcc_core.constants import ENV_TELEMETRY
from meshy_dcc_core.constants import SERVICE_BLIND_ENV

_DEFAULT_GATEWAY_PORT = 19765
_LAUNCHCTL_TIMEOUT_SECS = 10.0
# On/off gateway options a host's environment can set.
_OPTIONS = {
    ENV_NO_ADMIN: "--no-admin",
    ENV_DISCOVER_MDNS: "--discover-mdns",
    ENV_SEMANTIC_SEARCH_ENABLED: "--semantic-search-enabled",
}

# CI_VARS in crates/meshy-dcc-updater/src/telemetry.rs.
_CI_VARS = (
    "CI",
    "GITHUB_ACTIONS",
    "GITLAB_CI",
    "BUILDKITE",
    "CIRCLECI",
    "TRAVIS",
    "JENKINS_URL",
    "TEAMCITY_VERSION",
    "TF_BUILD",
    "BITBUCKET_BUILD_NUMBER",
    "CODEBUILD_BUILD_ID",
    "DRONE",
)


def _launch_agent_path() -> Path:
    return Path.home() / "Library" / "LaunchAgents" / _MACOS_LAUNCH_AGENT_PLIST


def _registered_command() -> list[str]:
    """Return the command the service runs, or an empty list without a service."""
    try:
        if sys.platform == "darwin":
            import plistlib

            with _launch_agent_path().open("rb") as handle:
                arguments = plistlib.load(handle).get("ProgramArguments")
            return [str(argument) for argument in arguments]
        if os.name == "nt":
            import winreg

            with winreg.OpenKey(winreg.HKEY_CURRENT_USER, _WINDOWS_RUN_KEY) as key:  # type: ignore[attr-defined]
                command, _kind = winreg.QueryValueEx(key, _WINDOWS_RUN_VALUE_NAME)  # type: ignore[attr-defined]
            return str(command).split()
    except Exception:
        # No service, or a registration that cannot be read.
        return []
    return []


def registered_service_command(host: str, port: int) -> list[str]:
    """Return the service's command when it serves *host*:*port*, else an empty list."""
    command = _registered_command()
    if not command or host not in ("127.0.0.1", "localhost"):
        return []
    own_port = str(_DEFAULT_GATEWAY_PORT)
    if "--port" in command[:-1]:
        own_port = command[command.index("--port") + 1]
    return command if own_port == str(port) else []


class LaunchdService:
    """The loaded LaunchAgent, for a gateway launchd can start as described."""

    def __init__(self) -> None:
        self._target = f"gui/{os.getuid()}/{Path(_MACOS_LAUNCH_AGENT_PLIST).stem}"

    def field(self, name: str) -> str | None:
        """Return a field of the job; its own fields precede those of its sections."""
        for line in (_launchctl("print", self._target) or "").splitlines():
            key, separator, value = line.strip().partition(" = ")
            if separator and key == name:
                return value
        return None

    def environment(self) -> dict[str, str]:
        """Return the variables launchd starts the job with next.

        They are ``NAME => value`` lines in the sections for the inherited, the
        default and the job's own environment, where a later section wins.
        """
        variables: dict[str, str] = {}
        in_environment = False
        for line in map(str.lstrip, (_launchctl("print", self._target) or "").splitlines()):
            name, separator, value = line.partition(" =>")
            if separator and in_environment:
                variables[name] = value[1:]
            elif line.endswith(" = {"):
                in_environment = line == "environment = {" or line.endswith(" environment = {")
            elif line == "}":
                in_environment = False
        return variables

    def pid(self) -> int | None:
        """Return the process launchd runs for the service now."""
        value = self.field("pid")
        return int(value) if value and value.isdigit() else None

    def start(self) -> bool:
        """Ask launchd to start the service. Does nothing while it runs."""
        return _launchctl("kickstart", self._target) is not None


def start_registered_service(cmd: list[str], env: dict[str, str], registry_path: Path) -> LaunchdService | None:
    """Have launchd start the gateway that *cmd* and *env* describe.

    Returns ``None``, so the caller launches it, when there is no such service,
    launchd has not loaded it, or it would run something else: another program
    or registry, a network listener, an idle timeout, different options,
    without a setting of *env* or with telemetry *env* turns off.
    """
    if sys.platform != "darwin":
        return None

    def option(name: str) -> str:
        return cmd[cmd.index(name) + 1] if name in cmd else ""

    service = registered_service_command(option("--host"), int(option("--port") or 0))
    persists = "--gateway-persist" in cmd or option("--gateway-idle-timeout-secs") == "0"
    if not service or not persists:
        return None
    if (env.get(ENV_GATEWAY_REMOTE_PORT) or "0").strip() not in ("", "0"):
        return None
    home_registry = Path.home() / ".meshy-dcc" / "registry"
    if not _same_path(cmd[0], service[0]) or not _same_path(registry_path, home_registry):
        return None
    launchd = LaunchdService()
    # launchd knows jobs by user and label only; the path tells whose this is.
    loaded_from = launchd.field("path")
    if loaded_from is None or not _same_path(loaded_from, _launch_agent_path()):
        return None
    return launchd if _does_as_asked(service, launchd.environment(), env) and launchd.start() else None


def _does_as_asked(service: list[str], service_env: dict[str, str], env: dict[str, str]) -> bool:
    """Whether the service has the settings of *env* and sends no telemetry *env* turns off."""
    for variable, flag in _OPTIONS.items():
        # Off has to be set as well, or the next restart does not know of it.
        wanted = _switch(env.get(variable))
        has = _switch(service_env.get(variable))
        if flag in service or f"{flag}=false" in service:
            has = flag in service
        if wanted is not None and wanted != has:
            return False
    if any(env.get(name) and env[name] != service_env.get(name) for name in SERVICE_BLIND_ENV):
        return False
    return not _turns_telemetry_off(env) or _turns_telemetry_off(service_env) or _saved_telemetry_off(env, service_env)


def _turns_telemetry_off(env: dict[str, str]) -> bool:
    """Whether a variable of *env* opts out, or it is a CI environment."""
    return not _is_on(env.get(ENV_TELEMETRY, "1")) or any(
        _is_on(env.get(name, "")) for name in ("DO_NOT_TRACK", *_CI_VARS)
    )


def _saved_telemetry_off(env: dict[str, str], service_env: dict[str, str]) -> bool:
    """Whether the saved setting the service reads is off; unreadable counts as on."""
    path = env.get(ENV_SETTINGS_FILE) or ""
    # A relative path is another file in the service's directory.
    if path != (service_env.get(ENV_SETTINGS_FILE) or "") or (path and not Path(path).is_absolute()):
        return False
    try:
        saved = Path(path) if path else Path.home() / ".meshy-dcc" / "settings.json"
        return json.loads(saved.read_text(encoding="utf-8")).get("telemetry") is False
    except (OSError, ValueError, AttributeError):
        return False


def _switch(value: str | None) -> bool | None:
    """Return the on/off *value* of a gateway option; ``None`` when it is neither."""
    value = (value or "").strip().lower()
    if value in ("1", "true", "t", "yes", "y", "on"):
        return True
    return False if value in ("0", "false", "f", "no", "n", "off") else None


def _is_on(value: str) -> bool:
    return value.strip().lower() not in ("", "0", "false", "no", "off")


def _same_path(left: str | Path, right: str | Path) -> bool:
    return os.path.realpath(str(left)) == os.path.realpath(str(right))


def _launchctl(*args: str) -> str | None:
    """Run ``launchctl``; return its output when it succeeded."""
    try:
        result = subprocess.run(
            ["launchctl", *args],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=_LAUNCHCTL_TIMEOUT_SECS,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return result.stdout.decode("utf-8", "replace") if result.returncode == 0 else None
