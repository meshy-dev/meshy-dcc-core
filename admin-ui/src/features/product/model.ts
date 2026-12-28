/// Pure view logic for the user-facing pages; no React, no fetch.

import type { InstanceRow } from '../../admin-types';
import type { MessageKey } from '../../i18n';
import type { ImportJobStatus, ImportTarget } from './api';
import { DCC_NAMES, dccName } from './catalog';

// ── API payloads (CLI JSON passed through the admin endpoints) ────────────────

export type ConnectorAdapter = {
  name: string;
  version?: string;
  url?: string;
  catalog_install_available: boolean;
  supported_platforms?: string[];
  unavailable_kind?: 'planned' | 'unsupported_platform' | 'core_upgrade_required' | 'revoked';
  min_core_version?: string;
  per_project?: boolean;
  experimental?: boolean;
};

export type InstallReceipt = {
  dcc_type: string;
  adapter_version: string;
  core_version: string;
  installed_at: number;
  project?: string;
  package_dir?: string;
};

export type ConnectorsPayload = {
  dcc_types: { dcc_type: string; adapters: ConnectorAdapter[] }[];
  installed?: InstallReceipt[];
  catalog?: { latest_checked?: boolean };
  disk_versions?: Record<string, string | null | Record<string, string | null>>;
};

type LiveConnector = {
  registered_at_unix?: number | null;
  host_version?: string | null;
  version?: string | null;
  dcc_type: string;
  adapter_version?: string | null;
  unsupported_reason?: string | null;
};

export type AgentRef = { id: string; name?: string; detected?: boolean };

export type AgentTarget = {
  agent: string | null;
  agents: AgentRef[];
  path: string;
  state: 'missing' | 'current' | 'outdated' | 'foreign';
  action: string;
  result?: string;
  error?: string;
};

export type AgentsPayload = { skill: string; digest: string; failed: boolean; targets: AgentTarget[] };

export type InstallReport = {
  status: string;
  dcc_type: string;
  adapter_version: string;
  error?: { code: string; message?: string } | null;
  steps?: { id: string; status: string; message?: string }[];
};

/// `meshy-dcc report` as the gateway returns it: a preview, the intake's
/// receipt, or a failure (`unknown`: the request may have been received).
export type ReportResult =
  | { status: 'preview'; bytes: number; report: unknown }
  | { status: 'sent'; report_id: string; issues_url: string }
  | { status: 'failed' | 'unknown'; error: string };

export type UpdateCheck = { update_available: boolean; latest_version?: string; current_version?: string };

// ── Versions ──────────────────────────────────────────────────────────────────

/// `a` newer than `b`, comparing dotted numbers (pre-release tags ignored).
export function isNewer(a: string | undefined, b: string | undefined): boolean {
  if (!a || !b) return false;
  const parts = (v: string) => v.split(/[-+]/)[0].split('.').map((n) => Number.parseInt(n, 10) || 0);
  const [x, y] = [parts(a), parts(b)];
  for (let i = 0; i < Math.max(x.length, y.length); i += 1) {
    const d = (x[i] ?? 0) - (y[i] ?? 0);
    if (d !== 0) return d > 0;
  }
  return false;
}

// ── Connectors ────────────────────────────────────────────────────────────────

export type ConnectorState = 'installed' | 'available' | 'blocked' | 'soon';

export type ConnectorView = {
  dccType: string;
  name: string;
  state: ConnectorState;
  adapter?: ConnectorAdapter;
  perProject: boolean;
  experimental: boolean;
  installable: boolean;
  installs: InstallReceipt[];
  installedVersion?: string;
  updateAvailable: boolean;
  updates: { project?: string; version?: string }[];
  running: boolean;
  upgradeRequired: boolean;
  restartRequired: boolean;
};

const DISPLAY_ORDER = Object.keys(DCC_NAMES);
const STATE_ORDER: Record<ConnectorState, number> = { installed: 0, available: 1, blocked: 1, soon: 2 };

function displayRank(dccType: string): number {
  const index = DISPLAY_ORDER.indexOf(dccType);
  return index === -1 ? DISPLAY_ORDER.length : index;
}

// The installer and import service use the same key for dash/underscore aliases.
export function connectorKey(dcc: string): string {
  return dcc.toLowerCase().replace(/[^a-z0-9]/g, '');
}

function diskVersion(payload: ConnectorsPayload, dcc: string, running: LiveConnector[]) {
  const profiles = payload.disk_versions?.[dcc];
  if (!profiles || typeof profiles === 'string') return profiles;
  if (!running.length) {
    const newest = Object.keys(profiles).reduce((a, b) => !a || isNewer(b, a) ? b : a, '');
    return profiles[newest] ?? null;
  }
  // A different profile cannot establish that restarting this app will help.
  let oldest: string | undefined;
  for (const row of running) {
    const key = (row.host_version ?? row.version)?.match(/^([0-9]+[.][0-9]+)(?:[.]|$)/)?.[1];
    const version = key ? profiles[key] : undefined;
    if (!version) return version;
    if (!oldest || isNewer(oldest, version)) oldest = version;
  }
  return oldest;
}

