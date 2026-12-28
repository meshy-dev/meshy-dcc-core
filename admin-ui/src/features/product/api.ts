/// Queries and mutations behind the user-facing pages.

import { useIsMutating, useMutation, useQuery, useQueryClient } from '@tanstack/react-query';

import type { MessageKey } from '../../i18n';
import { API_BASE, AdminApiError, adminJsonResponse, apiJson } from '../../admin-ui-core';
import type { AgentsPayload, ConnectorsPayload, InstallReport, ReportResult, SkillLibrary, SkillReloadResult, UpdateCheck } from './model';

const keys = {
  connectors: ['product', 'connectors'] as const,
  agents: ['product', 'agents'] as const,
  skills: ['product', 'skills'] as const,
  update: (version: string) => ['product', 'update', version] as const,
  settings: ['product', 'settings'] as const,
  cloudAuth: ['product', 'cloud', 'auth'] as const,
  cloudLibraries: ['product', 'cloud', 'library'] as const,
  /// `session` comes first: each sign-in has lists of its own.
  cloudLibrary: (session: string | null, kind: string, filter: string, page: number) =>
    ['product', 'cloud', 'library', session, kind, filter, page] as const,
  importTargets: ['product', 'imports', 'targets'] as const,
  pendingImports: ['product', 'pending-imports'] as const,
};

// Installs download and run host installers; give them the gateway's own ceiling.
const INSTALL_TIMEOUT_MS = 11 * 60_000;
const SKILL_TIMEOUT_MS = 70_000;
// The CLI waits 20 s for the intake; the page waits a little longer than that.
const REPORT_TIMEOUT_MS = 30_000;
// Every open app re-scans its folders; a slow host can take a while.
const RELOAD_TIMEOUT_MS = 120_000;

async function postJson<T>(path: string, body: unknown, timeout: number | AbortSignal, method = 'POST'): Promise<T> {
  const res = await fetch(`${API_BASE}${path}`, {
    method,
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(body),
    signal: typeof timeout === 'number' ? AbortSignal.timeout(timeout) : timeout,
  });
  return adminJsonResponse<T>(res, path);
}

/// The `error` code of an admin error envelope (`local_only`, `install_in_progress`, …).
export function errorCode(err: unknown): string | null {
  if (err instanceof AdminApiError && err.payload && typeof err.payload === 'object') {
    const code = (err.payload as { error?: unknown }).error;
    return typeof code === 'string' ? code : null;
  }
  return null;
}

export function errorMessage(err: unknown): string {
  if (err instanceof AdminApiError && err.payload && typeof err.payload === 'object') {
    const message = (err.payload as { message?: unknown }).message;
    if (typeof message === 'string' && message) return message;
  }
  return err instanceof Error ? err.message : String(err);
}

const CLOUD_ERRORS: Record<string, MessageKey> = {
  not_signed_in: 'product.cloud.error.signIn',
  sign_in_unreadable: 'product.cloud.error.signIn',
  account_changed: 'product.cloud.error.accountChanged',
  account_blocked: 'product.cloud.error.blocked',
  api_key_permissions: 'product.cloud.error.permissions',
  cloud_unreachable: 'product.cloud.error.unreachable',
  cloud_rate_limited: 'product.cloud.error.rateLimited',
  cloud_request_refused: 'product.cloud.error.update',
  disallowed_download_url: 'product.cloud.error.update',
  download_refused: 'product.cloud.error.download',
  task_not_found: 'product.cloud.error.notFound',
};

/// What went wrong with a Meshy library call and what to do, by its code. The
/// message in the answer is never shown.
export function cloudErrorKey(err: unknown): MessageKey {
  if (!(err instanceof AdminApiError)) return 'product.cloud.error.core';
  return CLOUD_ERRORS[errorCode(err) ?? ''] ?? 'product.cloud.error.unavailable';
}

export function useConnectorsQuery(enabled = true, refreshOnMount = false) {
  return useQuery({
    queryKey: keys.connectors,
    queryFn: () => apiJson<ConnectorsPayload>('/connectors'),
    enabled,
    staleTime: 60_000,
    refetchOnMount: refreshOnMount ? 'always' : true,
  });
}

