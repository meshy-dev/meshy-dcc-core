import { useCallback, useEffect, useMemo, useState, type Dispatch, type SetStateAction } from 'react';
import type { NavigateOptions, OpenApiSource, Panel, SetupUrlMode, Translator } from '../admin-types';
import {
  gatewayOpenApiSource,
  NAVIGATION,
  readOpenApiSourceFromUrl,
  readPanelFromUrl,
  readStatsRangeFromUrl,
  readTraceIdFromUrl,
  STATS_RANGE_IDS,
} from '../admin-ui-core';
import type { DiscoverTab } from '../features/discover';
import type { OverviewTab } from '../features/overview';
import type { DevLink } from '../features/product';
import type { MessageKey } from '../i18n';
import type { LogSeverityFilter } from '../logs';
import {
  canonicalAdminPanelTarget,
  readDiscoverTabFromUrl,
  readOverviewTabFromUrl,
  readReliabilityTabFromUrl,
  readSessionsTabFromUrl,
  readTracesTabFromUrl,
  type ReliabilityTab,
  type SessionsTab,
} from '../navigation';

export type TracesTab = 'traces' | 'calls';

export type PushAdminUrlOptions = {
  traceId?: string | null;
  range?: string | null;
  openApiSource?: OpenApiSource | null;
  replace?: boolean;
  discoverTab?: string | null;
  overviewTab?: string | null;
  tracesTab?: string | null;
  sessionsTab?: string | null;
  reliabilityTab?: string | null;
};

const DEV_DETAILS_KEY = 'meshy-dcc-ui-developer';

/// The Developer section is off unless the user turned it on in Settings.
export function readDevEnabled(): boolean {
  try {
    return window.localStorage.getItem(DEV_DETAILS_KEY) === '1';
  } catch {
    return false;
  }
}

export function storeDevEnabled(on: boolean): void {
  try {
    window.localStorage.setItem(DEV_DETAILS_KEY, on ? '1' : '0');
  } catch {
    // Storage may be blocked; the choice holds for this visit only.
  }
}

/// Developer pages: the design's seven groups first, then every other
/// operations page under its own name.
export const DEV_GROUPS: { id: string; labelKey: MessageKey; nav: string }[] = [
  { id: 'health', labelKey: 'product.nav.dev.health', nav: 'health' },
  { id: 'traces', labelKey: 'product.nav.dev.traces', nav: 'traces' },
  { id: 'logs', labelKey: 'product.nav.dev.logs', nav: 'logs' },
  { id: 'sessions', labelKey: 'product.nav.dev.sessions', nav: 'sessions' },
  { id: 'stats', labelKey: 'product.nav.dev.stats', nav: 'overview' },
  { id: 'skills', labelKey: 'product.nav.dev.skills', nav: 'skills' },
  { id: 'integrations', labelKey: 'product.nav.dev.integrations', nav: 'integrations' },
  { id: 'api', labelKey: 'product.nav.dev.api', nav: 'openapi' },
];

export const PRODUCT_PANELS = new Set<Panel>(['home', 'library', 'connectors', 'skills', 'agents', 'settings']);

export function isProductPanel(panel: Panel): boolean {
  return PRODUCT_PANELS.has(panel);
}

/// Lightweight Developer Mode UI selection/filter state that survives
/// navigation across Product <-> Developer boundaries and sub-panel switches
/// without mounting any ops queries on Product pages.
export type OpsUiState = {
  setupUrlMode: SetupUrlMode;
  setSetupUrlMode: (mode: SetupUrlMode) => void;
  directInstanceId: string;
  setDirectInstanceId: (id: string) => void;
  memorySessionId: string;
  setMemorySessionId: (id: string) => void;
  selectedWorkflowId: string | null;
  setSelectedWorkflowId: (id: string | null) => void;
  logSeverityFilter: LogSeverityFilter;
  setLogSeverityFilter: (filter: LogSeverityFilter) => void;
  slowOnly: boolean;
  setSlowOnly: Dispatch<SetStateAction<boolean>>;
};

