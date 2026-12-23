import type { InstanceRow, Panel } from '../../admin-types';
import { MESHY_LOGO, PRODUCT_SHORT_NAME, WEBSITE_URL, dccName } from './catalog';
import { instanceTone, sceneLabel } from './model';
import { DccLogo, ExternalLink, Icon, type T } from './ui';

export type DevLink = { id: string; label: string; active: boolean; onSelect: () => void };

export function ProductSidebar(props: {
  t: T;
  panel: Panel;
  onNavigate: (panel: Panel) => void;
  reachable: boolean;
  local: boolean;
  instances: InstanceRow[];
  devEnabled: boolean;
  devOpen: boolean;
  onToggleDev: () => void;
  devLinks: DevLink[];
}) {
  const { t, panel, onNavigate } = props;
  const nav = (id: Panel, icon: 'overview' | 'library' | 'connectors' | 'skills' | 'agents', label: string) => (
    <button type="button" className="pd-nav-item" aria-current={panel === id ? 'page' : undefined}
      onClick={() => onNavigate(id)}>
      <Icon name={icon} size={18} stroke={1.5} />
      {label}
    </button>
  );
  const statusText = !props.reachable ? t('product.status.unreachable') : !props.local ? t('product.status.remote') : null;

  return (
    <nav className="pd-sidebar" aria-label={t('common.aria.adminNavigation')}>
      <ExternalLink href={WEBSITE_URL} className="pd-brand">
        <img src={MESHY_LOGO} alt="Meshy" />
        <span className="pd-brand-name">{PRODUCT_SHORT_NAME}</span>
        <span className="pd-sr-only">{t('product.nav.website')}</span>
      </ExternalLink>
      {statusText && (
        <button type="button" className="pd-status-link" onClick={() => onNavigate('settings')}>{statusText}</button>
      )}

      {nav('home', 'overview', t('product.nav.overview'))}
      {nav('library', 'library', t('product.nav.library'))}
      {nav('connectors', 'connectors', t('product.nav.connectors'))}
      {nav('skills', 'skills', t('product.nav.skills'))}
      {nav('agents', 'agents', t('product.nav.agents'))}

      {props.instances.length > 0 && <h2 className="pd-nav-heading">{t('product.nav.connectedNow')}</h2>}
      {props.instances.map((row) => {
        const offline = instanceTone(row) === 'notResponding';
        const detail = offline ? t('product.instance.notResponding') : sceneLabel(row) ?? t('product.overview.table.untitled');
        return (
          <button type="button" key={row.instance_id} className="pd-nav-instance pd-nav-item" onClick={() => onNavigate('home')}>
            <DccLogo dccType={row.dcc_type} name={dccName(row.dcc_type)} size={18} />
            <span className="pd-nav-instance-text">
              <span className="pd-nav-instance-name">{dccName(row.dcc_type)}</span>
              <span className={offline ? 'pd-nav-instance-scene warn' : 'pd-nav-instance-scene'}>{detail}</span>
            </span>
          </button>
        );
      })}

      {props.devEnabled ? (
        <>
          <button type="button" className="pd-nav-item pd-dev-toggle" aria-expanded={props.devOpen} onClick={props.onToggleDev}>
            <Icon name="developer" size={14} stroke={2} />
            <span className="pd-grow">{t('product.nav.developer')}</span>
            <Icon name={props.devOpen ? 'chevronDown' : 'chevronRight'} size={14} stroke={2} />
          </button>
          {props.devOpen ? (
            <div>
              {props.devLinks.map((link) => (
                <button type="button" key={link.id} className="pd-dev-link" aria-current={link.active ? 'page' : undefined}
                  onClick={link.onSelect}>
                  {link.label}
                </button>
              ))}
            </div>
          ) : null}
        </>
      ) : null}

      <div className="pd-sidebar-foot">
        <ExternalLink href={t('product.link.docs')} className="pd-nav-item">
          <Icon name="docs" size={18} stroke={1.5} />
          {t('product.nav.docs')}
        </ExternalLink>
        <button type="button" className="pd-nav-item" aria-current={panel === 'settings' ? 'page' : undefined}
          onClick={() => onNavigate('settings')}>
          <Icon name="settings" size={18} stroke={1.5} />
          {t('product.nav.settings')}
        </button>
      </div>
    </nav>
  );
}