type ConnectorProject = {
  path: string;
  name: string;
  engine_version: string | null;
  last_modified_unix: number;
  source: 'unity_hub' | 'godot' | 'unreal' | 'receipt';
  installed: boolean;
  installed_version: string | null;
};

export function useConnectorProjectsQuery(dccType: string, enabled: boolean) {
  return useQuery({
    queryKey: [...keys.connectors, dccType, 'projects'],
    queryFn: () => apiJson<{ projects: ConnectorProject[] }>(`/connectors/${encodeURIComponent(dccType)}/projects`),
    enabled,
    retry: false,
    gcTime: 0,
    refetchOnWindowFocus: false,
  });
}

export function useAgentsQuery(enabled = true) {
  return useQuery({
    queryKey: keys.agents,
    queryFn: () => apiJson<AgentsPayload>('/agents'),
    enabled,
    staleTime: 30_000,
  });
}

export function countConnectorActivity(dcc_type: string, outcome: 'form_opened' | 'form_cancelled' | 'restart_declined') {
  void postJson('/connectors/activity', { dcc_type, outcome }, 3000).catch(() => {});
}

type PickResult = { cancelled: true } | { cancelled: false; path: string };

export function usePickPath() {
  return useMutation({
    gcTime: 0,
    retry: false,
    mutationFn: ({ signal, ...body }: {
      dcc_type: string; mode: 'folder' | 'app'; initial_dir?: string; signal: AbortSignal;
    }) => postJson<PickResult>('/pick-path', body, signal),
  });
}

export function useInstallingConnector() {
  return useIsMutating({ mutationKey: keys.connectors }) > 0;
}

export function useInstallConnector() {
  const client = useQueryClient();
  return useMutation({
    mutationKey: keys.connectors,
    mutationFn: (body: { dcc_type: string; project?: string; dcc_path?: string }) =>
      postJson<InstallReport>('/connectors/install', body, INSTALL_TIMEOUT_MS),
    onSettled: () => client.invalidateQueries({ queryKey: keys.connectors }),
  });
}

/// Never throws: a refusal or a lost connection becomes a `failed` result, and
/// a send with no answer is `unknown` because the report may have arrived.
export function useReport() {
  return useMutation({
    mutationFn: async (body: { summary: string; send: boolean }): Promise<ReportResult> => {
      try {
        return await postJson<ReportResult>('/report', body, REPORT_TIMEOUT_MS);
      } catch (err) {
        // The gateway answers 502 with the CLI's own failed/unknown result.
        const payload = err instanceof AdminApiError ? (err.payload as Partial<ReportResult> | undefined) : undefined;
        if (payload?.status === 'failed' || payload?.status === 'unknown') return payload as ReportResult;
        return { status: body.send && !(err instanceof AdminApiError) ? 'unknown' : 'failed', error: errorMessage(err) };
      }
    },
  });
}

export function useAgentSkill() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (body: { agents: string[]; remove: boolean }) =>
      postJson<AgentsPayload>('/agents/skill', body, SKILL_TIMEOUT_MS),
    onSettled: () => client.invalidateQueries({ queryKey: keys.agents }),
  });
}

/// Polled while the Skills page is open, so skills an agent loads show up.
export function useSkillLibraryQuery() {
  return useQuery({
    queryKey: keys.skills,
    queryFn: () => apiJson<SkillLibrary>('/skill-library'),
    refetchInterval: 5_000,
  });
}

export function useReloadSkills() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: () => postJson<SkillReloadResult>('/skill-library/reload', {}, RELOAD_TIMEOUT_MS),
    onSettled: () => client.invalidateQueries({ queryKey: keys.skills }),
  });
}

/// Adding or removing a folder also makes the open apps reload their skills.
export function useSkillFolder() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: async (change: { add: string } | { remove: number }) => {
      if ('add' in change) return postJson<{ ok: boolean }>('/skill-paths', { path: change.add }, RELOAD_TIMEOUT_MS);
      const path = `/skill-paths/${change.remove}`;
      const res = await fetch(`${API_BASE}${path}`, { method: 'DELETE', signal: AbortSignal.timeout(RELOAD_TIMEOUT_MS) });
      return adminJsonResponse<{ ok: boolean }>(res, path);
    },
    onSettled: () => client.invalidateQueries({ queryKey: keys.skills }),
  });
}

