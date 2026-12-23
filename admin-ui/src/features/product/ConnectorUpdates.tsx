import { createContext, useCallback, useContext, useEffect, useId, useRef, useState } from 'react';
import { countConnectorActivity, errorCode, errorMessage, useConnectorProjectsQuery, useInstallConnector, useInstallingConnector, usePickPath } from './api';
import { absolutePath, appCandidates, failureHint, pathPlatform } from './connectorInstall';
import { connectorProjects, isNewer, type ConnectorView } from './model';
import { CopyButton, Icon, type T } from './ui';

type Outcome =
  | { tone: 'busy' }
  | { tone: 'ok'; version: string; restart: 'always' | 'ifOpen' | null }
  | { tone: 'err'; code: string | null; details: string };

type PathForm = { dccType: string; kind: 'project' | 'app'; project?: string; candidates?: string[] };
type Paths = { project?: string; dcc_path?: string };

/// `reachable`: whether Core answers. Installs wait while it does not.
export function useConnectorInstaller(reachable = true) {
  const install = useInstallConnector();
  const pending = useInstallingConnector();
  const blocked = pending || !reachable;
  const [form, setForm] = useState<PathForm | null>(null);
  const openProject = useCallback((view: ConnectorView) => {
    countConnectorActivity(view.dccType, 'form_opened');
    setForm({ dccType: view.dccType, kind: 'project' });
  }, []);
  const [outcomes, setOutcomes] = useState<Record<string, Outcome>>({});
  const [confirmation, setConfirmation] = useState<{ view: ConnectorView; paths: Paths } | null>(null);

  const execute = async (view: ConnectorView, paths: Paths) => {
    const dccType = view.dccType;
    const record = (outcome: Outcome) => setOutcomes(prev => ({ ...prev, [dccType]: outcome }));
    record({ tone: 'busy' });
    try {
      const report = await install.mutateAsync({ dcc_type: dccType, ...paths });
      // A partial report can mean deferred registration or a failed rollback.
      if (!report.error && (report.status === 'ok' || report.status === 'partial')) {
        const restart = view.running ? 'always' : report.status === 'partial' ? 'ifOpen' : null;
        record({ tone: 'ok', version: report.adapter_version, restart });
        setForm(null);
        return;
      }
      const code = report.error?.code ?? report.status;
      const details = [...new Set([report.error?.message, ...(report.steps ?? [])
        .filter(step => step.status === 'failed').map(step => step.message)].filter(Boolean))].join('\n') || code;
      record({ tone: 'err', code, details });
      if (code === 'DCC_PATH_REQUIRED') {
        countConnectorActivity(dccType, 'form_opened');
        setForm({ dccType, kind: 'app', project: paths.project, candidates: appCandidates(details) });
      }
    } catch (err) {
      record({ tone: 'err', code: errorCode(err), details: errorMessage(err) });
    }
  };

  const runInstall = (view: ConnectorView, paths: Paths = {}) => {
    if (blocked) return;
    if (view.running) setConfirmation({ view, paths });
    else void execute(view, paths);
  };

  const respond = (accepted: boolean) => {
    if (!confirmation) return;
    setConfirmation(null);
    if (accepted) void execute(confirmation.view, confirmation.paths);
    else countConnectorActivity(confirmation.view.dccType, 'restart_declined');
  };

  const closeForm = () => {
    if (form) countConnectorActivity(form.dccType, 'form_cancelled');
    setForm(null);
  };
  return { reachable, pending, blocked, outcomes, runInstall, form, openProject, closeForm, confirmation, respond };
}

export type Installer = ReturnType<typeof useConnectorInstaller>;
type ActionProps = { view: ConnectorView; installer: Installer; t: T };

export const InstallerContext = createContext<Installer | null>(null);
export function useInstaller() {
  const value = useContext(InstallerContext);
  if (!value) throw new Error('Missing connector installer');
  return value;
}

