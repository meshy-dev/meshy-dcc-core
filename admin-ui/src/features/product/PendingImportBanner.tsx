import { useEffect, useMemo, useState } from 'react';

import type { Panel } from '../../admin-types';
import { readPendingImportIdFromUrl } from '../../navigation';
import {
  errorMessage,
  pollImportJobUntilSettled,
  resolveImportJob,
  submitImport,
  useConfirmPendingImport,
  useDismissPendingImport,
  usePendingImportsQuery,
  useImportTargets,
  type PendingImportItem,
  type ImportCandidateInstance,
  type ImportJobStatus,
  type ResolvePolicy,
  allowedResolvePolicies,
  linkNeedsModelFormat,
} from './api';
import { dccName } from './catalog';
import { DccLogo, Tag, type T } from './ui';

type ImportPhase =
  | { kind: 'idle' }
  | { kind: 'running'; stage: string }
  | { kind: 'ambiguous'; message: string; candidates: ImportCandidateInstance[] }
  | { kind: 'confirm_launch'; message: string }
  | { kind: 'needs_action'; jobId: string; message: string; policies: ResolvePolicy[] }
  | { kind: 'ok'; message: string }
  | { kind: 'error'; message: string; checkScene?: boolean };

/** Job codes after which the scene may already hold the asset. */
const SCENE_MAY_HAVE_CHANGED = new Set(['outcome_unknown', 'readback_empty']);