export function connectorViews(payload: ConnectorsPayload | undefined, live: LiveConnector[] = []): ConnectorView[] {
  if (!payload) return [];
  const receipts = payload.installed ?? [];
  return payload.dcc_types
    .map((entry): ConnectorView => {
      const adapter = entry.adapters[0];
      const key = connectorKey(entry.dcc_type);
      const installs = receipts.filter((r) => connectorKey(r.dcc_type) === key);
      const installable = Boolean(adapter?.catalog_install_available);
      const running = live.filter((row) => connectorKey(row.dcc_type) === key);
      const upgradeRequired = running.some((row) => row.unsupported_reason === 'adapter_upgrade_required');
      const versions = running.flatMap((row) => row.adapter_version ? [row.adapter_version] : []);
      const oldest = versions.reduce<string | undefined>((a, b) => !a || isNewer(a, b) ? b : a, undefined);
      // Keep offering a global update for old projects until a global receipt exists.
      const globalReceipt = adapter?.per_project ? undefined : installs.filter((r) => !r.project).at(-1);
      const receipt = globalReceipt ?? installs.at(-1);
      const recorded = receipt?.adapter_version;
      // The inventory only returns extracted packages whose marker still exists.
      // A verified global install can supersede a module still loaded in memory.
      const verifiedGlobal = payload.disk_versions?.[entry.dcc_type] === undefined
        && !adapter?.per_project && !receipt?.project && receipt?.package_dir
        && running.every((row) => row.registered_at_unix != null && row.registered_at_unix <= receipt.installed_at);
      const disk = verifiedGlobal && !isNewer(oldest, recorded)
        ? recorded : diskVersion(payload, entry.dcc_type, running);
      const installedVersion = disk === undefined ? oldest ?? recorded : disk ?? undefined;
      const installed = Boolean(installedVersion || (disk === undefined && upgradeRequired));
      const blocked = adapter?.unavailable_kind && adapter.unavailable_kind !== 'planned';
      const state: ConnectorState = installed ? 'installed' : installable ? 'available' : blocked ? 'blocked' : 'soon';
      const latest = adapter?.version;
      // A host can keep the previous module loaded until it restarts.
      const restartRequired = Boolean(disk && !isNewer(latest, disk) && (upgradeRequired || isNewer(disk, oldest)));
      const updates: ConnectorView['updates'] = [];
      if (installable && installed && !restartRequired) {
        if (adapter?.per_project) {
          for (const receipt of latestProjectReceipts(installs)) {
            if (receipt.project && isNewer(latest, receipt.adapter_version)) {
              updates.push({ project: receipt.project, version: receipt.adapter_version });
            }
          }
        }
        // Live instances do not identify an installation folder. Never guess
        // which project to change when only the running version is known.
        if (!updates.length && (isNewer(latest, installedVersion)
          || (upgradeRequired && !isNewer(installedVersion, latest)))) {
          updates.push({ version: installedVersion });
        }
      }
      return {
        dccType: entry.dcc_type,
        name: dccName(entry.dcc_type),
        state,
        adapter,
        perProject: Boolean(adapter?.per_project),
        experimental: Boolean(adapter?.experimental),
        installable,
        installs,
        installedVersion,
        running: running.length > 0,
        upgradeRequired,
        restartRequired,
        updates,
        updateAvailable: updates.length > 0,
      };
    })
    .sort((a, b) => STATE_ORDER[a.state] - STATE_ORDER[b.state]
      || displayRank(a.dccType) - displayRank(b.dccType));
}

function latestProjectReceipts(installs: InstallReceipt[]) {
  const latest = new Map<string, InstallReceipt>();
  for (const receipt of installs) {
    if (!receipt.project) continue;
    const previous = latest.get(receipt.project);
    if (!previous || previous.installed_at <= receipt.installed_at) latest.set(receipt.project, receipt);
  }
  return [...latest.values()];
}

/// Projects the connector went into, newest install per project.
export function connectorProjects(view: ConnectorView) {
  return latestProjectReceipts(view.installs);
}

// ── Instances ─────────────────────────────────────────────────────────────────

export type InstanceTone = 'ready' | 'busy' | 'starting' | 'notResponding';

