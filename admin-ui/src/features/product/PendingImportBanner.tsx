import { useEffect, useMemo, useRef, useState } from 'react';

import type { Panel } from '../../admin-types';
import { readPendingImportIdFromUrl } from '../../navigation';
import {
  cancelImportJob,
  cloudSessionUsable,
  errorCode,
  errorMessage,
  pollImportJobUntilSettled,
  resolveImportJob,
  submitImport,
  useCloudAuthStatus,
  useCloudLogin,
  useConfirmPendingImport,
  useDismissPendingImport,
  usePendingImportsQuery,
  useImportTargets,
  type CloudAuthStatus,
  type CloudRegion,
  type PendingImportItem,
  type ImportCandidateInstance,
  type ImportJobStatus,
  type ResolvePolicy,
  allowedResolvePolicies,
} from './api';
import { dccName } from './catalog';
import { importedNotice, importFailureMessage, importStageLabel } from './model';
import { ConflictPolicySelect, Select, type ConflictPolicy } from './Select';
import { DccLogo, Tag, type T } from './ui';

type ImportPhase =
  | { kind: 'idle' }
  | { kind: 'running'; stage: string }
  | { kind: 'ambiguous'; message: string; candidates: ImportCandidateInstance[] }
  | { kind: 'confirm_launch'; message: string }
  | { kind: 'needs_action'; jobId: string; message: string; policies: ResolvePolicy[] }
  /** The job waits for a Meshy account; it continues on its own once one is connected. */
  | { kind: 'awaiting_account'; jobId: string; issue: string }
  | { kind: 'ok'; tone: 'ok' | 'warn'; message: string }
  /** Connect (again) or connect another account, then confirm again. */
  | { kind: 'relink'; message: string; reconnect: boolean }
  /** The ticket is gone: only the website can send the model again. */
  | { kind: 'expired' }
  | { kind: 'error'; message: string; checkScene?: boolean };

/** Job codes after which the scene may already hold the asset. */
const SCENE_MAY_HAVE_CHANGED = new Set(['outcome_unknown', 'readback_empty']);

/**
 * Where the local Meshy sign-in stands for a link from `region`. Only an
 * OAuth sign-in redeems tickets; `MESHY_API_KEY` does not count.
 */
type AccountState =
  | { kind: 'unknown' }
  | { kind: 'ready' }
  | { kind: 'signed_out' }
  | { kind: 'api_key_only' }
  | { kind: 'reauth' }
  | { kind: 'other_region'; local: CloudRegion };

function accountState(status: CloudAuthStatus | undefined, region: CloudRegion): AccountState {
  if (!status) return { kind: 'unknown' };
  if (status.reauth_required) return { kind: 'reauth' };
  if (status.signed_in && status.source === 'env_api_key') return { kind: 'api_key_only' };
  if (status.signed_in && status.source === 'o_auth_store') {
    if (!cloudSessionUsable(status)) return { kind: 'reauth' };
    const local = status.region === 'cn' ? 'cn' : 'global';
    return local === region ? { kind: 'ready' } : { kind: 'other_region', local };
  }
  return { kind: 'signed_out' };
}

function siteOf(region: CloudRegion): string {
  return region === 'cn' ? 'meshy.cn' : 'meshy.ai';
}