export function RestartConfirmation({ installer, t }: { installer: Installer; t: T }) {
  const ref = useRef<HTMLDialogElement>(null);
  const id = useId();
  const { confirmation, respond } = installer;
  useEffect(() => {
    if (confirmation) ref.current?.showModal();
  }, [confirmation]);
  if (!confirmation) return null;
  return (
    <dialog ref={ref} className="pd-restart" aria-labelledby={id} onCancel={() => respond(false)}>
      <p id={id}>{t('product.connectors.restartConfirm', { app: confirmation.view.name })}</p>
      {confirmation.paths.project && <bdi>{confirmation.paths.project}</bdi>}
      <div className="pd-update-actions">
        <button type="button" className="pd-btn secondary" onClick={() => respond(false)}>{t('product.action.cancel')}</button>
        <button type="button" className="pd-btn primary" disabled={installer.blocked} onClick={() => respond(true)}>{t('product.connectors.proceed')}</button>
      </div>
    </dialog>
  );
}

export function InstallDetails({ details, t }: { details: string; t: T }) {
  return (
    <details key={details} className="pd-install-error">
      <summary>{t('product.connectors.details')}</summary>
      <div className="pd-code">
        <pre>{details}</pre>
        <CopyButton text={details} t={t} />
      </div>
    </details>
  );
}

export function InstallFeedback({ view, installer, t, inline }: ActionProps & { inline?: boolean }) {
  const result = installer.outcomes[view.dccType];
  if (!result) return null;
  const app = view.name;
  if (result.tone === 'busy') return (
    <div role="status" className="pd-result pd-note"><i className="pd-spinner" />{t('product.connectors.installing', { app })}</div>
  );
  if (result.tone === 'ok') return (
    <div role="status" className="pd-result pd-note">
      {t('product.connectors.done', { app, version: result.version })}
      {result.restart && ' ' + t(result.restart === 'always' ? 'product.connectors.restart' : 'product.connectors.restartIfOpen', { app })}
    </div>
  );
  const hint = result.code === 'DCC_PATH_REQUIRED'
    ? (/Found more than one/i.test(result.details) ? 'product.connectors.app.multiple' : 'product.connectors.app.notFound')
    : failureHint(result.code, result.details);
  return (
    <div className="pd-result">
      <p role="status" className="pd-error">{t(hint, { app })}</p>
      {!inline && <InstallDetails details={result.details} t={t} />}
    </div>
  );
}

export function ConnectorPathForm({ view, installer, t, cancelInHeader }: ActionProps & { cancelInHeader?: boolean }) {
  const form = installer.form;
  if (!view.installable || form?.dccType !== view.dccType) return null;
  return (
    <div className="pd-project-form">
      <PathFields key={form.dccType + form.kind} view={view} installer={installer} t={t} form={form} />
      {!cancelInHeader && (
        <button type="button" className="pd-btn tertiary" disabled={installer.pending} onClick={installer.closeForm}>
          {t('product.action.cancel')}
        </button>
      )}
    </div>
  );
}