/// `/v1/update/check` sits at the gateway root, next to `/admin`.
function gatewayRootUrl(path: string): string {
  const base = API_BASE.replace(/\/admin\/api\/?$/, '').replace(/\/api\/?$/, '');
  return `${base}${path}`;
}

/// Checked once per page load (it reads the release manifest online, never
/// downloads); `refetch()` checks again.
export type Settings = {
  update_check: boolean;
  /// Anonymous usage telemetry: the saved choice, what overrides it
  /// (`DO_NOT_TRACK`, `MESHY_DCC_TELEMETRY`, `ci`, `debug_build`), whether the
  /// window still owes the first-run banner, and the docs page.
  telemetry?: boolean;
  telemetry_off_reason?: string | null;
  telemetry_notice?: boolean;
  telemetry_docs?: string;
};

/// Preferences shared with the CLI (`~/.meshy-dcc/settings.json`).
export function useSettings() {
  return useQuery({ queryKey: keys.settings, queryFn: () => apiJson<Settings>('/settings'), staleTime: 60_000 });
}

export function useSetUpdateCheck() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (on: boolean) => postJson<Settings>('/settings', { update_check: on }, 10_000, 'PUT'),
    onSuccess: (settings) => client.setQueryData(keys.settings, settings),
  });
}

/// Turn telemetry on or off, or dismiss its banner (either choice also dismisses it).
export function useSetTelemetry() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (change: { telemetry: boolean } | { telemetry_notice_seen: true }) =>
      postJson<Settings>('/settings', change, 10_000, 'PUT'),
    onSuccess: (settings) => client.setQueryData(keys.settings, settings),
  });
}

/// `POST /admin/api/update`: `restarting` means the gateway is about to stop
/// and come back as `target_version`.
export type UpdateNowResult = {
  ok: boolean;
  status: 'restarting' | 'staged' | 'up_to_date';
  target_version?: string | null;
  started_by?: string | null;
};

// Downloads two binaries; the gateway's own ceiling is 15 minutes.
const UPDATE_TIMEOUT_MS = 16 * 60_000;
const RESTART_WAIT_MS = 120_000;

/// Poll `readVersion` until it returns `version`; false if it never does in
/// time. A failed read is the gateway restarting, so polling goes on.
export async function waitForVersion(
  readVersion: () => Promise<string | undefined>,
  version: string,
  { timeoutMs = RESTART_WAIT_MS, intervalMs = 1_000 } = {},
): Promise<boolean> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    await new Promise((resolve) => setTimeout(resolve, intervalMs));
    try {
      if ((await readVersion()) === version) return true;
    } catch {
      // Still restarting.
    }
  }
  return false;
}

/// The gateway did not come back with the new version in time.
export class RestartTimeout extends Error {
  constructor(readonly version: string) {
    super(`the gateway did not come back as ${version}`);
  }
}

/// "Update now": stage, wait for the restarted gateway, then reload the page
/// so everything shows the new version.
export function useUpdateNow() {
  return useMutation({
    mutationFn: async (): Promise<UpdateNowResult> => {
      const result = await postJson<UpdateNowResult>('/update', {}, UPDATE_TIMEOUT_MS);
      if (result.status === 'restarting' && result.target_version) {
        const back = await waitForVersion(
          async () => (await apiJson<{ version?: string }>('/health')).version,
          result.target_version,
        );
        if (!back) throw new RestartTimeout(result.target_version);
        window.location.reload();
      }
      return result;
    },
  });
}

/// The release check. It runs by itself only while the daily check is on;
/// `refetch()` is the "Check for updates" button either way.
export function useUpdateCheck(currentVersion: string | undefined) {
  const automatic = useSettings().data?.update_check ?? false;
  return useQuery({
    queryKey: keys.update(currentVersion ?? ''),
    queryFn: async () => {
      const path = `/v1/update/check?binary=meshy-dcc-server&current_version=${encodeURIComponent(currentVersion ?? '')}`;
      const res = await fetch(gatewayRootUrl(path), { signal: AbortSignal.timeout(20_000) });
      return adminJsonResponse<UpdateCheck>(res, path);
    },
    enabled: Boolean(currentVersion) && automatic,
    retry: false,
    staleTime: 24 * 60 * 60_000,
  });
}