function PendingImportCard(props: {
  t: T;
  item: PendingImportItem;
  highlighted: boolean;
  onNavigate: (panel: Panel) => void;
}) {
  const { t, item } = props;
  const targetsQuery = useImportTargets(true);
  const confirmMutation = useConfirmPendingImport();
  const dismissMutation = useDismissPendingImport();

  const matchingInstances = useMemo(
    () => (targetsQuery.data?.instances ?? []).filter((inst) => inst.dcc_type === item.dcc_type),
    [targetsQuery.data?.instances, item.dcc_type],
  );
  const installedInfo = useMemo(
    () => (targetsQuery.data?.installed_dccs ?? []).find((d) => d.dcc_type === item.dcc_type),
    [targetsQuery.data?.installed_dccs, item.dcc_type],
  );

  const [selectedInstance, setSelectedInstance] = useState(item.instance_id ?? '');
  const [conflictPolicy, setConflictPolicy] = useState(item.conflict_policy ?? 'ask');
  const [autoLaunch, setAutoLaunch] = useState(false);
  const [phase, setPhase] = useState<ImportPhase>({ kind: 'idle' });
  const [modelFormat, setModelFormat] = useState('');
  // The gateway keeps the request ID of the link's current attempt, also
  // across a reload, and names the job that attempt started. Once a job ends
  // without changing the scene, sending again starts a new attempt. After a
  // job that may have imported, the user checks the scene before a new one.
  const [newAttemptNext, setNewAttemptNext] = useState(false);
  const startNewAttempt = () => setNewAttemptNext(true);
  const endAttempt = (job: ImportJobStatus) => {
    const checkScene = SCENE_MAY_HAVE_CHANGED.has(job.code ?? '');
    if (!checkScene) startNewAttempt();
    setPhase({ kind: 'error', message: job.message || t('product.pendingImport.failed'), checkScene });
  };

  useEffect(() => {
    if (!selectedInstance && matchingInstances.length === 1) {
      setSelectedInstance(matchingInstances[0].instance_id);
    }
  }, [matchingInstances, selectedInstance]);

  const showConflictPolicy =
    item.dcc_type === 'substance3d_painter' ||
    matchingInstances.some((inst) => inst.import_contract?.supports_project_open_options) ||
    Boolean(item.conflict_policy);

  const needsFormat = linkNeedsModelFormat(item);
  const formatChoices = useMemo(() => {
    const target = matchingInstances.find((inst) => inst.instance_id === selectedInstance) ?? matchingInstances[0];
    const declared = target?.import_contract?.formats ?? [];
    return declared.length > 0 ? declared : ['glb', 'fbx', 'obj', 'usdz'];
  }, [matchingInstances, selectedInstance]);
  const chosenFormat = formatChoices.includes(modelFormat) ? modelFormat : formatChoices[0];

  const dccLabel = dccName(item.dcc_type);
  const assetLabel = item.name || item.task_id || t('product.pendingImport.unnamedAsset');
  const formatLabel = (needsFormat ? 'zip' : item.format || 'glb').toUpperCase();

  async function runImport(overrides?: { instanceId?: string; autoLaunchConfirmed?: boolean; newAttempt?: boolean }) {
    setPhase({ kind: 'running', stage: t('product.pendingImport.stage.preparing') });
    try {
      const effectiveInstanceId = overrides?.instanceId ?? (selectedInstance || undefined);
      const effectiveAutoLaunch = overrides?.autoLaunchConfirmed ?? autoLaunch;

      const confirmed = await confirmMutation.mutateAsync({
        id: item.id,
        instance_id: effectiveInstanceId,
        conflict_policy: showConflictPolicy ? conflictPolicy : undefined,
        auto_launch_confirmed: effectiveAutoLaunch,
        format: needsFormat ? chosenFormat : undefined,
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
          // An earlier card of this link used its request ID for another
          // import, which may have reached the scene: a new attempt only on
          // request, after the user checked.
          const checkScene = conflict.code === 'request_id_conflict';
          setPhase({ kind: 'error', message: conflict.message, checkScene });
          return;
        }
        setPhase({ kind: 'running', stage: submission.accepted.stage || t('product.pendingImport.stage.importing') });
        jobId = submission.accepted.job_id;
      }

      const finalJob: ImportJobStatus = await pollImportJobUntilSettled(
        jobId,
        (job) => {
          if (job.stage) setPhase({ kind: 'running', stage: job.stage });
        },
      );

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
        await dismissMutation.mutateAsync(item.id);
        setPhase({
          kind: 'ok',
          message: t('product.pendingImport.imported', { asset: assetLabel, app: dccLabel }),
        });
        return;
      }
      endAttempt(finalJob);
    } catch (err) {
      setPhase({ kind: 'error', message: errorMessage(err) });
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
      const finalJob = await pollImportJobUntilSettled(jobId, (job) => {
        if (job.stage) setPhase({ kind: 'running', stage: job.stage });
      });
      if (finalJob.status === 'ok') {
        await dismissMutation.mutateAsync(item.id);
        setPhase({
          kind: 'ok',
          message: t('product.pendingImport.imported', { asset: assetLabel, app: dccLabel }),
        });
        return;
      }
      endAttempt(finalJob);
    } catch (err) {
      setPhase({ kind: 'error', message: errorMessage(err) });
    }
  }

  const busy = phase.kind === 'running' || confirmMutation.isPending || dismissMutation.isPending;
  // While a job waits for a decision, its target and choices are fixed.
  const locked = busy || phase.kind === 'needs_action';
  // The last job may have imported: confirming again would only find it.
  const uncertain = phase.kind === 'error' && Boolean(phase.checkScene);

  return (
    <div
      className={props.highlighted ? 'pd-card round pd-pending-card highlight' : 'pd-card round pd-pending-card'}
      role="region"
      aria-label={t('product.pendingImport.title')}
    >
      <div className="pd-pending-head">
        <div className="pd-pending-title-wrap">
          <DccLogo dccType={item.dcc_type} name={dccLabel} size={24} />
          <div>
            <div className="pd-pending-title">
              {t('product.pendingImport.title')}
              <Tag tone="info">{formatLabel}</Tag>
            </div>
            <p className="pd-note">
              {t('product.pendingImport.summary', {
                asset: assetLabel,
                app: dccLabel,
                source: item.source_host || item.task_id || 'meshy.ai',
              })}
            </p>
          </div>
        </div>
        <button
          type="button"
          className="pd-btn sm secondary"
          disabled={busy}
          onClick={() => dismissMutation.mutate(item.id)}
        >
          {t('product.action.cancel')}
        </button>
      </div>

      <div className="pd-pending-controls">
        {matchingInstances.length > 1 ? (
          <label className="pd-pending-field">
            <span className="pd-note">{t('product.pendingImport.instanceLabel')}</span>
            <select
              className="pd-select"
              value={selectedInstance}
              disabled={locked}
              onChange={(e) => setSelectedInstance(e.target.value)}
            >
              <option value="">{t('product.pendingImport.selectInstance')}</option>
              {matchingInstances.map((inst) => (
                <option key={inst.instance_id} value={inst.instance_id} disabled={!inst.import_supported}>
                  {inst.display_name} ({inst.instance_short})
                  {inst.import_supported ? '' : ` (${t('product.library.targetCannotImport')})`}
                </option>
              ))}
            </select>
          </label>
        ) : matchingInstances.length === 1 ? (
          <div className="pd-pending-meta">
            <Tag tone={matchingInstances[0].import_supported ? 'ok' : 'warn'} dot>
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

        {needsFormat ? (
          <label className="pd-pending-field">
            <span className="pd-note">{t('product.pendingImport.archiveFormatLabel')}</span>
            <select
              className="pd-select"
              value={chosenFormat}
              disabled={locked}
              onChange={(e) => setModelFormat(e.target.value)}
            >
              {formatChoices.map((format) => (
                <option key={format} value={format}>
                  {format.toUpperCase()}
                </option>
              ))}
            </select>
          </label>
        ) : null}

        {showConflictPolicy ? (
          <label className="pd-pending-field">
            <span className="pd-note">{t('product.pendingImport.conflictPolicyLabel')}</span>
            <select
              className="pd-select"
              value={conflictPolicy}
              disabled={locked}
              onChange={(e) => setConflictPolicy(e.target.value)}
            >
              <option value="ask">{t('product.pendingImport.policy.ask')}</option>
              <option value="close_and_new">{t('product.pendingImport.policy.closeAndNew')}</option>
              <option value="import_resource">{t('product.pendingImport.policy.importResource')}</option>
            </select>
          </label>
        ) : null}
      </div>

      {phase.kind === 'ambiguous' ? (
        <div className="pd-pending-alert">
          <p className="pd-note">{phase.message}</p>
          <div className="pd-pending-actions">
            {phase.candidates.map((cand) => (
              <button
                key={cand.instance_id}
                type="button"
                className="pd-btn sm primary"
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
              className="pd-btn sm primary"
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
                className="pd-btn sm primary"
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
      {phase.kind === 'ok' ? <Tag tone="ok">{phase.message}</Tag> : null}

      <div className="pd-pending-foot">
        {phase.kind === 'running' ? (
          <Tag tone="info">{phase.stage}</Tag>
        ) : (
          <span className="pd-note">{t('product.pendingImport.localConfirmHint')}</span>
        )}
        <button
          type="button"
          className="pd-btn primary"
          disabled={locked || uncertain || (matchingInstances.length > 1 && !selectedInstance)}
          onClick={() => void runImport()}
        >
          {busy ? t('product.pendingImport.importing') : t('product.pendingImport.confirm')}
        </button>
      </div>
    </div>
  );
}

/// Renders local confirmation cards whenever `meshy-dcc handle-url "meshy-dcc://import?..."`
/// queues an incoming asset import request.
export function PendingImportBanner({
  t,
  local,
  onNavigate,
}: {
  t: T;
  local: boolean;
  onNavigate: (panel: Panel) => void;
}) {
  const pendingQuery = usePendingImportsQuery(local);
  const highlightedId = readPendingImportIdFromUrl();
  const items = useMemo(() => {
    const raw = pendingQuery.data?.items ?? [];
    if (!highlightedId) return raw;
    return [...raw].sort((a, b) => (a.id === highlightedId ? -1 : b.id === highlightedId ? 1 : 0));
  }, [pendingQuery.data?.items, highlightedId]);

  if (!local || items.length === 0) return null;

  return (
    <div className="pd-pending-stack">
      {items.map((item) => (
        <PendingImportCard
          key={item.id}
          t={t}
          item={item}
          highlighted={item.id === highlightedId}
          onNavigate={onNavigate}
        />
      ))}
    </div>
  );
}