function PendingImportCard(props: {
  t: T;
  item: PendingImportItem;
  highlighted: boolean;
  onNavigate: (panel: Panel) => void;
  /** Keep the card when its link leaves the list, until `onClose`. */
  onKeep: () => void;
  onClose: () => void;
}) {
  const { t, item } = props;
  const targetsQuery = useImportTargets(true);
  const confirmMutation = useConfirmPendingImport();
  const dismissMutation = useDismissPendingImport();
  const loginMutation = useCloudLogin();
  const [authorizeUrl, setAuthorizeUrl] = useState<string | null>(null);
  const authQuery = useCloudAuthStatus(true, authorizeUrl !== null);
  const account = accountState(authQuery.data, item.region);
  const site = siteOf(item.region);

  const matchingInstances = useMemo(
    () => (targetsQuery.data?.instances ?? []).filter((inst) => inst.dcc_type === item.dcc_type),
    [targetsQuery.data?.instances, item.dcc_type],
  );
  const installedInfo = useMemo(
    () => (targetsQuery.data?.installed_dccs ?? []).find((d) => d.dcc_type === item.dcc_type),
    [targetsQuery.data?.installed_dccs, item.dcc_type],
  );

  const [selectedInstance, setSelectedInstance] = useState('');
  const [conflictPolicy, setConflictPolicy] = useState<ConflictPolicy>('ask');
  const [autoLaunch, setAutoLaunch] = useState(false);
  // A job the link's current attempt started before the page loaded keeps
  // the card busy until the card follows it (below).
  const [phase, setPhase] = useState<ImportPhase>(() =>
    item.job_id ? { kind: 'running', stage: t('product.pendingImport.stage.preparing') } : { kind: 'idle' },
  );
  const [cancelling, setCancelling] = useState(false);
  // A cancel that failed. The job goes on and the card keeps following it.
  const [cancelFailed, setCancelFailed] = useState(false);
  useEffect(() => {
    setCancelFailed(false);
  }, [phase.kind]);
  // The gateway keeps the request ID of the link's current attempt, also
  // across a reload, and names the job that attempt started. Once a job ends
  // without changing the scene, sending again starts a new attempt. After a
  // job that may have imported, the user checks the scene before a new one.
  const [newAttemptNext, setNewAttemptNext] = useState(false);
  const startNewAttempt = () => setNewAttemptNext(true);

  useEffect(() => {
    if (!selectedInstance && matchingInstances.length === 1) {
      setSelectedInstance(matchingInstances[0].instance_id);
    }
  }, [matchingInstances, selectedInstance]);

  // A new sign-in (its generation changes) ends the wait for the browser and
  // lets a refused confirmation be tried again.
  const generation = authQuery.data?.generation ?? null;
  const [linkGeneration, setLinkGeneration] = useState<number | null>(null);
  const linkSucceeded = generation !== linkGeneration && account.kind === 'ready';
  useEffect(() => {
    if (authorizeUrl === null || !linkSucceeded) return;
    setAuthorizeUrl(null);
    setPhase((current) => (current.kind === 'relink' ? { kind: 'idle' } : current));
  }, [authorizeUrl, linkSucceeded]);
  // A sign-in that ended without signing in (declined, failed or timed out)
  // ends the wait too, also while another account stays signed in. Only a
  // status read after it started counts (useCloudLogin drops older reads).
  const [linkStartedAt, setLinkStartedAt] = useState(0);
  const [linkFailed, setLinkFailed] = useState(false);
  const linkEnded =
    authorizeUrl !== null &&
    authQuery.dataUpdatedAt > linkStartedAt &&
    authQuery.data?.link_pending === false &&
    !linkSucceeded;
  useEffect(() => {
    if (!linkEnded) return;
    setAuthorizeUrl(null);
    setLinkFailed(true);
  }, [linkEnded]);

  async function connectAccount() {
    try {
      setLinkFailed(false);
      setLinkGeneration(generation);
      const started = await loginMutation.mutateAsync(item.region);
      setLinkStartedAt(Date.now());
      setAuthorizeUrl(started.authorize_url);
      window.open(started.authorize_url, '_blank', 'noopener,noreferrer');
    } catch {
      // Shown through loginMutation.isError.
    }
  }

  /** The prompt for an account that cannot redeem this link yet. */
  function accountPrompt(): { message: string; reconnect: boolean } | null {
    switch (account.kind) {
      case 'signed_out':
        return { message: t('product.pendingImport.account.signedOut', { site }), reconnect: false };
      case 'api_key_only':
        return { message: t('product.pendingImport.account.apiKeyOnly', { site }), reconnect: false };
      case 'reauth':
        return { message: t('product.pendingImport.account.reauth', { site }), reconnect: true };
      case 'other_region':
        return {
          message: t('product.pendingImport.account.otherRegion', { local: siteOf(account.local), site }),
          reconnect: false,
        };
      default:
        return null;
    }
  }

  const showConflictPolicy =
    item.dcc_type === 'substance3d_painter' ||
    matchingInstances.some((inst) => inst.import_contract?.supports_project_open_options);

  const dccLabel = dccName(item.dcc_type);
  const assetLabel = item.name || t('product.pendingImport.unnamedAsset');

  /** What the card says while the job waits for an account with `issue`. */
  function awaitingPrompt(issue: string): { message: string; reconnect: boolean } {
    switch (issue) {
      case 'account_reauth_required':
        return { message: t('product.pendingImport.awaiting.reauth', { site }), reconnect: true };
      case 'account_mismatch':
        return { message: t('product.pendingImport.awaiting.mismatch', { site }), reconnect: false };
      default:
        return { message: t('product.pendingImport.awaiting.notLinked', { site }), reconnect: false };
    }
  }

  /** Show `job` while it runs: its stage, or the wait for an account. */
  function showRunning(job: ImportJobStatus) {
    if (job.stage === 'awaiting_account') {
      setPhase({ kind: 'awaiting_account', jobId: job.job_id, issue: job.account_issue ?? 'account_not_linked' });
    } else if (job.stage) {
      setPhase({ kind: 'running', stage: importStageLabel(job.stage, t) });
    }
  }

  async function cancelWaitingImport() {
    if (phase.kind !== 'awaiting_account') return;
    const { jobId } = phase;
    setCancelling(true);
    setCancelFailed(false);
    try {
      // The poll that follows the job sees it end. An import that has
      // started meanwhile (null) cannot be cancelled: the card shows it
      // importing until it ends, unless the poll has seen it end already.
      const cancelled = await cancelImportJob(jobId);
      if (cancelled === null) {
        setPhase((current) =>
          current.kind === 'awaiting_account' && current.jobId === jobId
            ? { kind: 'running', stage: importStageLabel('importing', t) }
            : current,
        );
      }
    } catch {
      // The poll goes on and shows how the job really ends; the card stays
      // busy meanwhile, so the import cannot be confirmed a second time.
      setCancelFailed(true);
    } finally {
      setCancelling(false);
    }
  }

  /** The phase for a refusal that concerns the account or the ticket. */
  function ticketPhase(code: string | undefined): ImportPhase | null {
    switch (code) {
      case 'account_not_linked':
        return { kind: 'relink', message: t('product.pendingImport.account.signedOut', { site }), reconnect: false };
      case 'account_reauth_required':
        return { kind: 'relink', message: t('product.pendingImport.account.reauth', { site }), reconnect: true };
      case 'account_mismatch':
        return { kind: 'relink', message: t('product.pendingImport.account.mismatch', { site }), reconnect: false };
      case 'ticket_expired':
        return { kind: 'expired' };
      default:
        return null;
    }
  }

  function endAttempt(job: ImportJobStatus) {
    // Cancelled by the user: nothing to report, and the next confirm is a new attempt.
    if (job.code === 'cancelled') {
      startNewAttempt();
      setPhase({ kind: 'idle' });
      return;
    }
    const checkScene = SCENE_MAY_HAVE_CHANGED.has(job.code ?? '');
    if (!checkScene) startNewAttempt();
    const refused = ticketPhase(job.code);
    if (refused) void authQuery.refetch();
    setPhase(refused ?? { kind: 'error', message: importFailureMessage(job, dccLabel, t), checkScene });
  }

  // The list can still name a failed job after a retry has finished.
  // Don't let an earlier attempt replace the new result.
  const followed = useRef(new Set<string>());
  const confirming = useRef(false);
  // Stops the polls of the job the card follows: following another job, or
  // the card leaving the page (another panel), ends them.
  const following = useRef<AbortController | null>(null);
  useEffect(
    () => () => {
      following.current?.abort();
      // Shown again, the card follows the list's job anew.
      followed.current.clear();
    },
    [],
  );

  /** Poll job `jobId` until it settles, showing its progress. Null when
   * the card followed another job meanwhile, or left the page. */
  async function pollFollowed(jobId: string): Promise<ImportJobStatus | null> {
    following.current?.abort();
    const controller = new AbortController();
    following.current = controller;
    followed.current.add(jobId);
    try {
      return await pollImportJobUntilSettled(jobId, showRunning, undefined, controller.signal);
    } catch (err) {
      if (controller.signal.aborted) return null;
      throw err;
    }
  }

  /** Show that the import is in the scene and clear its link. A newer attempt
   * from another window keeps the link (the gateway refuses): the card then
   * follows that attempt. The card goes with its link, so one that says what
   * is missing stays until the user closes it. */
  async function showImported(job: ImportJobStatus) {
    const success = t('product.pendingImport.imported', { asset: assetLabel, app: dccLabel });
    const notice = importedNotice(job, dccLabel, success, t);
    if (notice.tone === 'ok') await dismissMutation.mutateAsync(item.id).catch(() => undefined);
    else props.onKeep();
    setPhase({ kind: 'ok', ...notice });
  }

  /** Show job `jobId` until it ends or waits for a decision. */
  async function followJob(jobId: string) {
    const finalJob = await pollFollowed(jobId);
    if (!finalJob) return;

    if (finalJob.status === 'needs_action') {
      // The decision applies to the job's own instance: show that one.
      if (matchingInstances.some((inst) => inst.instance_id === finalJob.instance_id)) {
        setSelectedInstance(finalJob.instance_id ?? '');
      }
      setPhase({
        kind: 'needs_action',
        jobId: finalJob.job_id,
        message: finalJob.message || t('product.pendingImport.painterConflict'),
        policies: allowedResolvePolicies(finalJob),
      });
      return;
    }
    if (finalJob.status === 'ok') {
      await showImported(finalJob);
      return;
    }
    endAttempt(finalJob);
  }

  // A job the link's current attempt started that this card did not start:
  // before the page loaded, or in another window. Follow it, so the card
  // shows its wait for an account and its cancel stops the job, not only the
  // card.
  useEffect(() => {
    if (!item.job_id || followed.current.has(item.job_id) || confirming.current) return;
    followJob(item.job_id).catch((err) => setPhase({ kind: 'error', message: errorMessage(err) }));
  }, [item.job_id, phase.kind]);

  async function runImport(overrides?: { instanceId?: string; autoLaunchConfirmed?: boolean; newAttempt?: boolean }) {
    setPhase({ kind: 'running', stage: t('product.pendingImport.stage.preparing') });
    confirming.current = true;
    try {
      const effectiveInstanceId = overrides?.instanceId ?? (selectedInstance || undefined);
      const effectiveAutoLaunch = overrides?.autoLaunchConfirmed ?? autoLaunch;

      const confirmed = await confirmMutation.mutateAsync({
        id: item.id,
        instance_id: effectiveInstanceId,
        conflict_policy: showConflictPolicy ? conflictPolicy : undefined,
        auto_launch_confirmed: effectiveAutoLaunch,
        new_attempt: overrides?.newAttempt ?? newAttemptNext,
      });
      setNewAttemptNext(false);

      // This attempt already started a job (the page was reloaded): follow it.
      // Its request may differ from what the controls show now.
      let jobId = confirmed.job_id;
      if (!jobId) {
        const submission = await submitImport(confirmed.import_request);
        if ('conflict' in submission) {
          const { conflict } = submission;
          if (conflict.code === 'ambiguous_instance' && conflict.candidates && conflict.candidates.length > 0) {
            setPhase({
              kind: 'ambiguous',
              message: conflict.message,
              candidates: conflict.candidates,
            });
            return;
          }
          if (conflict.code === 'host_not_running' && conflict.can_auto_launch) {
            setPhase({ kind: 'confirm_launch', message: conflict.message });
            return;
          }
          const refused = ticketPhase(conflict.code);
          if (refused) void authQuery.refetch();
          // An earlier import used this request ID and may have reached the
          // scene: a new attempt only on request, after the user checked.
          const checkScene = conflict.code === 'request_id_conflict';
          setPhase(refused ?? { kind: 'error', message: conflict.message, checkScene });
          return;
        }
        setPhase({
          kind: 'running',
          stage: submission.accepted.stage
            ? importStageLabel(submission.accepted.stage, t)
            : t('product.pendingImport.stage.importing'),
        });
        jobId = submission.accepted.job_id;
      }
      await followJob(jobId);
    } catch (err) {
      // A link past its fifteen minutes is kept only to follow the import it
      // started: the gateway refuses a new one (`ticket_expired`).
      const refused = ticketPhase(errorCode(err) ?? undefined);
      if (refused) void authQuery.refetch();
      setPhase(refused ?? { kind: 'error', message: errorMessage(err) });
    } finally {
      confirming.current = false;
    }
  }

  async function resolvePainterConflict(policy: ResolvePolicy | 'cancel') {
    if (phase.kind !== 'needs_action') return;
    const { jobId } = phase;
    if (policy === 'cancel') {
      try {
        await resolveImportJob(jobId, 'cancel');
        startNewAttempt();
        setPhase({ kind: 'idle' });
      } catch (err) {
        setPhase({ kind: 'error', message: errorMessage(err) });
      }
      return;
    }
    setPhase({ kind: 'running', stage: t('product.pendingImport.stage.importing') });
    try {
      await resolveImportJob(jobId, policy);
      const finalJob = await pollFollowed(jobId);
      if (!finalJob) return;
      if (finalJob.status === 'ok') {
        await showImported(finalJob);
        return;
      }
      endAttempt(finalJob);
    } catch (err) {
      setPhase({ kind: 'error', message: errorMessage(err) });
    }
  }

  const waiting = phase.kind === 'awaiting_account';
  const busy = phase.kind === 'running' || waiting || confirmMutation.isPending || dismissMutation.isPending;
  // While a job waits for a decision, its target and choices are fixed.
  const locked = busy || phase.kind === 'needs_action';
  // The last job may have imported: confirming again would only find it.
  const uncertain = phase.kind === 'error' && Boolean(phase.checkScene);
  // Such a card stays to say what is missing: its import is over, and there
  // is nothing left to connect, choose or confirm.
  const done = phase.kind === 'ok' && phase.tone === 'warn';
  // While the job waits for an account, its own prompt asks for one.
  const prompt = done ? null : waiting ? awaitingPrompt(phase.issue) : phase.kind === 'relink' ? phase : accountPrompt();
  // A ticket that is gone makes confirming pointless. Without an account
  // that can redeem it the job waits for one: the user can connect before
  // or after confirming.
  const blocked = phase.kind === 'expired';
  const title = t(done ? 'product.pendingImport.done' : 'product.pendingImport.title');

  return (
    <div
      className={props.highlighted ? 'pd-card round pd-pending-card highlight' : 'pd-card round pd-pending-card'}
      role="region"
      aria-label={title}
    >
      <div className="pd-pending-head">
        <div className="pd-pending-title-wrap">
          <DccLogo dccType={item.dcc_type} name={dccLabel} size={24} />
          <div>
            {/* No format: Meshy picks one when the import redeems the ticket. */}
            <div className="pd-pending-title">{title}</div>
            <p className="pd-note">
              {done
                ? t('product.pendingImport.imported', { asset: assetLabel, app: dccLabel })
                : t('product.pendingImport.summary', { asset: assetLabel, app: dccLabel, site })}
            </p>
          </div>
        </div>
        {/* While a job runs or waits for a decision, the card's own Cancel
            ends it; closing the card would leave it to go on. */}
        <button
          type="button"
          className="pd-btn sm secondary"
          disabled={locked}
          onClick={() => {
            props.onClose();
            dismissMutation.mutate(item.id);
          }}
        >
          {t(done ? 'action.close' : 'product.action.cancel')}
        </button>
      </div>

      {prompt ? (
        <div className="pd-pending-alert" role="status">
          <p className="pd-note">{prompt.message}</p>
          <div className="pd-pending-actions">
            <button
              type="button"
              className="pd-btn sm secondary"
              disabled={(busy && !waiting) || loginMutation.isPending}
              onClick={() => void connectAccount()}
            >
              {loginMutation.isPending
                ? t('product.cloud.signingIn')
                : prompt.reconnect
                  ? t('product.pendingImport.account.reconnect')
                  : t('product.pendingImport.account.connect')}
            </button>
            {waiting ? (
              <button
                type="button"
                className="pd-btn sm secondary"
                disabled={cancelling}
                onClick={() => void cancelWaitingImport()}
              >
                {t('product.pendingImport.awaiting.cancel')}
              </button>
            ) : null}
          </div>
          {authorizeUrl ? (
            <p className="pd-note">
              {t('product.cloud.awaitingBrowser')}{' '}
              <a href={authorizeUrl} target="_blank" rel="noopener noreferrer">
                {t('product.cloud.openLoginPage')}
              </a>
            </p>
          ) : null}
          {waiting && cancelFailed ? (
            <p className="pd-error">{t('product.pendingImport.awaiting.cancelFailed')}</p>
          ) : null}
          {linkFailed ? <p className="pd-error">{t('product.pendingImport.account.linkFailed')}</p> : null}
          {loginMutation.isError ? <p className="pd-error">{errorMessage(loginMutation.error)}</p> : null}
        </div>
      ) : null}

      {phase.kind === 'expired' ? (
        <p className="pd-error" role="status">
          {t('product.pendingImport.ticketExpired', { site })}
        </p>
      ) : null}

      {done ? null : (
        <div className="pd-pending-controls">
          {matchingInstances.length > 1 ? (
            <label className="pd-pending-field">
              <span className="pd-note">{t('product.pendingImport.instanceLabel')}</span>
              <Select
                label={t('product.pendingImport.instanceLabel')}
                value={selectedInstance}
                disabled={locked}
                onChange={setSelectedInstance}
                options={[
                  { value: '', label: t('product.pendingImport.selectInstance') },
                  ...matchingInstances.map((inst) => ({
                    value: inst.instance_id,
                    label: `${inst.display_name} (${inst.instance_short})${
                      inst.import_supported ? '' : ` (${t('product.library.targetCannotImport')})`}`,
                    disabled: !inst.import_supported,
                  })),
                ]}
              />
            </label>
          ) : matchingInstances.length === 1 ? (
            <div className="pd-pending-meta">
              <Tag tone={matchingInstances[0].import_supported ? 'ok' : 'warn'}>
                {matchingInstances[0].display_name} ({matchingInstances[0].instance_short})
                {matchingInstances[0].import_supported ? '' : ` (${t('product.library.targetCannotImport')})`}
              </Tag>
            </div>
          ) : installedInfo?.installed ? (
            installedInfo.per_project ? (
              <p className="pd-note">{t('product.pendingImport.perProjectHint', { app: dccLabel })}</p>
            ) : installedInfo.can_auto_launch ? (
              <label className="pd-pending-check">
                <input
                  type="checkbox"
                  checked={autoLaunch}
                  disabled={locked}
                  onChange={(e) => setAutoLaunch(e.target.checked)}
                />
                <span>{t('product.pendingImport.autoLaunchCheck', { app: dccLabel })}</span>
              </label>
            ) : (
              <p className="pd-note">{t('product.pendingImport.notRunningHint', { app: dccLabel })}</p>
            )
          ) : (
            <div className="pd-pending-meta">
              <span className="pd-note">{t('product.pendingImport.notInstalledHint', { app: dccLabel })}</span>
              <button type="button" className="pd-btn sm secondary" onClick={() => props.onNavigate('connectors')}>
                {t('product.nav.connectors')}
              </button>
            </div>
          )}

          {showConflictPolicy ? (
            <label className="pd-pending-field">
              <span className="pd-note">{t('product.pendingImport.conflictPolicyLabel')}</span>
              <ConflictPolicySelect value={conflictPolicy} disabled={locked} onChange={setConflictPolicy} t={t} />
            </label>
          ) : null}
        </div>
      )}

      {phase.kind === 'ambiguous' ? (
        <div className="pd-pending-alert">
          <p className="pd-note">{phase.message}</p>
          <div className="pd-pending-actions">
            {phase.candidates.map((cand) => (
              <button
                key={cand.instance_id}
                type="button"
                className="pd-btn sm secondary"
                disabled={busy}
                onClick={() => {
                  setSelectedInstance(cand.instance_id);
                  void runImport({ instanceId: cand.instance_id });
                }}
              >
                {cand.display_name} ({cand.instance_short})
              </button>
            ))}
          </div>
        </div>
      ) : null}

      {phase.kind === 'confirm_launch' ? (
        <div className="pd-pending-alert">
          <p className="pd-note">{phase.message}</p>
          <div className="pd-pending-actions">
            <button
              type="button"
              className="pd-btn sm secondary"
              disabled={busy}
              onClick={() => {
                setAutoLaunch(true);
                void runImport({ autoLaunchConfirmed: true });
              }}
            >
              {t('product.pendingImport.launchAndImport', { app: dccLabel })}
            </button>
          </div>
        </div>
      ) : null}

      {phase.kind === 'needs_action' ? (
        <div className="pd-pending-alert">
          <p className="pd-note">{phase.message}</p>
          <div className="pd-pending-actions">
            {phase.policies.includes('close_and_new') ? (
              <button
                type="button"
                className="pd-btn sm secondary"
                disabled={busy}
                onClick={() => void resolvePainterConflict('close_and_new')}
              >
                {t('product.pendingImport.policy.closeAndNew')}
              </button>
            ) : null}
            {phase.policies.includes('import_resource') ? (
              <button
                type="button"
                className="pd-btn sm secondary"
                disabled={busy}
                onClick={() => void resolvePainterConflict('import_resource')}
              >
                {t('product.pendingImport.policy.importResource')}
              </button>
            ) : null}
            <button
              type="button"
              className="pd-btn sm secondary"
              disabled={busy}
              onClick={() => void resolvePainterConflict('cancel')}
            >
              {t('product.pendingImport.policy.cancel')}
            </button>
          </div>
        </div>
      ) : null}

      {phase.kind === 'error' ? <p className="pd-error">{phase.message}</p> : null}
      {uncertain ? (
        <div className="pd-pending-alert">
          <p className="pd-note">{t('product.pendingImport.checkScene', { app: dccLabel })}</p>
          <div className="pd-pending-actions">
            <button
              type="button"
              className="pd-btn sm secondary"
              disabled={busy}
              // The user saw the asset is missing: a new attempt.
              onClick={() => void runImport({ newAttempt: true })}
            >
              {t('product.pendingImport.importAgain', { app: dccLabel })}
            </button>
          </div>
        </div>
      ) : null}
      {phase.kind === 'ok' ? <Tag tone={phase.tone}>{phase.message}</Tag> : null}

      {done ? null : (
        <div className="pd-pending-foot">
          {phase.kind === 'running' ? (
            <Tag tone="info">{phase.stage}</Tag>
          ) : waiting ? (
            <Tag tone="info">{t('product.pendingImport.stage.awaitingAccount')}</Tag>
          ) : (
            <span className="pd-note">
              {t('product.pendingImport.localConfirmHint')}
              <br />
              {t('product.pendingImport.timeLimit')}
            </span>
          )}
          <button
            type="button"
            className="pd-btn secondary"
            disabled={locked || uncertain || blocked || (matchingInstances.length > 1 && !selectedInstance)}
            onClick={() => void runImport()}
          >
            {busy ? t('product.pendingImport.importing') : t('product.pendingImport.confirm')}
          </button>
        </div>
      )}
    </div>
  );
}

