import { useEffect, useMemo, useRef, useState } from 'react';

import type { Panel } from '../../admin-types';
import {
  cloudErrorKey,
  cloudSessionUsable,
  errorCode,
  errorMessage,
  extractLibraryItems,
  LIBRARY_FILTERS,
  pollImportJobUntilSettled,
  resolveCloudDownload,
  resolveImportJob,
  submitImport,
  useCloudAuthStatus,
  useCloudLibraryQuery,
  useCloudLogin,
  useCloudLogout,
  useImportTargets,
  useRefreshCloudAuth,
  type CloudLibraryItem,
  type CloudRegion,
  type LibraryFilter,
  type ImportCandidateInstance,
  type ImportTarget,
  type ResolvePolicy,
  allowedResolvePolicies,
} from './api';
import { dccName } from './catalog';
import { importStageLabel } from './model';
import { Command, DccLogo, ExternalLink, Icon, Tag, regionName, type T } from './ui';

type SendState =
  | { kind: 'idle' }
  | { kind: 'sending'; stage: string }
  | { kind: 'ambiguous'; message: string; candidates: ImportCandidateInstance[]; format: string }
  | { kind: 'confirm_launch'; message: string; format: string }
  | { kind: 'needs_action'; jobId: string; message: string; policies: ResolvePolicy[] }
  | { kind: 'ok'; message: string }
  | { kind: 'error'; message: string };

type TargetOption = {
  key: string;
  dccType: string;
  instanceId?: string;
  label: string;
  online: boolean;
  canAutoLaunch: boolean;
  supportsConflictPolicy: boolean;
  formats: string[];
  /** Why a live instance cannot take imports now. */
  unavailable?: 'update' | 'starting' | 'unsupported';
};

function unavailableReason(inst: ImportTarget): TargetOption['unavailable'] {
  if (inst.import_supported) return undefined;
  if (inst.unsupported_reason === null) return 'starting';
  return inst.upgrade_command ? 'update' : 'unsupported';
}

function buildTargetOptions(
  instances: ImportTarget[],
  installed: Array<{ dcc_type: string; display_name: string; installed: boolean; can_auto_launch: boolean; per_project: boolean }>,
): TargetOption[] {
  const options: TargetOption[] = [];
  const connectedDccs = new Set<string>();

  for (const inst of instances) {
    connectedDccs.add(inst.dcc_type);
    options.push({
      key: `inst:${inst.instance_id}`,
      dccType: inst.dcc_type,
      instanceId: inst.instance_id,
      label: `${[...new Set([dccName(inst.dcc_type), inst.display_name])].filter(Boolean).join(' ')} (${inst.instance_short})`,
      online: true,
      canAutoLaunch: false,
      supportsConflictPolicy: inst.import_contract?.supports_project_open_options ?? false,
      formats: inst.import_contract?.formats ?? ['glb', 'fbx', 'obj'],
      unavailable: unavailableReason(inst),
    });
  }

  for (const info of installed) {
    if (!info.installed || connectedDccs.has(info.dcc_type)) continue;
    options.push({
      key: `dcc:${info.dcc_type}`,
      dccType: info.dcc_type,
      label: dccName(info.dcc_type),
      online: false,
      canAutoLaunch: info.can_auto_launch,
      supportsConflictPolicy: info.dcc_type === 'substance3d_painter',
      formats: ['glb', 'fbx', 'obj'],
    });
  }

  return options;
}