// ── Cloud OAuth 2.1, Meshy Library & Pending Scheme Imports ──────────────────

export type CloudRegion = 'global' | 'cn';

export type CloudAuthStatus = {
  ok?: boolean;
  signed_in: boolean;
  source?: 'o_auth_store' | 'env_api_key' | string | null;
  region?: CloudRegion | string | null;
  issuer?: string | null;
  mcp_resource?: string | null;
  expires_at?: number | null;
  expires_in_secs?: number | null;
  expired?: boolean;
  has_refresh_token?: boolean;
  generation?: number | null;
  /** Names the sign-in or API key, and changes with it. `generation` starts over after a sign-out. */
  session?: string | null;
  /** Meshy refused the stored sign-in: connect again (`signed_in` is false). */
  reauth_required?: boolean;
  /** A sign-in is waiting for the browser. */
  link_pending?: boolean;
  /** Why the last sign-in ended without signing in. */
  link_error?: 'access_denied' | 'exchange_failed' | 'expired' | string | null;
};

/// Whether the stored sign-in can still make cloud calls. An expired access
/// token with a refresh token still counts: the gateway renews it on the next
/// call, and a renewal the server refuses comes back as `not_signed_in`.
export function cloudSessionUsable(status: CloudAuthStatus | undefined): boolean {
  if (!status?.signed_in) return false;
  return !status.expired || Boolean(status.has_refresh_token);
}

export type CloudLoginStartResult = {
  ok: boolean;
  status: 'awaiting_browser';
  authorize_url: string;
  region: CloudRegion;
};

export type CloudLibraryItem = {
  id: string;
  name: string;
  status: string;
  thumbnailUrl?: string;
  createdAt?: string;
  formats: string[];
};

export type ImportTarget = {
  instance_id: string;
  instance_short: string;
  dcc_type: string;
  display_name: string;
  host_version?: string | null;
  adapter_version?: string | null;
  status: string;
  import_supported: boolean;
  unsupported_reason: string | null;
  upgrade_command: string | null;
  /** The connector's declared scene import; null when it cannot import. */
  import_contract: {
    formats: string[];
    accepts_animation: boolean;
    max_file_size_mb: number;
    supports_project_open_options: boolean;
  } | null;
};

export type InstalledDccInfo = {
  dcc_type: string;
  display_name: string;
  adapter_version?: string | null;
  per_project: boolean;
  can_auto_launch: boolean;
  installed: boolean;
};

export type InstallCommand = {
  dcc_type: string;
  per_project: boolean;
  install_command: string;
};

export type ImportTargetsResponse = {
  protocol_version: number;
  instances: ImportTarget[];
  installed_dccs: InstalledDccInfo[];
  install_commands: InstallCommand[];
};

export type ImportCandidateInstance = {
  instance_id: string;
  instance_short: string;
  dcc_type: string;
  display_name: string;
  host_version?: string | null;
  adapter_version?: string | null;
  status: string;
  import_supported: boolean;
  unsupported_reason: string | null;
  upgrade_command: string | null;
};

export type ImportPayload = {
  request_id?: string;
  dcc_type: string;
  instance_id?: string;
  /** A Meshy CDN URL, or */
  url?: string;
  /** an import ticket the gateway redeems with the local Meshy sign-in. */
  ticket?: string;
  /** The model format of a `url`; a ticket names none, Meshy picks one when it is redeemed. */
  format?: string;
  name?: string;
  conflict_policy?: 'ask' | 'close_and_new' | 'import_resource' | string;
  animation?: boolean;
  auto_launch_confirmed?: boolean;
};

export type ImportAccepted = {
  job_id: string;
  request_id: string;
  status: 'running' | 'needs_action' | 'ok' | 'error';
  stage: string;
};

export type ImportConflictError = {
  status: 'error';
  code: string;
  message: string;
  retryable: boolean;
  candidates?: ImportCandidateInstance[];
  can_auto_launch?: boolean;
  per_project?: boolean;
  command?: string;
  supported_formats?: string[];
};

