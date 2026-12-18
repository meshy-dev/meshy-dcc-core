import { useState } from 'react';
import { errorCode, errorMessage, useInstallConnector, useInstallingConnector } from './api';
import type { ConnectorView, InstallReport } from './model';
import type { T } from './ui';

/// Why an install report failed, in the words the CLI used.
function reportReason(report: InstallReport): string {
  const step = report.steps?.find((s) => s.status === 'failed' && s.message);
  return report.error?.message ?? step?.message ?? report.error?.code ?? report.status;
}

type Outcome = { tone: 'ok' | 'err' | 'busy'; text: string };

type Paths = { project?: string; dcc_path?: string };

export function useConnectorInstaller(t: T) {
  const install = useInstallConnector();
  const pending = useInstallingConnector();
  const [outcomes, setOutcomes] = useState<Record<string, Outcome>>({});

  const runInstall = async (view: ConnectorView, paths: Paths = {}) => {
    if (view.running && !window.confirm(t('product.connectors.restartConfirm', { app: view.name }))) return;
    setOutcomes((prev) => ({ ...prev, [view.dccType]: { tone: 'busy', text: t('product.connectors.installing') } }));
    let outcome: Outcome;
    let result: 'installed' | 'appMissing' | undefined;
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
      if (installed) result = 'installed';
      if (appMissing) result = 'appMissing';
    } catch (err) {
      const code = errorCode(err);
      outcome = code === 'install_in_progress'
        ? { tone: 'err', text: t('product.connectors.busy') }
        : { tone: 'err', text: t('product.connectors.failed', { reason: errorMessage(err) }) };
    }
    setOutcomes((prev) => ({ ...prev, [view.dccType]: outcome }));
    return result;
  };

  return { pending, outcomes, runInstall };
}

type Installer = ReturnType<typeof useConnectorInstaller>;

export function UpdateActions({ view, installer, t, onProject }: {
  view: ConnectorView;
  installer: Installer;
  t: T;
  onProject?: () => void;
}) {
  const focusProject = () => {
    if (onProject) onProject();
    else window.location.search = new URLSearchParams({ tab: 'connectors', dcc: view.dccType }).toString();
  };
  return view.updates.map(({ project, version }, index) => (
    <button key={project ?? index} type="button" className="pd-btn sm secondary"
      disabled={installer.pending}
      onClick={() => view.perProject && !project ? focusProject() : void installer.runInstall(view, { project })}>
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
      {local && <UpdateActions view={view} installer={installer} t={t} />}
      {local && view.state === 'available' && (
        <button type="button" className="pd-btn sm secondary" disabled={installer.pending}
          onClick={() => void installer.runInstall(view)}>{t('product.connectors.install')}</button>
      )}
      {outcome && <span className={outcome.tone === 'err' ? 'pd-error' : 'pd-note'}>{outcome.text}</span>}
    </div>
  );
}