function PathFields({ view, installer, t, form }: ActionProps & { form: PathForm }) {
  const id = useId();
  const { pending, blocked, runInstall } = installer;
  const project = form.kind === 'project';
  const query = useConnectorProjectsQuery(view.dccType, project);
  const projects = query.isError ? [] : query.data?.projects ?? [];
  const [invalid, setInvalid] = useState(false);
  const [manual, setManual] = useState(false);
  const [{ value, picked }, setField] = useState({ value: '', picked: false });
  const picker = usePickPath();
  const request = useRef<AbortController | null>(null);
  const [notice, setNotice] = useState<'waiting' | 'busy' | 'unavailable' | null>(null);
  const expanded = !project || manual || (!query.isPending && !projects.length);
  useEffect(() => {
    const abort = () => {
      request.current?.abort();
      request.current = null;
      setNotice(null);
    };
    window.addEventListener('pagehide', abort);
    return () => {
      window.removeEventListener('pagehide', abort);
      abort();
    };
  }, [expanded]);

  async function choose() {
    if (request.current) {
      setNotice('busy');
      return;
    }
    const controller = new AbortController();
    request.current = controller;
    const timeout = window.setTimeout(() => controller.abort(), 310_000);
    setNotice('waiting');
    try {
      const result = await picker.mutateAsync({
        dcc_type: view.dccType, mode: project ? 'folder' : 'app',
        initial_dir: project && absolutePath(value) ? value : undefined,
        signal: controller.signal,
      });
      if (controller.signal.aborted) return;
      setNotice(null);
      if (!result.cancelled) {
        setField({ value: result.path, picked: true });
        setInvalid(false);
      }
    } catch (err) {
      if (request.current === controller) setNotice(errorCode(err) === 'picker_in_progress' ? 'busy' : 'unavailable');
    } finally {
      window.clearTimeout(timeout);
      if (request.current === controller) request.current = null;
    }
  }

  return (
    <>
      {project && (projects.length > 0 || query.isPending || query.isError || !value) && (
        <section className="pd-recent" aria-labelledby={id + '-title'}>
          <p id={id + '-title'} className={projects.length ? undefined : 'pd-sr-only'}>{t('product.connectors.recent.title')}</p>
          {!projects.length && <span className="pd-list-desc" aria-live="polite">
            {t(query.isPending ? 'product.connectors.recent.loading'
              : query.isError ? 'product.connectors.recent.failed' : 'product.connectors.recent.empty')}
          </span>}
          {projects.map((item) => {
            const update = isNewer(view.adapter?.version, item.installed_version ?? undefined);
            return (
              <button type="button" className="pd-option pd-recent-row" key={item.path} disabled={blocked}
                onClick={() => runInstall(view, { project: item.path })}>
                <strong>{item.name}</strong>
                <bdi className="pd-recent-path" title={item.path}>{item.path}</bdi>
                {item.engine_version && <span>{item.engine_version}</span>}
                {item.installed && <span>{t('product.connectors.recent.installed', { version: item.installed_version ?? '' })}</span>}
                <span className="pd-option-action">
                  {t(update ? 'product.connectors.update' : item.installed ? 'product.connectors.recent.reinstall' : 'product.connectors.install')}
                </span>
              </button>
            );
          })}
        </section>
      )}
      {project && (projects.length > 0 || query.isPending) && (
        <button type="button" className="pd-option" aria-expanded={expanded} disabled={pending} onClick={() => setManual(!manual)}>
          <Icon name="folder" size={18} stroke={1.5} />
          <strong>{t('product.connectors.recent.other')}</strong>
        </button>
      )}
      {form.candidates?.map(path => (
        <button type="button" key={path} className="pd-option pd-candidate" disabled={blocked}
          onClick={() => runInstall(view, { dcc_path: path, project: form.project })}>
          <strong>{projectName(path)}</strong>
          <bdi className="pd-recent-path" title={path}>{path}</bdi>
          <span className="pd-option-action">{t('product.connectors.install')}</span>
        </button>
      ))}
      {expanded && (
        <form className="pd-path-entry" onSubmit={(e) => {
          e.preventDefault();
          const path = picked ? value : value.trim();
          if (!absolutePath(path)) {
            setInvalid(true);
            return;
          }
          runInstall(view, project ? { project: path } : { dcc_path: path, project: form.project });
        }}>
          <label className="pd-sr-only" htmlFor={id}>
            {project ? t('product.connectors.project.label') : t('product.connectors.app.label', { app: view.name })}
          </label>
          <input id={id} className="pd-input" name="path" autoFocus
            aria-invalid={invalid} aria-describedby={invalid ? id + '-error' : undefined}
            value={value} onChange={e => {
              request.current?.abort();
              request.current = null;
              setNotice(null);
              setField({ value: e.target.value, picked: false });
              setInvalid(false);
            }}
            placeholder={project ? t('product.connectors.project.placeholder')
              : t(pathPlatform() === 'windows' ? 'product.connectors.app.windows'
                : pathPlatform() === 'mac' ? 'product.connectors.app.placeholder' : 'product.connectors.app.other', { app: view.name })}
            required disabled={pending} />
          {pathPlatform() !== 'other' && (
            <button type="button" className="pd-btn secondary" aria-busy={picker.isPending} disabled={blocked} onClick={choose}>
              {t(project ? 'product.connectors.picker.folder' : 'product.connectors.picker.app')}
            </button>
          )}
          <button type="submit" className={installer.confirmation || pending ? 'pd-btn secondary' : 'pd-btn primary'}
            disabled={blocked}>{t('product.connectors.install')}</button>
        </form>
      )}
      {expanded && notice && <span role="status" className="pd-result pd-note">{t(`product.connectors.picker.${notice}`)}</span>}
      {invalid && <span id={id + '-error'} role="alert" className="pd-error">{t('product.connectors.absolute')}</span>}
    </>
  );
}

