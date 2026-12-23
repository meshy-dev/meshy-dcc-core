import { useCallback, useId, useState } from 'react';
import { countConnectorActivity, errorCode, errorMessage, useConnectorProjectsQuery, useInstallConnector, useInstallingConnector } from './api';
import { isNewer, type ConnectorView, type InstallReport } from './model';
import { Tag, type T } from './ui';

/// Why an install report failed, in the words the CLI used.
function reportReason(report: InstallReport): string {
  const step = report.steps?.find((s) => s.status === 'failed' && s.message);
  return report.error?.message ?? step?.message ?? report.error?.code ?? report.status;
}

type Outcome = { tone: 'ok' | 'err' | 'busy'; text: string };

/// The path an install still needs: a project folder, or where the app is
/// when the CLI could not find it.
type PathForm = { dccType: string; kind: 'project' | 'app'; project?: string };

type Paths = { project?: string; dcc_path?: string };

export function useConnectorInstaller(t: T) {
  const install = useInstallConnector();
  const pending = useInstallingConnector();
  const [form, setForm] = useState<PathForm | null>(null);
  const openProject = useCallback((view: ConnectorView) => {
    countConnectorActivity(view.dccType, 'form_opened');
    setForm({ dccType: view.dccType, kind: 'project' });
  }, []);
  const [outcomes, setOutcomes] = useState<Record<string, Outcome>>({});

  const runInstall = async (view: ConnectorView, paths: Paths = {}) => {
    if (view.running && !window.confirm(t('product.connectors.restartConfirm', { app: view.name }))) {
      countConnectorActivity(view.dccType, 'restart_declined');
      return;
    }
    setOutcomes((prev) => ({ ...prev, [view.dccType]: { tone: 'busy', text: t('product.connectors.installing') } }));
    let outcome: Outcome;
    try {
      const report = await install.mutateAsync({ dcc_type: view.dccType, ...paths });
      // `partial` is a normal install: the host registers itself when it starts.
      const installed = report.status === 'ok' || report.status === 'partial';
      const appMissing = report.error?.code === 'DCC_PATH_REQUIRED';
      outcome = installed
        ? { tone: 'ok', text: t('product.connectors.done', { app: view.name, version: report.adapter_version }) }
        : appMissing
          ? { tone: 'err', text: t('product.connectors.app.notFound', { app: view.name }) }
          : { tone: 'err', text: t('product.connectors.failed', { reason: reportReason(report) }) };
      if (installed) setForm(null);
      if (appMissing) {
        countConnectorActivity(view.dccType, 'form_opened');
        setForm({ dccType: view.dccType, kind: 'app', project: paths.project });
      }
    } catch (err) {
      const code = errorCode(err);
      outcome = code === 'install_in_progress'
        ? { tone: 'err', text: t('product.connectors.busy') }
        : { tone: 'err', text: t('product.connectors.failed', { reason: errorMessage(err) }) };
    }
    setOutcomes((prev) => ({ ...prev, [view.dccType]: outcome }));
  };

  const closeForm = () => {
    if (form) countConnectorActivity(form.dccType, 'form_cancelled');
    setForm(null);
  };
  return { pending, outcomes, runInstall, form, openProject, closeForm };
}

type Installer = ReturnType<typeof useConnectorInstaller>;

type ActionProps = { view: ConnectorView; installer: Installer; t: T };

export function ConnectorPathForm({ view, installer, t }: ActionProps) {
  const form = installer.form;
  if (form?.dccType !== view.dccType) return null;
  return <PathFields key={form.dccType + form.kind} view={view} installer={installer} t={t} form={form} />;
}

