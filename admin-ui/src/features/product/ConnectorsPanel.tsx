import { useEffect, useRef, useState } from 'react';

import type { MessageKey } from '../../i18n';
import { errorMessage, useConnectorsQuery } from './api';
import { UpdateActions, useConnectorInstaller } from './ConnectorUpdates';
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

/// The path an install still needs: a project folder, or where the app is
/// when the CLI could not find it.
type PathForm = { dccType: string; kind: 'project' | 'app'; project?: string };

export function ConnectorsPanel({ t, local, views }: { t: T; local: boolean; views: ConnectorView[] }) {
  const query = useConnectorsQuery(true, true);
  const [filter, setFilter] = useState<Filter>('all');
  const [search, setSearch] = useState('');
  const [requested] = useState(() => new URL(window.location.href).searchParams.get('dcc')?.trim());
  const [form, setForm] = useState<PathForm | null>(null);
  const [formPath, setFormPath] = useState('');
  const installer = useConnectorInstaller(t);
  const { pending, outcomes } = installer;
  const target = requested ? views.find((view) => connectorKey(view.dccType) === connectorKey(requested)) : undefined;
  const focus = target?.dccType;
  const focusedCard = useRef<HTMLLIElement>(null);
  const positioned = useRef(false);
  useEffect(() => {
    if (!target || positioned.current || !focusedCard.current) return;
    positioned.current = true;
    if (local && target.perProject && target.installable) setForm({ dccType: target.dccType, kind: 'project' });
    focusedCard.current.scrollIntoView({ block: 'center' });
  }, [target, local]);

  const count = (state: Filter) => views.filter((v) => v.state === state).length;
  const needle = search.trim().toLowerCase();
  const matches = views.filter((v) => (filter === 'all' || v.state === filter)
    && (!needle || v.name.toLowerCase().includes(needle) || v.dccType.includes(needle)));
  const listed = matches.filter((v) => v.state !== 'soon');
  const soon = matches.filter((v) => v.state === 'soon');

  const runInstall = async (view: ConnectorView, paths: { project?: string; dcc_path?: string } = {}) => {
    const result = await installer.runInstall(view, paths);
    if (result === 'installed') setForm(null);
    if (result === 'appMissing') {
      setForm({ dccType: view.dccType, kind: 'app', project: paths.project });
      setFormPath('');
    }
    return result;
  };

  const description = (view: ConnectorView) => {
    const parts = [
      DESCRIPTIONS[view.dccType] ? t(DESCRIPTIONS[view.dccType]) : null,
      DCC_REQUIREMENTS[view.dccType] ?? null,
    ];
    const version = view.updates[0]?.version ?? view.installedVersion ?? view.adapter?.version;
    if (version) {
      const status = view.state === 'installed'
        ? view.updateAvailable
          ? t('product.connectors.updateTo', { version: view.adapter?.version ?? '' })
          : t('product.connectors.upToDate')
        : null;
      parts.push([t('product.connectors.version', { version }), status].filter(Boolean).join(', '));
    }
    if (view.perProject && view.state !== 'installed') parts.push(t('product.connectors.perProject'));
    if (view.dccType === 'unreal') parts.push(t('product.connectors.unrealNote'));
    if (view.experimental) parts.push(t('product.connectors.experimentalNote'));
    return parts.filter(Boolean).join(' · ');
  };

  const statusTag = (view: ConnectorView) => {
    if (view.state !== 'installed') return null;
    const projects = connectorProjects(view).length;
    if (!view.perProject || !projects) return <Tag tone="ok">{t('product.connectors.tag.installed')}</Tag>;
    return <Tag tone="ok">{projects === 1 ? t('product.connectors.tag.oneProject') : t('product.connectors.tag.projects', { count: projects })}</Tag>;
  };

  const actions = (view: ConnectorView) => {
    if (!view.installable) return null;
    const openProject = () => {
      setForm({ dccType: view.dccType, kind: 'project' });
      setFormPath('');
    };
    return (
      <>
        <UpdateActions view={view} t={t} installer={{ ...installer, runInstall }} onProject={openProject} />
        {view.perProject && !view.updates.some((update) => !update.project) ? (
          <button type="button" className="pd-btn secondary" disabled={pending} onClick={openProject}>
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
    <div className="pd-page narrow">
      <div className="pd-page-head">
        <div>
          <h1 className="pd-h1">{t('product.nav.connectors')}</h1>
          <p className="pd-lead">{t('product.connectors.lead')}</p>
        </div>
      </div>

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
          {listed.map((view) => {
            const outcome = outcomes[view.dccType];
            return (
              <li key={view.dccType} ref={focus === view.dccType ? focusedCard : undefined}
                aria-current={focus === view.dccType ? 'true' : undefined}>
                <DccLogo dccType={view.dccType} name={view.name} size={28} />
                <div className="pd-list-text">
                  <div className="pd-list-title">
                    <h2>{view.name}</h2>
                    {statusTag(view)}
                    {view.experimental ? <Tag tone="warn">{t('product.connectors.tag.experimental')}</Tag> : null}
                  </div>
                  <span className="pd-list-desc">{description(view)}</span>
                  {view.restartRequired || view.upgradeRequired ? (
                    <span className="pd-list-desc" role="status">
                      {t(view.restartRequired ? 'product.connectors.restart' : 'product.connectors.upgradeRequired', { app: view.name })}
                    </span>
                  ) : null}
                </div>
                {local ? <div className="pd-list-actions">{actions(view)}</div> : null}
                {!local && view.installable ? <div className="pd-result"><Command text={installCommand(view, t)} t={t} /></div> : null}
                {local && form?.dccType === view.dccType ? (
                  <form className="pd-project-form" onSubmit={(e) => {
                    e.preventDefault();
                    const path = formPath.trim();
                    if (path) void runInstall(view, form.kind === 'app' ? { dcc_path: path, project: form.project } : { project: path });
                  }}>
                    <label className="pd-sr-only" htmlFor={`pd-path-${view.dccType}`}>
                      {form.kind === 'app' ? t('product.connectors.app.label', { app: view.name }) : t('product.connectors.project.label')}
                    </label>
                    <input id={`pd-path-${view.dccType}`} className="pd-input pd-mono-text" value={formPath} autoFocus
                      placeholder={form.kind === 'app' ? t('product.connectors.app.placeholder', { app: view.name }) : t('product.connectors.project.placeholder')}
                      onChange={(e) => setFormPath(e.target.value)} />
                    <button type="submit" className="pd-btn primary" disabled={!formPath.trim() || pending}>
                      {t('product.connectors.install')}
                    </button>
                    <button type="button" className="pd-btn tertiary" disabled={pending} onClick={() => setForm(null)}>
                      {t('product.action.cancel')}
                    </button>
                  </form>
                ) : null}
                {outcome ? (
                  <p className={outcome.tone === 'err' ? 'pd-result pd-error' : 'pd-result pd-note'} role="status">{outcome.text}</p>
                ) : null}
              </li>
            );
          })}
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