function projectName(path: string) {
  return path.split(/[\\/]/).filter(Boolean).at(-1) ?? path;
}

export function ProjectRows({ view, installer, t, local, updatesOnly = false }: ActionProps & { local: boolean; updatesOnly?: boolean }) {
  if (!view.perProject) return null;
  return connectorProjects(view).map(({ project, adapter_version }) => {
    if (!project) return null;
    const update = view.updates.some(item => item.project === project);
    if (updatesOnly && !update) return null;
    const name = projectName(project);
    return (
      <div key={project} className="pd-project-row">
        <details className="pd-project-name">
          <summary><bdi title={project}>{name}</bdi></summary>
          <bdi>{project}</bdi>
        </details>
        {!updatesOnly && <bdi className="pd-recent-path" title={project}>{project}</bdi>}
        <span>{adapter_version}</span>
        {local && update && <button type="button" className="pd-btn sm secondary"
          aria-label={t('product.connectors.update') + ' ' + name} title={project}
          disabled={installer.blocked} onClick={() => installer.runInstall(view, { project })}>
          {!updatesOnly && view.adapter?.version
            ? t('product.connectors.updateTo', { version: view.adapter.version }) : t('product.connectors.update')}
        </button>}
      </div>
    );
  });
}

export function UpdateActions({ view, installer, t }: ActionProps) {
  return <>
    <ProjectRows view={view} installer={installer} t={t} local updatesOnly />
    {view.updates.some(item => !item.project) && (
      <button type="button" className="pd-btn sm secondary" disabled={installer.blocked}
        onClick={() => view.perProject ? installer.openProject(view) : installer.runInstall(view)}>
        {t('product.connectors.update')}
      </button>
    )}
  </>;
}

export function UpgradeBanner({ view, t, local }: {
  view: ConnectorView;
  t: T;
  local: boolean;
}) {
  const installer = useInstaller();
  return (
    <div className="pd-banner pd-upgrade" role="status">
      <span>{t(view.restartRequired ? 'product.connectors.restart' : 'product.connectors.upgradeRequired', { app: view.name })}</span>
      {local && <UpdateActions view={view} installer={installer} t={t} />}
      {local && view.perProject && view.installable && !view.restartRequired && !view.updates.some(item => !item.project) && (
        <button type="button" className="pd-btn sm secondary" disabled={installer.blocked}
          onClick={() => installer.openProject(view)}>{t('product.connectors.recent.other')}</button>
      )}
      {local && !view.perProject && view.state === 'available' && (
        <button type="button" className="pd-btn sm secondary" disabled={installer.blocked}
          onClick={() => installer.runInstall(view)}>{t('product.connectors.install')}</button>
      )}
      {local && <ConnectorPathForm view={view} installer={installer} t={t} />}
      <InstallFeedback view={view} installer={installer} t={t} />
    </div>
  );
}