export type ImportJobStatus = {
  job_id: string;
  request_id: string;
  status: 'running' | 'needs_action' | 'ok' | 'error';
  stage: string;
  code?: string;
  message?: string;
  details?: Record<string, unknown>;
  readback?: {
    imported_nodes: string[];
    imported_count: number;
    warnings: Array<{ code: string; message: string }>;
    /** Of the animations the file holds; each left out when the connector did not count it. */
    imported_animation_count?: number;
    expected_animation_count?: number;
  };
  instance_id?: string;
  /** Why the job waits for a Meshy account, while its stage is `awaiting_account`. */
  account_issue?: string;
  duration_ms: number;
  retryable?: boolean;
  command?: string;
  supported_formats?: string[];
};

/**
 * A queued `meshy-dcc://import` link. The list never carries its ticket. A
 * link names no format: Meshy picks one when the ticket is redeemed.
 */
export type PendingImportItem = {
  id: string;
  request_id: string;
  dcc_type: string;
  /** The region of the Meshy website that sent the link. */
  region: CloudRegion;
  name?: string | null;
  created_at_unix: number;
  expires_at_unix: number;
  status: 'pending' | 'confirmed' | 'dismissed';
  /** The job the link's current attempt started: a reloaded page follows it. */
  job_id?: string;
};

/// Normalize Hosted MCP `list_tasks` responses into renderable library cards.
export function extractLibraryItems(payload: unknown): CloudLibraryItem[] {
  const root = payload && typeof payload === 'object' ? (payload as Record<string, unknown>) : null;
  const rawList = Array.isArray(payload)
    ? payload
    : Array.isArray(root?.items)
      ? root.items
      : Array.isArray(root?.tasks)
        ? root.tasks
        : Array.isArray(root?.results)
          ? root.results
          : Array.isArray(root?.data)
            ? root.data
            : [];

  const items: CloudLibraryItem[] = [];
  for (const entry of rawList) {
    if (!entry || typeof entry !== 'object') continue;
    const obj = entry as Record<string, unknown>;
    const rawId = obj.id ?? obj.task_id ?? obj.taskId;
    if (typeof rawId !== 'string' || !rawId.trim()) continue;
    const rawName = obj.name ?? obj.prompt ?? obj.title;
    const name = typeof rawName === 'string' && rawName.trim() ? rawName.trim() : rawId;
    const status = typeof obj.status === 'string' ? obj.status : 'SUCCEEDED';
    const thumb = obj.thumbnail_url ?? obj.thumbnailUrl ?? obj.preview_url;
    const created = obj.created_at ?? obj.createdAt;
    const formatsSet = new Set<string>();
    const modelUrls = obj.model_urls ?? obj.modelUrls;
    if (modelUrls && typeof modelUrls === 'object') {
      for (const [fmt, val] of Object.entries(modelUrls as Record<string, unknown>)) {
        if (typeof val === 'string' && val.trim()) {
          formatsSet.add(fmt.toLowerCase());
        }
      }
    }
    if (Array.isArray(obj.formats)) {
      for (const fmt of obj.formats) {
        if (typeof fmt === 'string' && fmt.trim()) formatsSet.add(fmt.toLowerCase());
      }
    }
    if (formatsSet.size === 0) {
      formatsSet.add('glb');
      formatsSet.add('fbx');
      formatsSet.add('obj');
    }
    items.push({
      id: rawId.trim(),
      name,
      status,
      thumbnailUrl: typeof thumb === 'string' && thumb.trim() ? thumb.trim() : undefined,
      createdAt: typeof created === 'string' || typeof created === 'number' ? String(created) : undefined,
      formats: [...formatsSet],
    });
  }
  return items;
}

/// How often a visible page looks for a sign-in made elsewhere: in a terminal
/// or another tab. A request for a session that is over finds out sooner.
const AUTH_POLL_MS = 5_000;

export function useCloudAuthStatus(enabled = true, polling = false) {
  const client = useQueryClient();
  return useQuery({
    queryKey: keys.cloudAuth,
    queryFn: async () => {
      const status = await apiJson<CloudAuthStatus>('/cloud/auth/status');
      // Lists of any other sign-in go.
      client.removeQueries({
        queryKey: keys.cloudLibraries,
        predicate: ({ queryKey }) => queryKey[3] !== (status.session ?? null),
      });
      return status;
    },
    enabled,
    staleTime: AUTH_POLL_MS,
    refetchInterval: polling ? 2_000 : AUTH_POLL_MS,
    refetchOnWindowFocus: 'always',
  });
}

