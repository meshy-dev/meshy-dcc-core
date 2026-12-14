import { useMemo } from 'react';
import type { HealthPayload, InstanceRow, Panel, Translator } from '../admin-types';
import { PanelBoundary } from '../components/PanelBoundary';
import {
  AgentsPanel,
  ConnectorsPanel,
  HomePanel,
  LibraryPanel,
  PendingImportBanner,
  SettingsPanel,
  SkillsPanel,
  TelemetryBanner,
  agentEntries,
  connectorViews,
  startProgress,
  useAgentsQuery,
  useConnectorsQuery,
} from '../features/product';
import { useStatsQuery } from '../hooks/queries';
import type { SupportedLocale } from '../i18n';
import type { ThemeMode } from '../theme';

export type ProductAppProps = {
  activePanel: Panel;
  settingsVisit: number;
  health: HealthPayload | undefined;
  reachable: boolean;
  localPage: boolean;
  gatewayAddress: string;
  connectedRows: InstanceRow[];
  locale: SupportedLocale;
  themeMode: ThemeMode;
  devEnabled: boolean;
  onLocale: (locale: SupportedLocale) => void;
  onTheme: (mode: ThemeMode) => void;
  onDev: (on: boolean) => void;
  onNavigate: (panel: Panel) => void;
  onOpenDebug: () => void;
  onRecheckWorkers: () => void;
  t: Translator;
};

export function ProductApp({
  activePanel,
  settingsVisit,
  health,
  reachable,
  localPage,
  gatewayAddress,
  connectedRows,
  locale,
  themeMode,
  devEnabled,
  onLocale,
  onTheme,
  onDev,
  onNavigate,
  onOpenDebug,
  onRecheckWorkers,
  t,
}: ProductAppProps) {
  const connectorsQuery = useConnectorsQuery(activePanel === 'home' || activePanel === 'connectors');
  const agentsQuery = useAgentsQuery(activePanel === 'home' || activePanel === 'agents');
  const allTimeStatsQuery = useStatsQuery(activePanel === 'home', 'all');

  const connectorList = useMemo(() => connectorViews(connectorsQuery.data), [connectorsQuery.data]);
  const agentList = useMemo(() => agentEntries(agentsQuery.data), [agentsQuery.data]);
  const homeData = useMemo(() => ({
    health,
    reachable,
    local: localPage,
    address: gatewayAddress,
    instances: connectedRows,
    connectors: connectorList,
    agents: agentList,
    progress: startProgress({
      connectors: connectorList,
      agents: agentList,
      successfulCalls: allTimeStatsQuery.data?.successful_calls ?? 0,
    }),
    progressKnown: !connectorsQuery.isPending && !agentsQuery.isPending && !allTimeStatsQuery.isPending,
  }), [
    health,
    reachable,
    localPage,
    gatewayAddress,
    connectedRows,
    connectorList,
    agentList,
    allTimeStatsQuery.data,
    allTimeStatsQuery.isPending,
    connectorsQuery.isPending,
    agentsQuery.isPending,
  ]);

  const cloudKnown = health !== undefined;
  const cloudEnabled = health?.service?.cloud_enabled ?? true;
  const cloudQueriesEnabled = cloudKnown && cloudEnabled;

  return (
    <>
      <TelemetryBanner t={t} local={localPage} />
      <PendingImportBanner
        t={t}
        local={localPage}
        cloudEnabled={cloudEnabled}
        cloudQueriesEnabled={cloudQueriesEnabled}
        onNavigate={onNavigate}
      />
      <PanelBoundary key={activePanel} message={(message) => t('common.status.panelError', { message })}>
        {activePanel === 'home' && (
          <HomePanel t={t} data={homeData} onNavigate={onNavigate} onRecheck={onRecheckWorkers} />
        )}
        {activePanel === 'library' && (
          <LibraryPanel
            t={t}
            local={localPage}
            cloudEnabled={cloudEnabled}
            cloudQueriesEnabled={cloudQueriesEnabled}
            onNavigate={onNavigate}
          />
        )}
        {activePanel === 'connectors' && <ConnectorsPanel t={t} local={localPage} />}
        {activePanel === 'skills' && <SkillsPanel t={t} local={localPage} rows={connectedRows} />}
        {activePanel === 'agents' && <AgentsPanel t={t} local={localPage} />}
        {activePanel === 'settings' && (
          <SettingsPanel
            key={settingsVisit}
            t={t}
            health={health}
            reachable={reachable}
            local={localPage}
            address={gatewayAddress}
            locale={locale}
            onLocale={onLocale}
            theme={themeMode}
            onTheme={onTheme}
            devEnabled={devEnabled}
            onDev={onDev}
            onDebug={onOpenDebug}
          />
        )}
      </PanelBoundary>
    </>
  );
}