/// Instances that are leaving (stale, shutting down) are not listed.
export function connectedInstances(rows: InstanceRow[] | undefined): InstanceRow[] {
  return (rows ?? []).filter((row) => !row.stale && row.status !== 'stale' && row.status !== 'shutting_down'
    && !row.dcc_type.startsWith('__'));
}

export function instanceTone(row: InstanceRow): InstanceTone {
  if (row.status === 'unreachable') return 'notResponding';
  // Not every adapter reports dispatch readiness, so only the registry status counts.
  if (row.status === 'booting') return 'starting';
  if (row.status === 'busy') return 'busy';
  return 'ready';
}

export function shortInstanceId(id: string): string {
  return id.replace(/-/g, '').slice(0, 4);
}

/// The scene or project file name, without its folders.
export function sceneLabel(row: InstanceRow): string | null {
  const scene = row.scene?.trim();
  if (!scene) return null;
  return scene.split(/[\\/]/).filter(Boolean).at(-1) ?? scene;
}

/// "Blender 4.5": the host version, reduced to major.minor.
export function appLabel(row: InstanceRow): string {
  const version = row.version?.match(/^\d+(\.\d+)?/)?.[0];
  return version ? `${dccName(row.dcc_type)} ${version}` : dccName(row.dcc_type);
}

export function toneCounts(rows: InstanceRow[]): Record<InstanceTone, number> {
  const counts: Record<InstanceTone, number> = { ready: 0, busy: 0, starting: 0, notResponding: 0 };
  for (const row of rows) counts[instanceTone(row)] += 1;
  return counts;
}

// ── Agents ────────────────────────────────────────────────────────────────────

export type AgentEntry = {
  id: string;
  name: string;
  detected: boolean;
  on: boolean;
  foreign: boolean;
  path: string;
  /// Other agents that read the same skills folder.
  sharedWith: string[];
};

export function agentEntries(payload: AgentsPayload | undefined): AgentEntry[] {
  if (!payload) return [];
  return payload.targets.flatMap((target) => target.agents.map((agent) => ({
    id: agent.id,
    name: agent.name ?? agent.id,
    detected: Boolean(agent.detected),
    on: target.state === 'current' || target.state === 'outdated',
    foreign: target.state === 'foreign',
    // The skill's own folder is `<skills dir>/meshy-dcc`; show the skills dir.
    path: target.path.replace(/[\\/]meshy-dcc$/, ''),
    // Agents installed here first: they are the ones the user will recognise.
    sharedWith: target.agents
      .filter((other) => other.id !== agent.id)
      .sort((a, b) => Number(Boolean(b.detected)) - Number(Boolean(a.detected)))
      .map((other) => other.name ?? other.id),
  })));
}

/// One entry per skills folder, keeping the first; a folder is one switch.
export function onePerFolder(entries: AgentEntry[]): AgentEntry[] {
  const seen = new Set<string>();
  return entries.filter((entry) => !seen.has(entry.path) && Boolean(seen.add(entry.path)));
}

/// `/Users/me/.claude/skills` → `~/.claude/skills`.
export function tildePath(path: string, home: string | null): string {
  if (!home || !path.startsWith(home)) return path;
  return `~${path.slice(home.length)}`;
}

/// The home directory, read off the Claude Code skills path the CLI reports.
export function guessHome(entries: AgentEntry[]): string | null {
  const claude = entries.find((entry) => entry.id === 'claude-code');
  const match = claude?.path.match(/^(.*)[\\/]\.claude[\\/]skills$/);
  return match ? match[1] : null;
}

// ── Get started ───────────────────────────────────────────────────────────────

export type StartProgress = { connectors: boolean; agents: boolean; call: boolean; done: boolean };

export function startProgress(input: {
  connectors: ConnectorView[];
  agents: AgentEntry[];
  successfulCalls: number;
}): StartProgress {
  const connectors = input.connectors.some((c) => c.state === 'installed');
  const agents = input.agents.some((a) => a.on);
  const call = input.successfulCalls > 0;
  return { connectors, agents, call, done: connectors && agents && call };
}

// ── Skills ────────────────────────────────────────────────────────────────────

export type SkillSource = 'builtin' | 'mine' | 'marketplace';

/// A skill in one of the user's folders: picked up by the open app, not yet
/// (needs a reload or fails `meshy-dcc lint`), hidden by a skill of the same
/// name that the app reads first, or for an app that is not open.
export type FolderSkillState = 'active' | 'pending' | 'shadowed' | 'app_closed';

/// `GET /admin/api/skill-library`.
export type SkillLibrary = {
  instances: { instance_id: string; dcc_type: string; skill_count: number; loaded: string[]; error: string | null }[];
  skills: {
    dcc_type: string;
    name: string;
    description: string;
    stage: string | null;
    tool_count: number | null;
    source: SkillSource;
    loaded_on: string[];
  }[];
  folders: {
    path: string;
    /// Set for the per-app default folder.
    dcc_type: string | null;
    /// Set for a folder added on the Skills page.
    custom_id: number | null;
    exists: boolean;
    skills: { name: string; description: string; dcc: string; state: FolderSkillState }[];
  }[];
};