export function useCloudLogin() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (region: CloudRegion) =>
      postJson<CloudLoginStartResult>('/cloud/auth/login', { region }, 15_000),
    // The refetch also drops a status read still in flight, so a read sent
    // before the sign-in started never lands after it.
    onSuccess: () => void client.invalidateQueries({ queryKey: keys.cloudAuth }),
  });
}

export function useCloudLogout() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: () => postJson<{ ok: boolean; signed_in: boolean }>('/cloud/auth/logout', {}, 15_000),
    // The sign-in is over whatever the status says next: with an API key set,
    // the gateway goes on with the key and still reads as signed in.
    onSuccess: () => {
      client.setQueryData<CloudAuthStatus>(keys.cloudAuth, (status) =>
        status && { ...status, signed_in: false, generation: null, session: null });
      client.removeQueries({ queryKey: keys.cloudLibraries });
      void client.invalidateQueries({ queryKey: keys.cloudAuth });
    },
  });
}

/// The filters Meshy lists models by. It has no text search, and images take
/// no filter.
export const LIBRARY_FILTERS = ['all', 'untextured', 'textured', 'animation'] as const;
export type LibraryFilter = (typeof LIBRARY_FILTERS)[number];

export function useCloudLibraryQuery(
  params: { kind: 'models' | 'images'; filter: LibraryFilter; page: number; pageSize?: number; session: string | null },
  enabled: boolean,
) {
  const client = useQueryClient();
  const filter = params.kind === 'models' ? params.filter : 'all';
  return useQuery({
    queryKey: keys.cloudLibrary(params.session, params.kind, filter, params.page),
    queryFn: async () => {
      const qs = new URLSearchParams();
      qs.set('kind', params.kind);
      qs.set('page', String(params.page));
      qs.set('page_size', String(params.pageSize ?? 20));
      if (filter !== 'all') qs.set('filter', filter);
      // The gateway answers only as this sign-in, so an answer always belongs
      // to the key it is cached under.
      if (params.session) qs.set('session', params.session);
      try {
        return await apiJson<{ ok: boolean; data: unknown }>(`/cloud/library?${qs.toString()}`);
      } catch (err) {
        // The sign-in may be over or another one: read it before showing the
        // error, so the last account's list never stands beside it.
        await client.refetchQueries({ queryKey: keys.cloudAuth });
        throw err;
      }
    },
    enabled,
    staleTime: 30_000,
    retry: false,
  });
}

/// Read the sign-in again, after a call found another one in its place.
export function useRefreshCloudAuth() {
  const client = useQueryClient();
  return () => client.refetchQueries({ queryKey: keys.cloudAuth });
}

export async function resolveCloudDownload(body: {
  task_id: string;
  format: string;
  dcc_type: string;
  session?: string;
}): Promise<{ ok: boolean; url: string; format: string; task_id: string }> {
  return postJson('/cloud/library/resolve-download', body, 30_000);
}

/**
 * The gateway's import routes for this page (`/admin/api/imports/*`). They
 * answer only this page on this computer and work whether or not imports from
 * the Meshy website are turned on.
 */
const IMPORTS_PATH = '/imports';

const TARGET_TIMEOUT_MS = 10_000;

async function readImportTargets(signal: AbortSignal): Promise<ImportTargetsResponse> {
  const path = `${IMPORTS_PATH}/targets`;
  const res = await fetch(`${API_BASE}${path}`, { signal });
  return adminJsonResponse<ImportTargetsResponse>(res, path);
}

export function fetchImportTargets() {
  return readImportTargets(AbortSignal.timeout(TARGET_TIMEOUT_MS));
}