export function useOpsUiState(): OpsUiState {
  const [setupUrlMode, setSetupUrlMode] = useState<SetupUrlMode>('local');
  const [directInstanceId, setDirectInstanceId] = useState<string>('');
  const [memorySessionId, setMemorySessionId] = useState<string>('');
  const [selectedWorkflowId, setSelectedWorkflowId] = useState<string | null>(null);
  const [logSeverityFilter, setLogSeverityFilter] = useState<LogSeverityFilter>('all');
  const [slowOnly, setSlowOnly] = useState(false);

  return useMemo(
    () => ({
      setupUrlMode,
      setSetupUrlMode,
      directInstanceId,
      setDirectInstanceId,
      memorySessionId,
      setMemorySessionId,
      selectedWorkflowId,
      setSelectedWorkflowId,
      logSeverityFilter,
      setLogSeverityFilter,
      slowOnly,
      setSlowOnly,
    }),
    [setupUrlMode, directInstanceId, memorySessionId, selectedWorkflowId, logSeverityFilter, slowOnly],
  );
}

export function useAdminNavigation(t: Translator) {
  // Initialize activePanel first because readPanelFromUrl() self-heals legacy
  // aliases into canonical URL search params that the sub-tab readers consume.
  const [activePanel, setActivePanel] = useState<Panel>(() => readPanelFromUrl());
  // Remounts Settings from the sidebar, so a click leaves the report view it may show.
  const [settingsVisit, setSettingsVisit] = useState(0);
  const [statsRange, setStatsRange] = useState(() => readStatsRangeFromUrl());
  const [openApiSource, setOpenApiSource] = useState<OpenApiSource>(() => readOpenApiSourceFromUrl());
  const [selectedTraceId, setSelectedTraceId] = useState<string | null>(() =>
    activePanel === 'traces' ? readTraceIdFromUrl() : null,
  );
  const [discoverTab, setDiscoverTab] = useState<DiscoverTab>(() => {
    const tab = readDiscoverTabFromUrl();
    return tab === 'skills' || tab === 'marketplace' || tab === 'integrations' ? tab : 'skills';
  });
  const [overviewTab, setOverviewTab] = useState<OverviewTab>(() => {
    const tab = readOverviewTabFromUrl();
    return tab === 'stats' || tab === 'traffic' ? tab : 'stats';
  });
  const [tracesTab, setTracesTab] = useState<TracesTab>(() => {
    const tab = readTracesTabFromUrl();
    return tab === 'calls' ? 'calls' : 'traces';
  });
  const [sessionsTab, setSessionsTab] = useState<SessionsTab>(() => readSessionsTabFromUrl());
  const [reliabilityTab, setReliabilityTab] = useState<ReliabilityTab>(() => readReliabilityTabFromUrl());

  const [devEnabled, setDevEnabled] = useState(() => readDevEnabled());
  // Collapsed by default; open when the page itself is a developer page.
  const [devOpen, setDevOpen] = useState(() => !isProductPanel(activePanel));

  const changeDevEnabled = useCallback((on: boolean) => {
    storeDevEnabled(on);
    setDevEnabled(on);
    setDevOpen(on);
  }, []);

  const pushAdminUrl = useCallback((panel: Panel, opts?: PushAdminUrlOptions) => {
    const target = canonicalAdminPanelTarget(panel, {
      discoverTab: opts?.discoverTab ?? undefined,
      overviewTab: opts?.overviewTab ?? undefined,
      tracesTab: opts?.tracesTab ?? undefined,
      sessionsTab: opts?.sessionsTab ?? undefined,
      reliabilityTab: opts?.reliabilityTab ?? undefined,
    });
    const targetPanel = target.panel;
    const targetDiscoverTab = target.extra.discoverTab;
    const targetOverviewTab = target.extra.overviewTab;
    const targetTracesTab = target.extra.tracesTab;
    const targetSessionsTab = target.extra.sessionsTab;
    const targetReliabilityTab = target.extra.reliabilityTab;
    const u = new URL(window.location.href);
    u.searchParams.set('panel', targetPanel);
    u.searchParams.delete('range');
    u.searchParams.delete('trace');
    u.searchParams.delete('spec');
    u.searchParams.delete('docs');
    u.searchParams.delete('label');
    u.searchParams.delete('discoverTab');
    u.searchParams.delete('overviewTab');
    u.searchParams.delete('tracesTab');
    u.searchParams.delete('sessionsTab');
    u.searchParams.delete('reliabilityTab');
    if (targetPanel === 'overview') {
      const r = opts?.range;
      if (r && STATS_RANGE_IDS.has(r)) {
        u.searchParams.set('range', r);
      }
    }
    if (targetPanel === 'traces') {
      if (opts?.traceId) u.searchParams.set('trace', opts.traceId);
      if (targetTracesTab) u.searchParams.set('tracesTab', targetTracesTab);
    }
    if (targetPanel === 'openapi' && opts?.openApiSource && opts.openApiSource.kind === 'instance') {
      u.searchParams.set('spec', opts.openApiSource.specUrl);
      u.searchParams.set('docs', opts.openApiSource.docsUrl);
      u.searchParams.set('label', opts.openApiSource.label);
    }
    if (targetPanel === 'discover' && targetDiscoverTab) {
      u.searchParams.set('discoverTab', targetDiscoverTab);
    }
    if (targetPanel === 'overview' && targetOverviewTab) {
      u.searchParams.set('overviewTab', targetOverviewTab);
    }
    if (targetPanel === 'sessions' && targetSessionsTab) {
      u.searchParams.set('sessionsTab', targetSessionsTab);
    }
    if (targetPanel === 'reliability' && targetReliabilityTab) {
      u.searchParams.set('reliabilityTab', targetReliabilityTab);
    }
    const next = `${u.pathname}${u.search}`;
    const cur = `${window.location.pathname}${window.location.search}`;
    if (next === cur) {
      return;
    }
    if (opts?.replace) {
      window.history.replaceState({ panel }, '', next);
    } else {
      window.history.pushState({ panel }, '', next);
    }
  }, []);

  const goToPanel = useCallback(
    (panel: Panel, opts?: NavigateOptions) => {
      const target = canonicalAdminPanelTarget(panel, {
        discoverTab: opts?.discoverTab,
        overviewTab: opts?.overviewTab,
        tracesTab: opts?.tracesTab,
        sessionsTab: opts?.sessionsTab,
        reliabilityTab: opts?.reliabilityTab,
      });
      const targetPanel = target.panel;
      const targetDiscoverTab = target.extra.discoverTab;
      const targetOverviewTab = target.extra.overviewTab;
      const targetTracesTab = target.extra.tracesTab;
      const targetSessionsTab = target.extra.sessionsTab;
      const targetReliabilityTab = target.extra.reliabilityTab;
      let effectiveRange = statsRange;
      if (opts?.range && STATS_RANGE_IDS.has(opts.range)) {
        effectiveRange = opts.range;
        setStatsRange(opts.range);
      }
      if (targetPanel === 'openapi') {
        setOpenApiSource(opts?.openApiSource ?? gatewayOpenApiSource());
      }
      setActivePanel(targetPanel);
      if (targetDiscoverTab === 'skills' || targetDiscoverTab === 'marketplace' || targetDiscoverTab === 'integrations') {
        setDiscoverTab(targetDiscoverTab);
      }
      if (targetOverviewTab === 'stats' || targetOverviewTab === 'traffic') {
        setOverviewTab(targetOverviewTab);
      }
      if (targetTracesTab === 'traces' || targetTracesTab === 'calls') {
        setTracesTab(targetTracesTab);
      }
      if (targetSessionsTab === 'sessions' || targetSessionsTab === 'memory') {
        setSessionsTab(targetSessionsTab);
      }
      if (targetReliabilityTab === 'status' || targetReliabilityTab === 'policy') {
        setReliabilityTab(targetReliabilityTab);
      }
      pushAdminUrl(targetPanel, {
        traceId: opts?.traceId,
        range: targetPanel === 'overview' && (targetOverviewTab ?? overviewTab) === 'stats' ? effectiveRange : null,
        openApiSource: targetPanel === 'openapi' ? (opts?.openApiSource ?? gatewayOpenApiSource()) : null,
        replace: opts?.replace,
        discoverTab: targetDiscoverTab ?? null,
        overviewTab: targetOverviewTab ?? null,
        tracesTab: targetTracesTab ?? null,
        sessionsTab: targetSessionsTab ?? null,
        reliabilityTab: targetReliabilityTab ?? null,
      });
      if (opts?.traceId) {
        setSelectedTraceId(opts.traceId);
      } else if (targetPanel === 'traces') {
        setSelectedTraceId(null);
      }
    },
    [pushAdminUrl, statsRange, overviewTab],
  );

  useEffect(() => {
    const onPop = () => {
      const panel = readPanelFromUrl();
      setActivePanel(panel);
      setStatsRange(readStatsRangeFromUrl());
      setOpenApiSource(readOpenApiSourceFromUrl());
      const tid = readTraceIdFromUrl();
      if (panel === 'traces') {
        setSelectedTraceId(tid);
      }
      // Restore sub-tab states from URL
      const dt = readDiscoverTabFromUrl();
      if (dt === 'skills' || dt === 'marketplace' || dt === 'integrations') {
        setDiscoverTab(dt);
      }
      const ot = readOverviewTabFromUrl();
      if (ot === 'stats' || ot === 'traffic') {
        setOverviewTab(ot);
      }
      const tt = readTracesTabFromUrl();
      if (tt === 'traces' || tt === 'calls') {
        setTracesTab(tt);
      }
      setSessionsTab(readSessionsTabFromUrl());
      setReliabilityTab(readReliabilityTabFromUrl());
    };
    window.addEventListener('popstate', onPop);
    return () => window.removeEventListener('popstate', onPop);
  }, []);

  const devLinks = useMemo<DevLink[]>(() => {
    const byId = new Map(NAVIGATION.map((entry) => [entry.id, entry]));
    const link = (id: string, label: string, entry: (typeof NAVIGATION)[number]): DevLink => ({
      id,
      label,
      // Skill index and integrations are tabs of one panel.
      active: entry.panel === activePanel && (!entry.discoverTab || entry.discoverTab === discoverTab),
      onSelect: () => goToPanel(entry.panel, {
        discoverTab: entry.discoverTab,
        overviewTab: entry.overviewTab,
        tracesTab: entry.tracesTab,
        sessionsTab: entry.sessionsTab,
        reliabilityTab: entry.reliabilityTab,
        range: entry.panel === 'overview' ? statsRange : undefined,
      }),
    });
    const groups = DEV_GROUPS.flatMap((group) => {
      const entry = byId.get(group.nav);
      return entry ? [link(group.id, t(group.labelKey), entry)] : [];
    });
    const grouped = new Set(groups.map((group) => byId.get(DEV_GROUPS.find((g) => g.id === group.id)!.nav)!.panel));
    const rest = NAVIGATION.filter((entry) => !grouped.has(entry.panel)).map((entry) => link(entry.id, t(entry.labelKey), entry));
    return [...groups, ...rest];
  }, [activePanel, discoverTab, goToPanel, statsRange, t]);

  const navigateSidebar = useCallback((panel: Panel) => {
    if (panel === 'settings') {
      setSettingsVisit((visit) => visit + 1);
    }
    goToPanel(panel);
  }, [goToPanel]);

  return {
    activePanel,
    settingsVisit,
    statsRange,
    setStatsRange,
    openApiSource,
    selectedTraceId,
    discoverTab,
    setDiscoverTab,
    overviewTab,
    tracesTab,
    sessionsTab,
    reliabilityTab,
    devEnabled,
    devOpen,
    setDevOpen,
    changeDevEnabled,
    devLinks,
    pushAdminUrl,
    goToPanel,
    navigateSidebar,
  };
}
