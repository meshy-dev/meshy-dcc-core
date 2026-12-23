import { useEffect, useRef, useState } from 'react';

import type { MessageKey } from '../../i18n';
import { errorMessage, useConnectorsQuery } from './api';
import { ConnectorPathForm, InstallFeedback, ProjectRows, UpdateActions, useInstaller } from './ConnectorUpdates';
import { DCC_LOGOS, DCC_REQUIREMENTS } from './catalog';
import { connectorKey, connectorProjects, type ConnectorView } from './model';
import { Command, DccLogo, Icon, Tag, type T } from './ui';

type Filter = 'all' | 'installed' | 'available' | 'soon';

const DESCRIPTIONS: Record<string, MessageKey> = {
  blender: 'product.connectors.desc.blender',
  unity: 'product.connectors.desc.unity',
  godot: 'product.connectors.desc.godot',
  unreal: 'product.connectors.desc.unreal',
  maya: 'product.connectors.desc.maya',
  zbrush: 'product.connectors.desc.zbrush',
  freecad: 'product.connectors.desc.freecad',
  'material-maker': 'product.connectors.desc.material-maker',
  houdini: 'product.connectors.desc.houdini',
  substance3d_painter: 'product.connectors.desc.substance3d_painter',
  openscad: 'product.connectors.desc.openscad',
  c4d: 'product.connectors.desc.c4d',
  roblox: 'product.connectors.desc.roblox',
  '3dsmax': 'product.connectors.desc.3dsmax',
  openusd: 'product.connectors.desc.openusd',
  touchdesigner: 'product.connectors.desc.touchdesigner',
  sketchup: 'product.connectors.desc.sketchup',
};

function installCommand(view: ConnectorView, t: T): string {
  const project = view.perProject ? ` --project <${t('product.connectors.project.label')}>` : '';
  return `meshy-dcc install --dcc-type ${view.dccType}${project} --execute`;
}