// A library download needs the connector's formats before it can be submitted.
// Bound all reads together and never switch to another running instance.
export async function waitForImportTarget(instanceId: string) {
  const deadline = Date.now() + TARGET_TIMEOUT_MS;
  const signal = AbortSignal.timeout(TARGET_TIMEOUT_MS);
  try {
    while (Date.now() < deadline) {
      const { instances } = await readImportTargets(signal);
      const target = instances.find((row) => row.instance_id === instanceId);
      if (!target || target.import_supported || target.unsupported_reason) return target;
      await new Promise((resolve) => setTimeout(resolve, 500));
    }
  } catch (err) {
    if (!signal.aborted) throw err;
  }
  return null;
}

export function useImportTargets(enabled = true) {
  return useQuery({
    queryKey: keys.importTargets,
    queryFn: fetchImportTargets,
    enabled,
    refetchInterval: enabled ? 5_000 : false,
  });
}

export async function submitImport(
  payload: ImportPayload,
): Promise<{ accepted: ImportAccepted } | { conflict: ImportConflictError }> {
  const path = `${IMPORTS_PATH}/import`;
  const res = await fetch(`${API_BASE}${path}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
    body: JSON.stringify(payload),
    signal: AbortSignal.timeout(30_000),
  });
  if (res.status === 409) {
    const conflict = (await res.json()) as ImportConflictError;
    return { conflict };
  }
  const accepted = await adminJsonResponse<ImportAccepted>(res, path);
  return { accepted };
}

export async function fetchImportJob(jobId: string): Promise<ImportJobStatus> {
  const path = `${IMPORTS_PATH}/jobs/${encodeURIComponent(jobId)}`;
  const res = await fetch(`${API_BASE}${path}`, {
    headers: { Accept: 'application/json' },
    signal: AbortSignal.timeout(15_000),
  });
  return adminJsonResponse<ImportJobStatus>(res, path);
}

/** A way to continue an import that waits for the user. */
export type ResolvePolicy = 'close_and_new' | 'import_resource';

/** The ways to continue `job` it offers (`details.allowed_policies`). */
export function allowedResolvePolicies(job: ImportJobStatus): ResolvePolicy[] {
  const offered = job.details?.allowed_policies;
  const known: ResolvePolicy[] = ['close_and_new', 'import_resource'];
  if (!Array.isArray(offered)) return known;
  return known.filter((policy) => offered.includes(policy));
}

export async function resolveImportJob(
  jobId: string,
  conflictPolicy: ResolvePolicy | 'cancel',
): Promise<ImportAccepted> {
  const path = `${IMPORTS_PATH}/jobs/${encodeURIComponent(jobId)}/resolve`;
  const res = await fetch(`${API_BASE}${path}`, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', Accept: 'application/json' },
    body: JSON.stringify({ conflict_policy: conflictPolicy }),
    signal: AbortSignal.timeout(30_000),
  });
  return adminJsonResponse<ImportAccepted>(res, path);
}

/**
 * Cancel an import job before its import call starts. Resolves with the job
 * (cancelled, or as it ended), or `null` when the import has started and
 * the job cannot be cancelled any more.
 */
export async function cancelImportJob(jobId: string): Promise<ImportJobStatus | null> {
  const path = `${IMPORTS_PATH}/jobs/${encodeURIComponent(jobId)}/cancel`;
  const res = await fetch(`${API_BASE}${path}`, {
    method: 'POST',
    headers: { Accept: 'application/json' },
    signal: AbortSignal.timeout(15_000),
  });
  if (res.status === 409) return null;
  return adminJsonResponse<ImportJobStatus>(res, path);
}

/** How much longer than the gateway's own limits the page waits for a job. */
const WAIT_MARGIN_MS = 30_000;

/** How long the page waits for a job apart from Meshy preparing the file
 * and the job waiting for a Meshy account: the gateway's limits for the
 * rest of the job (starting the app and waiting for it to connect, 90 s
 * each; redeeming and downloading with retries, 5 min in all; the import
 * call, up to 10 min), and a little more. The gateway ends every job by then, so
 * the page never gives up on a job that still runs and lets the user send
 * it again. The gateway's `import` module has these limits as
 * `JOB_LIMIT_WITHOUT_PREPARING`. */
const JOB_WAIT_MS = (90 + 90 + 300 + 600) * 1000 + WAIT_MARGIN_MS;

/** The stages the gateway limits on their own, how long waiting for a job
 * stops in each (the gateway's ten minutes of each, `PREPARE_LIMIT` and
 * `ACCOUNT_WAIT_LIMIT`, and a little more), and why. */
const STAGES_WITH_THEIR_OWN_LIMIT = new Map([
  ['preparing', { limitMs: 600_000 + WAIT_MARGIN_MS, why: 'Meshy was still preparing the file after 10 minutes' }],
  [
    'awaiting_account',
    { limitMs: 600_000 + WAIT_MARGIN_MS, why: 'it was still waiting for a Meshy account after 10 minutes' },
  ],
]);

/**
 * Poll `jobId` until it no longer runs. Aborting `signal` stops the polls:
 * the promise rejects, and `onProgress` sees no answer after that.
 */
export async function pollImportJobUntilSettled(
  jobId: string,
  onProgress?: (job: ImportJobStatus) => void,
  timeoutMs = JOB_WAIT_MS,
  signal?: AbortSignal,
): Promise<ImportJobStatus> {
  // Meshy preparing the file and the job waiting for a Meshy account do
  // not count toward the wait: the gateway gives each ten minutes of its
  // own. A job that stays in one past them does not keep the page waiting.
  // As at the gateway, each counts across the job: also when a new sign-in
  // redeems the ticket from the start, and whether or not the page saw the
  // wait for an account between.
  let deadline = Date.now() + timeoutMs;
  const spent = new Map<string, number>();
  let current: { stage: string; since: number } | undefined;
  for (;;) {
    const now = Date.now();
    const own = current && STAGES_WITH_THEIR_OWN_LIMIT.get(current.stage);
    if (current === undefined || own === undefined) {
      if (now >= deadline) {
        throw new Error('Timed out waiting for import job to finish');
      }
    } else if ((spent.get(current.stage) ?? 0) + (now - current.since) > own.limitMs) {
      throw new Error(`Timed out waiting for import job to finish: ${own.why}`);
    }
    signal?.throwIfAborted();
    const job = await fetchImportJob(jobId);
    signal?.throwIfAborted();
    onProgress?.(job);
    if (job.status !== 'running') {
      return job;
    }
    const stage = STAGES_WITH_THEIR_OWN_LIMIT.has(job.stage) ? job.stage : undefined;
    if (current?.stage !== stage) {
      const seen = Date.now();
      if (current !== undefined) {
        deadline += seen - current.since;
        spent.set(current.stage, (spent.get(current.stage) ?? 0) + seen - current.since);
      }
      current = stage === undefined ? undefined : { stage, since: seen };
    }
    await new Promise<void>((resolve) => {
      const done = () => {
        clearTimeout(timer);
        signal?.removeEventListener('abort', done);
        resolve();
      };
      const timer = setTimeout(done, 600);
      signal?.addEventListener('abort', done, { once: true });
    });
  }
}

export function usePendingImportsQuery(enabled = true) {
  return useQuery({
    queryKey: keys.pendingImports,
    queryFn: () => apiJson<{ ok: boolean; items: PendingImportItem[] }>('/pending-imports'),
    enabled,
    refetchInterval: enabled ? 4_000 : false,
  });
}

export function useConfirmPendingImport() {
  return useMutation({
    mutationFn: (body: {
      id: string;
      instance_id?: string;
      conflict_policy?: string;
      auto_launch_confirmed?: boolean;
      mark_confirmed?: boolean;
      new_attempt?: boolean;
    }) =>
      // `job_id`: the job this link's current attempt already started.
      postJson<{ ok: boolean; id: string; import_request: ImportPayload; job_id?: string }>(
        `/pending-imports/${encodeURIComponent(body.id)}/confirm`,
        {
          instance_id: body.instance_id,
          conflict_policy: body.conflict_policy,
          auto_launch_confirmed: body.auto_launch_confirmed,
          mark_confirmed: body.mark_confirmed,
          new_attempt: body.new_attempt || undefined,
        },
        30_000,
      ),
  });
}

export function useDismissPendingImport() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: (id: string) =>
      postJson<{ ok: boolean }>(`/pending-imports/${encodeURIComponent(id)}/dismiss`, {}, 10_000),
    onSettled: () => void client.invalidateQueries({ queryKey: keys.pendingImports }),
  });
}
