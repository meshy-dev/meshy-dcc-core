import { useEffect, useRef, useState } from 'react';

import { errorMessage, useConnectorsQuery } from './api';
import { ConnectorPathForm, InstallDetails, InstallFeedback, ProjectRows, useInstaller, type Installer } from './ConnectorUpdates';
import { DCC_REQUIREMENTS } from './catalog';
import { connectorKey, type ConnectorView } from './model';
import { Command, DccLogo, type T } from './ui';

function installCommand(view: ConnectorView, t: T): string {
  const project = view.perProject ? ` --project <${t('product.connectors.project.label')}>` : '';
  return `meshy-dcc install --dcc-type ${view.dccType}${project} --execute`;
}

function requirement(dcc: string, t: T) {
  if (dcc === 'openusd') return t('product.connectors.noHost');
  const versions = DCC_REQUIREMENTS[dcc];
  if (!versions) return null;
  if (dcc === 'openscad') return t('product.connectors.snapshots', { min: versions.min });
  return versions.max
    ? t('product.connectors.range', { min: versions.min, max: versions.max })
    : t('product.connectors.minimum', { min: versions.min });
}

function platformHint(view: ConnectorView, t: T) {
  const platforms = view.adapter?.supported_platforms ?? [];
  if (platforms.length && platforms.every(p => p.startsWith('windows-'))) return t('product.connectors.windowsOnly');
  if (platforms.length === 1 && platforms[0] === 'macos-arm64') return t('product.connectors.macOnly');
  return t('product.connectors.unsupported');
}

function ConnectorAction({ view, installer, onUpdates, t }: {
  view: ConnectorView; installer: Installer; onUpdates: () => void; t: T;
}) {
  const { pending, blocked, outcomes, openProject, runInstall, form, closeForm } = installer;
  const result = outcomes[view.dccType];
  if (result?.tone === 'busy') return (
    <div role="status">
      <span className="pd-sr-only">{t('product.connectors.installing', { app: view.name })}</span>
      <button type="button" className="pd-btn secondary" disabled aria-hidden="true">
        <i className="pd-spinner" />{t('product.connectors.inProgress')}
      </button>
    </div>
  );
  if (!view.installable) return view.adapter?.unavailable_kind === 'core_upgrade_required'
    ? <button type="button" className="pd-btn secondary" onClick={onUpdates}>{t('product.connectors.update')}</button> : null;
  if (form?.dccType === view.dccType) return (
    <button type="button" className="pd-btn tertiary" disabled={pending} onClick={closeForm}>
      {t('product.action.cancel')}
    </button>
  );
  const update = view.updates.some(item => !item.project);
  if (!update && view.perProject) {
    const installed = view.state === 'installed';
    return (
      <button type="button" className={installed ? 'pd-btn tertiary' : 'pd-btn secondary'} disabled={blocked}
        onClick={() => openProject(view)}>
        {t(installed ? 'product.connectors.addToProject' : 'product.connectors.chooseProject')}
      </button>
    );
  }
  if (!update && view.state === 'installed') return null;
  return (
    <button type="button" className="pd-btn secondary" disabled={blocked}
      onClick={() => view.perProject ? openProject(view) : runInstall(view)}>
      {update && view.adapter?.version ? t('product.connectors.updateTo', { version: view.adapter.version })
        : t(update ? 'product.connectors.update' : result?.tone === 'err' ? 'product.connectors.retry' : 'product.connectors.install')}
    </button>
  );
}

