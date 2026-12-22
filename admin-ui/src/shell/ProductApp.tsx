import { useEffect, useMemo, useState } from 'react';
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
import { useImportTargets } from '../features/product/api';
import { InstallerContext, RestartConfirmation, UpgradeBanner, useConnectorInstaller } from '../features/product/ConnectorUpdates';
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
  const installer = useConnectorInstaller();
  const [focusUpdates, setFocusUpdates] = useState(false);
  useEffect(() => {
    if (activePanel !== 'connectors') setFocusUpdates(false);
  }, [activePanel]);
  const targets = useImportTargets(localPage && connectedRows.length > 0 && health?.service?.cloud_enabled !== false);
  const liveTargets = connectedRows.length && !targets.isError ? targets.data?.instances : undefined;
  const needsUpgrade = liveTargets?.some((row) => row.unsupported_reason === 'adapter_upgrade_required');
  const connectorsQuery = useConnectorsQuery(activePanel === 'home' || activePanel === 'connectors' || needsUpgrade === true);
  const agentsQuery = useAgentsQuery(activePanel === 'home' || activePanel === 'agents');
  const allTimeStatsQuery = useStatsQuery(activePanel === 'home', 'all');

  const connectorList = useMemo(() => {
    const live = liveTargets?.map((target) => ({
      ...target,
      registered_at_unix: connectedRows.find((row) => row.instance_id === target.instance_id)?.registered_at_unix,
    }));
    return connectorViews(connectorsQuery.data, live ?? connectedRows);
  }, [connectorsQuery.data, liveTargets, connectedRows]);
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
    <InstallerContext.Provider value={installer}>
      <RestartConfirmation installer={installer} t={t} />
      <TelemetryBanner t={t} local={localPage} />
      <PendingImportBanner
        t={t}
        local={localPage}
        cloudEnabled={cloudEnabled}
        cloudQueriesEnabled={cloudQueriesEnabled}
        onNavigate={onNavigate}
      />
      {activePanel !== 'connectors' && connectorList.filter((view) => view.upgradeRequired || view.restartRequired)
        .map((view) => <UpgradeBanner key={view.dccType} view={view} local={localPage} t={t} />)}
      <PanelBoundary key={activePanel} message={(message) => t('common.status.panelError', { message })}>
        {activePanel === 'home' && (
          <HomePanel focusUpdates={focusUpdates} t={t} data={homeData} onNavigate={onNavigate} onRecheck={onRecheckWorkers} />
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
        {activePanel === 'connectors' && <ConnectorsPanel t={t} local={localPage} views={connectorList}
          onUpdates={() => { setFocusUpdates(true); onNavigate('home'); }} />}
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
    </InstallerContext.Provider>
  );
}