export function LibraryPanel(props: {
  t: T;
  local: boolean;
  cloudEnabled?: boolean;
  cloudQueriesEnabled?: boolean;
  onNavigate: (panel: Panel) => void;
}) {
  const { t, local } = props;
  const cloudEnabled = props.cloudEnabled ?? true;
  const cloudQueriesEnabled = props.cloudQueriesEnabled ?? cloudEnabled;
  const [loginRegion, setLoginRegion] = useState<CloudRegion>('global');
  const [pendingAuthorizeUrl, setPendingAuthorizeUrl] = useState<string | null>(null);
  const [kind, setKind] = useState<'models' | 'images'>('models');
  const [filter, setFilter] = useState<LibraryFilter>('all');
  const [page, setPage] = useState(1);
  const [selectedTargetKey, setSelectedTargetKey] = useState('');
  const [conflictPolicy, setConflictPolicy] = useState<'ask' | 'close_and_new' | 'import_resource'>('ask');
  const [sendStates, setSendStates] = useState<Record<string, SendState>>({});

  const authQuery = useCloudAuthStatus(local && cloudQueriesEnabled, Boolean(pendingAuthorizeUrl));
  const loginMutation = useCloudLogin();
  const logoutMutation = useCloudLogout();
  const targetsQuery = useImportTargets(local && cloudQueriesEnabled);

  const refreshAuth = useRefreshCloudAuth();

  const sessionUsable = cloudEnabled && cloudSessionUsable(authQuery.data);
  const session = authQuery.data?.session ?? null;
  // Another account starts at its first page, without the last one's sends.
  const [listSession, setListSession] = useState(session);
  if (session !== listSession) {
    setListSession(session);
    setPage(1);
    setSendStates({});
  }
  const libraryQuery = useCloudLibraryQuery(
    { kind, filter, page, pageSize: 20, session },
    local && cloudQueriesEnabled && sessionUsable,
  );
  // A filter or page still loading, or one that failed, leaves the last list
  // of the same kind and sign-in in place.
  const listScope = `${session ?? ''}:${kind}`;
  const lastList = useRef<{ scope: string; data: unknown } | null>(null);
  useEffect(() => {
    lastList.current = null;
  }, [sessionUsable, session]);
  useEffect(() => {
    if (libraryQuery.data) lastList.current = { scope: listScope, data: libraryQuery.data.data };
  }, [libraryQuery.data, listScope]);
  const listData = libraryQuery.data?.data
    ?? (lastList.current?.scope === listScope ? lastList.current.data : undefined);
  // The gateway renews an expired session on the library call; only a
  // renewal it could not make sends the user back to sign-in.
  const signedIn = sessionUsable && errorCode(libraryQuery.error) !== 'not_signed_in';
  const region = authQuery.data?.region;

  useEffect(() => {
    if (signedIn && pendingAuthorizeUrl) {
      setPendingAuthorizeUrl(null);
    }
  }, [signedIn, pendingAuthorizeUrl]);

  const targetOptions = useMemo(
    () => buildTargetOptions(targetsQuery.data?.instances ?? [], targetsQuery.data?.installed_dccs ?? []),
    [targetsQuery.data?.instances, targetsQuery.data?.installed_dccs],
  );

  useEffect(() => {
    if (targetOptions.length === 0) return;
    if (!selectedTargetKey || !targetOptions.some((opt) => opt.key === selectedTargetKey)) {
      setSelectedTargetKey((targetOptions.find((opt) => !opt.unavailable) ?? targetOptions[0]).key);
    }
  }, [targetOptions, selectedTargetKey]);

  const activeTarget = targetOptions.find((opt) => opt.key === selectedTargetKey) ?? targetOptions[0];
  const items = useMemo(() => extractLibraryItems(listData), [listData]);

  function setItemState(taskId: string, next: SendState) {
    setSendStates((prev) => ({ ...prev, [taskId]: next }));
  }

  async function startLogin() {
    try {
      const started = await loginMutation.mutateAsync(loginRegion);
      setPendingAuthorizeUrl(started.authorize_url);
      window.open(started.authorize_url, '_blank', 'noopener,noreferrer');
    } catch {
      // Displayed via loginMutation.isError
    }
  }

  function pickFormatForItem(item: CloudLibraryItem, target: TargetOption): string {
    const preferred = target.formats.find((fmt) => item.formats.includes(fmt));
    return preferred ?? item.formats[0] ?? 'glb';
  }

  async function sendItemToDcc(
    item: CloudLibraryItem,
    overrides?: { instanceId?: string; autoLaunchConfirmed?: boolean; format?: string },
  ) {
    if (!activeTarget) return;
    const format = overrides?.format ?? pickFormatForItem(item, activeTarget);
    setItemState(item.id, { kind: 'sending', stage: t('product.library.stage.resolving') });

    let resolved;
    try {
      resolved = await resolveCloudDownload({
        task_id: item.id,
        format,
        dcc_type: activeTarget.dccType,
        session: session ?? undefined,
      });
    } catch (err) {
      setItemState(item.id, { kind: 'error', message: t(cloudErrorKey(err)) });
      if (['account_changed', 'not_signed_in'].includes(errorCode(err) ?? '')) void refreshAuth();
      return;
    }

    try {
      setItemState(item.id, { kind: 'sending', stage: t('product.library.stage.sending') });
      const submission = await submitImport({
        dcc_type: activeTarget.dccType,
        instance_id: overrides?.instanceId ?? activeTarget.instanceId,
        url: resolved.url,
        format: resolved.format,
        name: item.name,
        conflict_policy: activeTarget.supportsConflictPolicy ? conflictPolicy : undefined,
        auto_launch_confirmed: overrides?.autoLaunchConfirmed,
      });

      if ('conflict' in submission) {
        const { conflict } = submission;
        if (conflict.code === 'ambiguous_instance' && conflict.candidates && conflict.candidates.length > 0) {
          setItemState(item.id, {
            kind: 'ambiguous',
            message: conflict.message,
            candidates: conflict.candidates,
            format,
          });
          return;
        }
        if (conflict.code === 'host_not_running' && conflict.can_auto_launch) {
          setItemState(item.id, {
            kind: 'confirm_launch',
            message: conflict.message,
            format,
          });
          return;
        }
        setItemState(item.id, { kind: 'error', message: conflict.message });
        return;
      }

      setItemState(item.id, {
        kind: 'sending',
        stage: submission.accepted.stage
          ? importStageLabel(submission.accepted.stage, t)
          : t('product.pendingImport.stage.importing'),
      });
      const finalJob = await pollImportJobUntilSettled(submission.accepted.job_id, (job) => {
        if (job.stage) setItemState(item.id, { kind: 'sending', stage: importStageLabel(job.stage, t) });
      });

      if (finalJob.status === 'needs_action') {
        setItemState(item.id, {
          kind: 'needs_action',
          jobId: finalJob.job_id,
          message: finalJob.message || t('product.pendingImport.painterConflict'),
          policies: allowedResolvePolicies(finalJob),
        });
        return;
      }
      if (finalJob.status === 'ok') {
        setItemState(item.id, {
          kind: 'ok',
          message: t('product.library.sentOk', { app: dccName(activeTarget.dccType) }),
        });
        return;
      }
      setItemState(item.id, {
        kind: 'error',
        message: finalJob.message || t('product.pendingImport.failed'),
      });
    } catch (err) {
      setItemState(item.id, { kind: 'error', message: errorMessage(err) });
    }
  }

  async function resolveItemConflict(taskId: string, jobId: string, policy: ResolvePolicy | 'cancel') {
    if (policy === 'cancel') {
      try {
        await resolveImportJob(jobId, 'cancel');
        setItemState(taskId, { kind: 'idle' });
      } catch (err) {
        setItemState(taskId, { kind: 'error', message: errorMessage(err) });
      }
      return;
    }
    setItemState(taskId, { kind: 'sending', stage: t('product.pendingImport.stage.importing') });
    try {
      await resolveImportJob(jobId, policy);
      const finalJob = await pollImportJobUntilSettled(jobId, (job) => {
        if (job.stage) setItemState(taskId, { kind: 'sending', stage: importStageLabel(job.stage, t) });
      });
      if (finalJob.status === 'ok') {
        setItemState(taskId, {
          kind: 'ok',
          message: t('product.library.sentOk', { app: activeTarget ? dccName(activeTarget.dccType) : 'DCC' }),
        });
        return;
      }
      setItemState(taskId, { kind: 'error', message: finalJob.message || t('product.pendingImport.failed') });
    } catch (err) {
      setItemState(taskId, { kind: 'error', message: errorMessage(err) });
    }
  }

  return (
    <div className="pd-page pd-library">
      <div className="pd-library-head">
        <h1 className="pd-h1">{t('product.library.title')}</h1>
        {local && signedIn ? (
          <div className="pd-library-account">
            <span className="pd-note">{t('product.cloud.signedIn')}</span>
            {region ? <span className="pd-note">{regionName(region, t)}</span> : null}
            <button
              type="button"
              className="pd-btn secondary"
              aria-busy={logoutMutation.isPending} disabled={logoutMutation.isPending}
              onClick={() => logoutMutation.mutate()}
            >
              {t('product.cloud.signOut')}
            </button>
          </div>
        ) : null}
      </div>

      {!cloudEnabled ? (
        <div className="pd-card round pd-section" style={{ padding: 16 }}>
          <div className="pd-library-auth-title">
            <span>{t('product.cloud.account')}</span>
            <Tag tone="muted">{t('product.cloud.unavailable')}</Tag>
          </div>
          <p className="pd-note">{t('product.cloud.unavailableHint')}</p>
        </div>
      ) : !local ? (
        <div className="pd-card round pd-section" style={{ padding: 16 }}>
          <p className="pd-note">{t('product.library.localOnly')}</p>
          <Command text="meshy-dcc auth login" t={t} />
        </div>
      ) : (
        <>
          {signedIn ? null : authQuery.isPending ? (
            <p className="pd-note" role="status">{t('product.library.loading')}</p>
          ) : (
            <section className="pd-library-signin" aria-label={t('product.cloud.account')}>
              <p className="pd-note"><strong>{t('product.cloud.signedOut')}</strong> {t('product.cloud.signedOutHint')}</p>
              <select
                className="pd-select"
                aria-label={t('product.cloud.region')}
                value={loginRegion}
                onChange={(e) => setLoginRegion(e.target.value as CloudRegion)}
              >
                <option value="global">{regionName('global', t)} (meshy.ai)</option>
                <option value="cn">{regionName('cn', t)} (meshy.cn)</option>
              </select>
              <button
                type="button"
                className="pd-btn primary"
                aria-busy={loginMutation.isPending} disabled={loginMutation.isPending}
                onClick={() => void startLogin()}
              >
                {loginMutation.isPending ? t('product.cloud.signingIn') : t('product.cloud.signIn')}
              </button>
            </section>
          )}

          {pendingAuthorizeUrl ? (
            <div className="pd-banner info" role="status">
              <span>{t('product.cloud.awaitingBrowser')}</span>
              <ExternalLink href={pendingAuthorizeUrl} className="pd-btn sm secondary">
                {t('product.cloud.openLoginPage')}
                <Icon name="external" size={12} stroke={2} />
              </ExternalLink>
            </div>
          ) : null}

          {loginMutation.isError ? <p role="alert" className="pd-error">{errorMessage(loginMutation.error)}</p> : null}

          {signedIn ? (
            <>
              <section className="pd-library-toolbar">
                <div className="pd-seg pd-segmented" role="group" aria-label={t('product.library.kind')}>
                  <button
                    type="button"
                    aria-pressed={kind === 'models'}
                    onClick={() => {
                      setKind('models');
                      setPage(1);
                    }}
                  >
                    {t('product.library.kind.models')}
                  </button>
                  <button
                    type="button"
                    aria-pressed={kind === 'images'}
                    onClick={() => {
                      setKind('images');
                      setPage(1);
                    }}
                  >
                    {t('product.library.kind.images')}
                  </button>
                </div>

                {kind === 'models' ? (
                  <select
                    className="pd-select pd-library-filter"
                    aria-label={t('product.library.filter')}
                    value={filter}
                    onChange={(e) => {
                      setFilter(e.target.value as LibraryFilter);
                      setPage(1);
                    }}
                  >
                    {LIBRARY_FILTERS.map((value) => (
                      <option key={value} value={value}>{t(`product.library.filter.${value}`)}</option>
                    ))}
                  </select>
                ) : null}

                {targetOptions.length > 0 ? (
                  <div className="pd-library-target">
                    <label className="pd-note" htmlFor="pd-library-target">{t('product.library.targetDcc')}</label>
                    <select
                      id="pd-library-target"
                      className="pd-select"
                      title={activeTarget?.label}
                      value={selectedTargetKey}
                      onChange={(e) => setSelectedTargetKey(e.target.value)}
                    >
                      {targetOptions.map((opt) => (
                        <option key={opt.key} value={opt.key} disabled={Boolean(opt.unavailable)}>
                          {opt.label}
                          {!opt.online && ` (${t(opt.canAutoLaunch ? 'product.library.autoLaunch' : 'product.library.notOpen')})`}
                          {opt.unavailable === 'update'
                            ? ` (${t('product.library.targetNeedsUpdate')})`
                            : opt.unavailable === 'starting'
                              ? ` (${t('product.library.targetStarting')})`
                              : opt.unavailable
                                ? ` (${t('product.library.targetCannotImport')})`
                                : ''}
                        </option>
                      ))}
                    </select>
                    {activeTarget?.supportsConflictPolicy ? (
                      <select
                        className="pd-select"
                        aria-label={t('product.pendingImport.conflictPolicyLabel')}
                        title={t('product.pendingImport.conflictPolicyLabel')}
                        value={conflictPolicy}
                        onChange={(e) =>
                          setConflictPolicy(e.target.value as 'ask' | 'close_and_new' | 'import_resource')
                        }
                      >
                        <option value="ask">{t('product.pendingImport.policy.ask')}</option>
                        <option value="close_and_new">{t('product.pendingImport.policy.closeAndNew')}</option>
                        <option value="import_resource">{t('product.pendingImport.policy.importResource')}</option>
                      </select>
                    ) : null}
                  </div>
                ) : (
                  <button
                    type="button"
                    className="pd-btn secondary pd-library-target"
                    onClick={() => props.onNavigate('connectors')}
                  >
                    {t('product.library.noConnectedDcc')}
                  </button>
                )}

                <button
                  type="button"
                  className="pd-btn secondary"
                  aria-busy={libraryQuery.isFetching} disabled={libraryQuery.isFetching}
                  onClick={() => void libraryQuery.refetch()}
                >
                  {libraryQuery.isFetching ? t('product.library.loading') : t('product.library.refresh')}
                </button>
              </section>

              {libraryQuery.isError ? (
                <div className="pd-card round" style={{ padding: 16 }}>
                  <p className="pd-error">
                    {t('product.library.loadFailed', { reason: t(cloudErrorKey(libraryQuery.error)) })}
                    {items.length > 0 ? ` ${t('product.library.keptList')}` : null}
                  </p>
                </div>
              ) : null}
              {listData === undefined ? (
                libraryQuery.isError ? null : <p className="pd-note">{t('product.library.loading')}</p>
              ) : items.length === 0 ? (
                libraryQuery.isError ? null : (
                  <div className="pd-card round" style={{ padding: 24, textAlign: 'center' }}>
                    <p className="pd-note">
                      {t(kind === 'models' && filter !== 'all' ? 'product.library.empty' : 'product.library.emptyAll')}
                    </p>
                  </div>
                )
              ) : (
                <>
                  <div className="pd-library-grid">
                    {items.map((item) => {
                      const state = sendStates[item.id] ?? { kind: 'idle' };
                      const busy = state.kind === 'sending';
                      return (
                        <article key={item.id} className="pd-card round pd-library-card">
                          <div className="pd-library-thumb">
                            {item.thumbnailUrl ? (
                              <img src={item.thumbnailUrl} alt={item.name} loading="lazy" />
                            ) : (
                              <div className="pd-library-thumb-empty">
                                <Icon name="library" size={28} />
                              </div>
                            )}
                          </div>
                          <div className="pd-library-body">
                            <div className="pd-library-card-title">
                              {item.name}
                            </div>
                            <div className="pd-library-tags">
                              {item.status.toUpperCase() !== 'SUCCEEDED' && <Tag tone="muted">{item.status}</Tag>}
                              {item.formats.slice(0, 3).map((fmt) => (
                                <Tag key={fmt} tone="muted">
                                  {fmt.toUpperCase()}
                                </Tag>
                              ))}
                            </div>

                            {state.kind === 'ambiguous' ? (
                              <div className="pd-pending-alert">
                                <p className="pd-note">{state.message}</p>
                                <div className="pd-pending-actions">
                                  {state.candidates.map((cand) => (
                                    <button
                                      key={cand.instance_id}
                                      type="button"
                                      className="pd-btn sm secondary"
                                      onClick={() =>
                                        void sendItemToDcc(item, {
                                          instanceId: cand.instance_id,
                                          format: state.format,
                                        })
                                      }
                                    >
                                      {cand.display_name} ({cand.instance_short})
                                    </button>
                                  ))}
                                </div>
                              </div>
                            ) : null}

                            {state.kind === 'confirm_launch' ? (
                              <div className="pd-pending-alert">
                                <p className="pd-note">{state.message}</p>
                                <button
                                  type="button"
                                  className="pd-btn sm secondary"
                                  onClick={() =>
                                    void sendItemToDcc(item, {
                                      autoLaunchConfirmed: true,
                                      format: state.format,
                                    })
                                  }
                                >
                                  {t('product.pendingImport.launchAndImport', {
                                    app: activeTarget ? dccName(activeTarget.dccType) : 'DCC',
                                  })}
                                </button>
                              </div>
                            ) : null}

                            {state.kind === 'needs_action' ? (
                              <div className="pd-pending-alert">
                                <p className="pd-note">{state.message}</p>
                                <div className="pd-pending-actions">
                                  {state.policies.includes('close_and_new') ? (
                                    <button
                                      type="button"
                                      className="pd-btn sm secondary"
                                      onClick={() => void resolveItemConflict(item.id, state.jobId, 'close_and_new')}
                                    >
                                      {t('product.pendingImport.policy.closeAndNew')}
                                    </button>
                                  ) : null}
                                  {state.policies.includes('import_resource') ? (
                                    <button
                                      type="button"
                                      className="pd-btn sm secondary"
                                      onClick={() => void resolveItemConflict(item.id, state.jobId, 'import_resource')}
                                    >
                                      {t('product.pendingImport.policy.importResource')}
                                    </button>
                                  ) : null}
                                  <button
                                    type="button"
                                    className="pd-btn sm secondary"
                                    onClick={() => void resolveItemConflict(item.id, state.jobId, 'cancel')}
                                  >
                                    {t('product.pendingImport.policy.cancel')}
                                  </button>
                                </div>
                              </div>
                            ) : null}

                            {state.kind === 'ok' ? <Tag tone="ok">{state.message}</Tag> : null}
                            {state.kind === 'error' ? <p className="pd-error">{state.message}</p> : null}

                            <div className="pd-library-card-foot">
                              <button
                                type="button"
                                className="pd-btn sm secondary"
                                disabled={!activeTarget || Boolean(activeTarget.unavailable) || busy}
                                onClick={() => void sendItemToDcc(item)}
                              >
                                {activeTarget ? (
                                  <DccLogo
                                    dccType={activeTarget.dccType}
                                    name={dccName(activeTarget.dccType)}
                                    size={14}
                                  />
                                ) : null}
                                {busy
                                  ? state.stage
                                  : activeTarget
                                    ? t('product.library.sendTo', { app: dccName(activeTarget.dccType) })
                                    : t('product.library.sendDisabled')}
                              </button>
                            </div>
                          </div>
                        </article>
                      );
                    })}
                  </div>

                  <div className="pd-library-pager">
                    <button
                      type="button"
                      className="pd-btn sm secondary"
                      disabled={page <= 1 || libraryQuery.isFetching}
                      onClick={() => setPage((p) => Math.max(1, p - 1))}
                    >
                      {t('product.library.prevPage')}
                    </button>
                    <span className="pd-note">{t('product.library.page', { page })}</span>
                    <button
                      type="button"
                      className="pd-btn sm secondary"
                      disabled={items.length < 20 || libraryQuery.isFetching}
                      onClick={() => setPage((p) => p + 1)}
                    >
                      {t('product.library.nextPage')}
                    </button>
                  </div>
                </>
              )}
            </>
          ) : null}
        </>
      )}
    </div>
  );
}