export function ConnectorsPanel({ t, local, views, onUpdates }: { t: T; local: boolean; views: ConnectorView[]; onUpdates: () => void }) {
  const query = useConnectorsQuery(true, true);
  const [filter, setFilter] = useState<Filter>('all');
  const [search, setSearch] = useState('');
  const [requested] = useState(() => new URL(window.location.href).searchParams.get('dcc')?.trim());
  const installer = useInstaller();
  const { pending, outcomes, runInstall, openProject } = installer;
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

  const count = (state: Filter) => views.filter((v) => v.state === state).length;
  const needle = search.trim().toLowerCase();
  const matches = views.filter((v) => (filter === 'all' || v.state === filter)
    && (!needle || v.name.toLowerCase().includes(needle) || v.dccType.includes(needle)));
  const listed = matches.filter((v) => v.state !== 'soon');
  const soon = matches.filter((v) => v.state === 'soon');

  const metadata = (view: ConnectorView) => {
    const { adapter, dccType } = view;
    const version = view.perProject ? adapter?.version : view.installedVersion ?? adapter?.version;
    const platforms = adapter?.supported_platforms ?? [];
    const kind = !view.installable && adapter?.unavailable_kind;
    const platformHint = platforms.length && platforms.every(p => p.startsWith('windows-'))
      ? 'product.connectors.windowsOnly'
      : platforms.length === 1 && platforms[0] === 'macos-arm64' ? 'product.connectors.macOnly' : 'product.connectors.unsupported';
    return <>
      {DESCRIPTIONS[dccType] && <span className="pd-list-desc">{t(DESCRIPTIONS[dccType])}</span>}
      <div className="pd-connector-meta">
        {dccType === 'openusd' && <Tag tone="muted">{t('product.connectors.noHost')}</Tag>}
        {DCC_REQUIREMENTS[dccType] && <Tag tone="muted">{DCC_REQUIREMENTS[dccType]}</Tag>}
        {version && <Tag tone="muted">{t('product.connectors.version', { version })}</Tag>}
        {view.perProject && <Tag tone="muted">{t('product.connectors.perProject')}</Tag>}
        {view.running && <Tag tone="ok" dot>{t('product.connectors.running')}</Tag>}
        {view.state === 'installed' && view.installable && (view.updateAvailable || query.data?.catalog?.latest_checked !== false) &&
          <Tag tone={view.updateAvailable ? 'info' : 'muted'}>{view.updateAvailable
            ? t('product.connectors.updateTo', { version: adapter?.version ?? '' }) : t('product.connectors.upToDate')}</Tag>}
        {kind === 'unsupported_platform' && (!unsupported || focus === dccType || platformHint !== 'product.connectors.unsupported') &&
          <Tag tone="info">{t(platformHint)}</Tag>}
      </div>
      {kind === 'core_upgrade_required' && <span className="pd-note">{t('product.connectors.coreRequired', { version: adapter?.min_core_version ?? '' })}</span>}
      {kind === 'revoked' && <span className="pd-note">{t('product.connectors.unavailable')}</span>}
      {view.installable && dccType === 'unreal' && <span className="pd-note">{t('product.connectors.unrealNote')}</span>}
      {view.installable && dccType === '3dsmax' && <span className="pd-note">{t('product.connectors.maxNote')}</span>}
      {view.installable && dccType === 'touchdesigner' && <span className="pd-note">{t('product.connectors.touchNote')}</span>}
      {view.experimental && <span className="pd-list-desc">{t('product.connectors.experimentalNote')}</span>}
    </>;
  };

  const statusTag = (view: ConnectorView) => {
    if (view.state !== 'installed') return null;
    const projects = connectorProjects(view).length;
    if (!view.perProject || !projects) return <Tag tone="ok">{t('product.connectors.tag.installed')}</Tag>;
    return <Tag tone="ok">{projects === 1 ? t('product.connectors.tag.oneProject') : t('product.connectors.tag.projects', { count: projects })}</Tag>;
  };

  const actions = (view: ConnectorView) => {
    if (!view.installable) return view.adapter?.unavailable_kind === 'core_upgrade_required'
      ? <button type="button" className="pd-btn secondary" onClick={onUpdates}>{t('product.connectors.goUpdate')}</button> : null;
    return (
      <>
        {view.updates.some(item => !item.project) && <UpdateActions view={view} t={t} installer={installer} />}
        {view.perProject && !view.updates.some((update) => !update.project) ? (
          <button type="button" className="pd-btn secondary" disabled={pending} onClick={() => openProject(view)}>
            {t('product.connectors.addToProject')}
          </button>
        ) : null}
        {!view.perProject && view.state !== 'installed' ? (
          <button type="button" className="pd-btn primary" disabled={pending} onClick={() => void runInstall(view)}>
            {t('product.connectors.install')}
          </button>
        ) : null}
      </>
    );
  };

  return (
    <div className="pd-page narrow pd-connectors">
      <div className="pd-page-head">
        <div>
          <h1 className="pd-h1">{t('product.nav.connectors')}</h1>
          <p className="pd-lead">{t('product.connectors.lead')}</p>
        </div>
        <button type="button" className="pd-btn secondary" disabled={pending || query.isFetching}
          onClick={() => void query.refetch()}>
          {t(query.isFetching ? 'product.installed.checking' : 'product.installed.check')}
        </button>
      </div>
      {unsupported && <div className="pd-banner"><span>{t('product.connectors.system')}</span></div>}
      {query.data?.catalog?.latest_checked === false && <div className="pd-banner info"><span>{t('product.connectors.offline')}</span></div>}
      {busy && <div className="pd-banner info"><span>{t('product.connectors.installing', { app: busy.name })}</span></div>}

      <div className="pd-toolbar">
        <div className="pd-segmented" role="group" aria-label={t('product.connectors.filter')}>
          {(['all', 'installed', 'available', 'soon'] as Filter[]).map((id) => (
            <button type="button" key={id} aria-pressed={filter === id} onClick={() => setFilter(id)}>
              {id === 'all' ? t('product.connectors.filter.all') : t(`product.connectors.filter.${id}` as MessageKey, { count: count(id) })}
            </button>
          ))}
        </div>
        <label className="pd-search">
          <Icon name="search" size={14} />
          <span className="pd-sr-only">{t('product.connectors.search')}</span>
          <input type="search" placeholder={t('product.connectors.search')} value={search} onChange={(e) => setSearch(e.target.value)} />
        </label>
      </div>

      {query.isError ? <p className="pd-error">{t('product.connectors.loadFailed', { reason: errorMessage(query.error) })}</p> : null}

      {!local && listed.some((v) => v.installable) ? (
        <div className="pd-banner info"><span>{t('product.connectors.localOnly')}</span></div>
      ) : null}

      {listed.length > 0 ? (
        <ul className="pd-list">
          {listed.map((view) => (
              <li key={view.dccType} ref={focus === view.dccType ? focusedCard : undefined}
                aria-current={focus === view.dccType ? 'true' : undefined}>
                <DccLogo dccType={view.dccType} name={view.name} size={28} />
                <div className="pd-list-text">
                  <div className="pd-list-title">
                    <h2>{view.name}</h2>
                    {statusTag(view)}
                    {view.experimental ? <Tag tone="warn">{t('product.connectors.tag.experimental')}</Tag> : null}
                  </div>
                  {metadata(view)}
                  {view.restartRequired || (view.upgradeRequired && view.installable) ? (
                    <span className="pd-list-desc" role="status">
                      {t(view.restartRequired ? 'product.connectors.restart' : 'product.connectors.upgradeRequired', { app: view.name })}
                    </span>
                  ) : null}
                </div>
                {local ? <div className="pd-list-actions">{actions(view)}</div> : null}
                {!local && view.installable ? <div className="pd-result"><Command text={installCommand(view, t)} t={t} /></div> : null}
                <ProjectRows view={view} installer={installer} t={t} local={local} />
                <InstallFeedback view={view} installer={installer} t={t} />
                {local && <ConnectorPathForm view={view} installer={installer} t={t} />}
              </li>
          ))}
        </ul>
      ) : null}

      {soon.length > 0 ? (
        <section className="pd-section" aria-labelledby="pd-soon-title">
          <h2 id="pd-soon-title" className="pd-h2">{t('product.connectors.soon')}</h2>
          <ul className="pd-chips">
            {soon.map((view) => (
              <li key={view.dccType} ref={focus === view.dccType ? focusedCard : undefined}
                aria-current={focus === view.dccType ? 'true' : undefined}>
                {DCC_LOGOS[view.dccType] ? <DccLogo dccType={view.dccType} name={view.name} size={14} /> : null}
                {view.name}
              </li>
            ))}
          </ul>
        </section>
      ) : null}

      {needle && matches.length === 0 ? <p className="pd-note">{t('product.connectors.empty', { query: search.trim() })}</p> : null}
    </div>
  );
}