/// Renders local confirmation cards whenever `meshy-dcc handle-url "meshy-dcc://import?..."`
/// queues an incoming asset import request.
export function PendingImportBanner({
  t,
  local,
  cloudEnabled = true,
  cloudQueriesEnabled,
  onNavigate,
}: {
  t: T;
  local: boolean;
  cloudEnabled?: boolean;
  cloudQueriesEnabled?: boolean;
  onNavigate: (panel: Panel) => void;
}) {
  const queryEnabled = cloudQueriesEnabled ?? cloudEnabled;
  const pendingQuery = usePendingImportsQuery(local && queryEnabled);
  const highlightedId = readPendingImportIdFromUrl();
  // Cards the user has yet to close: the gateway forgets a link whose import
  // has ended when its fifteen minutes are over.
  const [kept, setKept] = useState<PendingImportItem[]>([]);
  const items = useMemo(() => {
    const listed = pendingQuery.data?.items ?? [];
    const raw = [...listed, ...kept.filter((item) => !listed.some(({ id }) => id === item.id))];
    if (!highlightedId) return raw;
    return [...raw].sort((a, b) => (a.id === highlightedId ? -1 : b.id === highlightedId ? 1 : 0));
  }, [pendingQuery.data?.items, kept, highlightedId]);

  if (!local || !cloudEnabled || items.length === 0) return null;

  return (
    <div className="pd-pending-stack">
      {items.map((item) => (
        <PendingImportCard
          key={item.id}
          t={t}
          item={item}
          highlighted={item.id === highlightedId}
          onNavigate={onNavigate}
          onKeep={() => setKept((cards) => [...cards.filter(({ id }) => id !== item.id), item])}
          onClose={() => setKept((cards) => cards.filter(({ id }) => id !== item.id))}
        />
      ))}
    </div>
  );
}