export type SkillReloadResult = {
  ok: boolean;
  reloaded: number;
  failed: number;
  instances: { instance_id: string; dcc_type: string; error?: string }[];
};

export type SkillFilter = 'all' | SkillSource;

export function skillSourceCounts(library: SkillLibrary | undefined): Record<SkillFilter, number> {
  const counts: Record<SkillFilter, number> = { all: 0, builtin: 0, mine: 0, marketplace: 0 };
  for (const skill of library?.skills ?? []) {
    counts.all += 1;
    counts[skill.source] += 1;
  }
  return counts;
}

/// Skills to list: the user's and the marketplace's first, then by app and name.
export function visibleSkills(library: SkillLibrary | undefined, filter: SkillFilter, query: string): SkillLibrary['skills'] {
  const needle = query.trim().toLowerCase();
  const order: Record<SkillSource, number> = { mine: 0, marketplace: 1, builtin: 2 };
  return (library?.skills ?? [])
    .filter((skill) => filter === 'all' || skill.source === filter)
    .filter((skill) => !needle || skill.name.toLowerCase().includes(needle) || skill.description.toLowerCase().includes(needle))
    .sort((a, b) => order[a.source] - order[b.source] || a.dcc_type.localeCompare(b.dcc_type) || a.name.localeCompare(b.name));
}

/// The app a "write me a skill" prompt is for, and its default folder.
export function skillPromptTarget(library: SkillLibrary | undefined): { dccType: string; folder: string } {
  const dccType = library?.instances[0]?.dcc_type ?? library?.folders.find((f) => f.dcc_type)?.dcc_type ?? 'blender';
  const folder = library?.folders.find((f) => f.dcc_type === dccType)?.path ?? `~/.meshy-dcc/${dccType}/skills`;
  return { dccType, folder };
}

/** The gateway can wait for a starting instance inside the import job. */
export function importTargetAvailability(
  target: Pick<ImportTarget, 'import_supported' | 'unsupported_reason' | 'upgrade_command'>,
): { disabled: boolean; note?: MessageKey } {
  if (target.import_supported) return { disabled: false };
  if (target.unsupported_reason === null) return { disabled: false, note: 'product.library.targetStarting' };
  return { disabled: true, note: target.upgrade_command ? 'product.library.targetNeedsUpdate' : 'product.library.targetCannotImport' };
}

/// Why an import into `app` failed: in the page's own words where the user has
/// something to do about it, else as Core says it.
export function importFailureMessage(
  failure: { code?: string; message?: string; retryable?: boolean },
  app: string,
  t: (key: MessageKey, values?: Record<string, string>) => string,
): string {
  if (failure.code === 'launch_timeout' && failure.retryable) return t('product.pendingImport.stillStarting', { app });
  if (failure.code === 'adapter_upgrade_required') return t('product.connectors.upgradeRequired', { app });
  if (failure.code === 'host_restart_required') return t('product.pendingImport.restartRequired', { app });
  if (failure.code === 'multiple_animations_not_supported') return t('product.pendingImport.multipleAnimations', { app });
  return failure.message || t('product.pendingImport.failed');
}

/// What an import into `app` that went through says: `success`, unless its
/// connector warns that some animations of the file were not imported.
export function importedNotice(
  job: Pick<ImportJobStatus, 'readback'>,
  app: string,
  success: string,
  t: (key: MessageKey, values?: Record<string, string | number>) => string,
): { tone: 'ok' | 'warn'; message: string } {
  const { warnings, imported_animation_count: imported, expected_animation_count: expected } = job.readback ?? {};
  if (!warnings?.some((warning) => warning.code === 'missing_animations')) return { tone: 'ok', message: success };
  const counted = imported !== undefined && expected !== undefined && imported < expected;
  return {
    tone: 'warn',
    message: counted
      ? t('product.pendingImport.missingAnimations', { app, imported, expected })
      : t('product.pendingImport.someAnimationsMissing', { app }),
  };
}

/// How the import banners show a job's stage: Meshy preparing the file and
/// the wait for a Meshy account have their own words; the other stages show
/// as the job names them.
export function importStageLabel(stage: string, t: (key: MessageKey) => string): string {
  switch (stage) {
    case 'launching_host':
      return t('product.instance.starting');
    case 'preparing':
      return t('product.pendingImport.stage.meshyPreparing');
    case 'awaiting_account':
      return t('product.pendingImport.stage.awaitingAccount');
    default:
      return stage;
  }
}