export function ConnectorsPanel({ t, local, views, onUpdates }: { t: T; local: boolean; views: ConnectorView[]; onUpdates: () => void }) {
  const query = useConnectorsQuery(true, true);
  const [search, setSearch] = useState('');
  const [requested] = useState(() => new URL(window.location.href).searchParams.get('dcc')?.trim());
  const installer = useInstaller();
  const { reachable, pending, outcomes, openProject } = installer;
  const busy = views.find(v => outcomes[v.dccType]?.tone === 'busy');
  const unsupported = views.some(v => v.adapter?.unavailable_kind === 'unsupported_platform')
    && !views.some(v => v.installable || v.adapter?.unavailable_kind === 'core_upgrade_required');
  const target = requested ? views.find((view) => connectorKey(view.dccType) === connectorKey(requested)) : undefined;
  const focus = target?.dccType;
  const focusedCard = useRef<HTMLLIElement>(null);
  const positioned = useRef(false);
  useEffect(() => {
    if (!target || positioned.current || !focusedCard.current) return;
    positioned.current = true;
    if (local && target.perProject && target.installable && !installer.form && !pending && !outcomes[target.dccType]) openProject(target);
    focusedCard.current.scrollIntoView({ block: 'center' });
  }, [target, local, openProject, installer.form, pending, outcomes]);

  const { isError: listFailed, refetch } = query;
  useEffect(() => {
    if (reachable && listFailed) void refetch();
    // Only when Core answers again: a list that fails by itself waits for the user.
  }, [reachable]);

  const needle = search.trim().toLowerCase();
  const matches = views.filter(v => !needle || v.name.toLowerCase().includes(needle) || v.dccType.toLowerCase().includes(needle));
  const installed = matches.filter(v => v.state === 'installed');
  const available = matches.filter(v => v.state === 'available' || v.state === 'blocked');
  const soon = matches.filter(v => v.state === 'soon');

  function row(view: ConnectorView) {
    const { dccType, adapter, name, installable } = view;
    const expanded = local && installable && installer.form?.dccType === dccType;
    const current = focus === dccType;
    const result = outcomes[dccType];
    const kind = !installable && adapter?.unavailable_kind;
    const platform = kind === 'unsupported_platform' && platformHint(view, t);
    const meta = view.state === 'installed' ? null : requirement(dccType, t);
    const showNotes = expanded || result || view.state === 'installed';
    return (
      <li key={dccType} ref={current ? focusedCard : undefined} aria-current={current || undefined}
        className={expanded ? 'pd-connector open' : current && !installer.form ? 'pd-connector selected' : 'pd-connector'}>
        <div className={platform ? 'pd-connector-line unsupported' : 'pd-connector-line'}>
          <DccLogo dccType={dccType} name={name} size={26} />
          <div className="pd-connector-text">
            <h3>{name}</h3>
            {meta && <span className="pd-connector-meta">{meta}</span>}
            {kind === 'core_upgrade_required' && <p>{t('product.connectors.coreRequired', { version: adapter?.min_core_version ?? '' })}</p>}
            {kind === 'revoked' && <p>{t('product.connectors.unavailable')}</p>}
            {!result && (view.restartRequired || (view.upgradeRequired && installable)) && (
              <p role="status">{t(view.restartRequired ? 'product.connectors.restart' : 'product.connectors.upgradeRequired', { app: name })}</p>
            )}
            {result && result.tone !== 'busy' && <InstallFeedback inline view={view} installer={installer} t={t} />}
            {expanded && dccType === 'unreal' && <p>{t('product.connectors.unrealNote')}</p>}
            {showNotes && installable && dccType === '3dsmax' && result?.tone !== 'ok' && <p>{t('product.connectors.maxNote')}</p>}
            {showNotes && installable && dccType === 'touchdesigner' && <p>{t('product.connectors.touchNote')}</p>}
            {view.experimental && <p className={result || expanded ? undefined : 'pd-sr-only'}>
              {t('product.connectors.tag.experimental')}. {t('product.connectors.experimentalNote')}
            </p>}
          </div>
          {platform && (!unsupported || current || platform !== t('product.connectors.unsupported'))
            ? <span className="pd-connector-platform">{platform}</span>
            : local && <ConnectorAction view={view} installer={installer} onUpdates={onUpdates} t={t} />}
        </div>
        {result?.tone === 'err' && <InstallDetails details={result.details} t={t} />}
        {!local && installable && <div className="pd-result"><Command text={installCommand(view, t)} t={t} /></div>}
        <ProjectRows view={view} installer={installer} t={t} local={local} />
        {expanded && <ConnectorPathForm view={view} installer={installer} t={t} cancelInHeader />}
      </li>
    );
  }

  return (
    <div className="pd-page pd-connectors">
      <div className="pd-page-head">
        <h1 className="pd-h1">{t('product.nav.connectors')}</h1>
        <input className="pd-input" type="search" aria-label={t('product.connectors.search')} placeholder={t('product.connectors.searchHint')}
          value={search} onChange={(e) => setSearch(e.target.value)} />
        {query.data?.catalog?.latest_checked === false && <span className="pd-note" role="status">{t('product.connectors.offline')}</span>}
        <button type="button" className="pd-btn secondary" disabled={pending || query.isFetching}
          aria-busy={query.isFetching} onClick={() => void query.refetch()}>
          {t(query.isFetching ? 'product.installed.checking' : 'product.installed.check')}
        </button>
      </div>
      {!reachable
        ? <p role="alert" className="pd-error">{t('product.connectors.unreachable')}</p>
        : query.isError && <p role="alert" className="pd-error">{t('product.connectors.loadFailed', { reason: errorMessage(query.error) })}</p>}
      {unsupported && <p className="pd-note">{t('product.connectors.system')}</p>}
      {busy && !matches.includes(busy) && <p role="status" className="pd-note">{t('product.connectors.installing', { app: busy.name })}</p>}
      {!local && matches.some(v => v.installable) && <p className="pd-note">{t('product.connectors.localOnly')}</p>}

      {installed.length > 0 && (
        <section aria-labelledby="pd-installed-title">
          <h2 id="pd-installed-title" className="pd-h2">{t('product.installed.title')}</h2>
          <ul className="pd-list">{installed.map(row)}</ul>
        </section>
      )}
      {available.length > 0 && (
        <section aria-labelledby="pd-available-title">
          <h2 id="pd-available-title" className="pd-h2">{t('product.connectors.available')}</h2>
          <ul className="pd-list">{available.map(row)}</ul>
        </section>
      )}
      {soon.length > 0 && (
        <section aria-labelledby="pd-soon-title">
          <h2 id="pd-soon-title" className="pd-h2">{t('product.connectors.soon')}</h2>
          <ul className="pd-chips">
            {soon.map((view) => (
              <li key={view.dccType} ref={focus === view.dccType ? focusedCard : undefined}
                aria-current={focus === view.dccType ? 'true' : undefined}>{view.name}</li>
            ))}
          </ul>
        </section>
      )}
      {needle && matches.length === 0 && !query.isPending && !query.isError && (
        <p role="status" className="pd-note">{t('product.connectors.empty', { query: search.trim() })}</p>
      )}
    </div>
  );
}