function PathFields({ view, installer, t, form }: ActionProps & { form: PathForm }) {
  const id = useId();
  const { pending, runInstall } = installer;
  const project = form.kind === 'project';
  const query = useConnectorProjectsQuery(view.dccType, project);
  const projects = query.isError ? [] : query.data?.projects ?? [];
  const [manual, setManual] = useState(false);
  const expanded = !project || manual || (!query.isPending && !projects.length);
  return (
    <div className="pd-project-form">
      {project && (
        <section className="pd-recent" aria-labelledby={id + '-title'}>
          <strong id={id + '-title'}>{t('product.connectors.recent.title')}</strong>
          {!projects.length && <span className="pd-list-desc" aria-live="polite">
            {t(query.isPending ? 'product.connectors.recent.loading'
              : query.isError ? 'product.connectors.recent.failed' : 'product.connectors.recent.empty')}
          </span>}
          {projects.map((item) => {
            const update = isNewer(view.adapter?.version, item.installed_version ?? undefined);
            return (
              <div className="pd-recent-row" key={item.path}>
                <div className="pd-list-text">
                  <div className="pd-list-title">
                    <strong>{item.name}</strong>
                    {item.engine_version && <Tag tone="muted">{item.engine_version}</Tag>}
                    {item.installed && <Tag tone={update ? 'warn' : 'ok'}>
                      {t('product.connectors.recent.installed', { version: item.installed_version ?? '' })}
                      {update && ' · ' + t('product.connectors.recent.available')}
                    </Tag>}
                  </div>
                  <span className="pd-list-desc pd-recent-path" title={item.path}>
                    {t(`product.connectors.recent.${item.source}`)} · <bdi>{item.path}</bdi>
                  </span>
                </div>
                <button type="button" className="pd-btn secondary sm" disabled={pending}
                  onClick={() => void runInstall(view, { project: item.path })}>
                  {t(update ? 'product.connectors.update' : item.installed ? 'product.connectors.recent.reinstall' : 'product.connectors.install')}
                </button>
              </div>
            );
          })}
        </section>
      )}
      {project && (projects.length > 0 || query.isPending) && (
        <button type="button" className="pd-btn tertiary" aria-expanded={expanded}
          disabled={pending} onClick={() => setManual(!manual)}>{t('product.connectors.recent.other')}</button>
      )}
      {expanded && (
        <form className="pd-path-entry" onSubmit={(e) => {
          e.preventDefault();
          const path = String(new FormData(e.currentTarget).get('path') ?? '').trim();
          if (path) void runInstall(view, project ? { project: path } : { dcc_path: path, project: form.project });
        }}>
          <label className="pd-sr-only" htmlFor={id}>
            {project ? t('product.connectors.project.label') : t('product.connectors.app.label', { app: view.name })}
          </label>
          <input id={id} className="pd-input pd-mono-text" name="path" autoFocus
            placeholder={project ? t('product.connectors.project.placeholder') : t('product.connectors.app.placeholder', { app: view.name })}
            required disabled={pending} />
          <button type="submit" className="pd-btn primary" disabled={pending}>{t('product.connectors.install')}</button>
        </form>
      )}
      <button type="button" className="pd-btn tertiary" disabled={pending} onClick={installer.closeForm}>
        {t('product.action.cancel')}
      </button>
    </div>
  );
}

export function UpdateActions({ view, installer, t }: ActionProps) {
  return view.updates.map(({ project, version }, index) => (
    <button key={project ?? index} type="button" className="pd-btn sm secondary"
      disabled={installer.pending}
      onClick={() => view.perProject && !project ? installer.openProject(view) : void installer.runInstall(view, { project })}>
      {t('product.connectors.update')}{project ? ` · ${project} (${version})` : ''}
    </button>
  ));
}

export function UpgradeBanner({ view, t, local }: {
  view: ConnectorView;
  t: T;
  local: boolean;
}) {
  const installer = useConnectorInstaller(t);
  const outcome = installer.outcomes[view.dccType];
  return (
    <div className="pd-banner pd-upgrade" role="status">
      <span>{t(view.restartRequired ? 'product.connectors.restart' : 'product.connectors.upgradeRequired', { app: view.name })}</span>
      {local && view.perProject && view.installable ? (
        <button type="button" className="pd-btn sm secondary" disabled={installer.pending}
          onClick={() => installer.openProject(view)}>{t('product.connectors.update')}</button>
      ) : local && <UpdateActions view={view} installer={installer} t={t} />}
      {local && !view.perProject && view.state === 'available' && (
        <button type="button" className="pd-btn sm secondary" disabled={installer.pending}
          onClick={() => void installer.runInstall(view)}>{t('product.connectors.install')}</button>
      )}
      {local && <ConnectorPathForm view={view} installer={installer} t={t} />}
      {outcome && <span className={outcome.tone === 'err' ? 'pd-error' : 'pd-note'}>{outcome.text}</span>}
    </div>
  );
}
