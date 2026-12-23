import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  ProductSidebar,
  connectedInstances,
  isLocalPage,
} from './features/product';
import { useConnectorInstaller } from './features/product/ConnectorUpdates';
import { useHealthQuery, useWorkersQuery } from './hooks/queries';
import { createTranslator, detectBrowserLocale, type SupportedLocale } from './i18n';
import { readLocaleOverride, storeLocaleOverride } from './locale';
import { DeveloperOpsShell } from './shell/DeveloperOpsShell';
import { isProductPanel, useAdminNavigation, useOpsUiState } from './shell/navigation';
import { ProductApp } from './shell/ProductApp';
import { applyTheme, readThemeMode, resolveTheme, storeThemeMode, type ThemeMode } from './theme';

function App() {
  const [localeOverride, setLocaleOverride] = useState<SupportedLocale | null>(() => readLocaleOverride());
  const [themeMode, setThemeMode] = useState<ThemeMode>(() => readThemeMode());
  const localeDetection = useMemo(() => detectBrowserLocale(localeOverride), [localeOverride]);
  const t = useMemo(() => createTranslator(localeDetection.locale), [localeDetection.locale]);

  const nav = useAdminNavigation(t);
  const opsUi = useOpsUiState();
  // A connector install can finish while a developer panel is open.
  const installer = useConnectorInstaller();

  // The sidebar shows service status and open apps on every page.
  const healthQuery = useHealthQuery(true);
  const workersQuery = useWorkersQuery(true);
  const localPage = useMemo(() => isLocalPage(), []);
  const gatewayAddress = window.location.host;
  const connectedRows = useMemo(() => connectedInstances(workersQuery.data?.workers), [workersQuery.data]);

  const changeLocale = useCallback((locale: SupportedLocale) => {
    storeLocaleOverride(locale);
    setLocaleOverride(locale);
  }, []);

  const changeTheme = useCallback((mode: ThemeMode) => {
    storeThemeMode(mode);
    setThemeMode(mode);
  }, []);

  useEffect(() => {
    applyTheme(resolveTheme(themeMode));
    if (themeMode !== 'system' || typeof window.matchMedia !== 'function') {
      return;
    }
    const media = window.matchMedia('(prefers-color-scheme: dark)');
    const onChange = () => applyTheme(resolveTheme('system'));
    media.addEventListener('change', onChange);
    return () => media.removeEventListener('change', onChange);
  }, [themeMode]);

  useEffect(() => {
    document.documentElement.lang = localeDetection.locale;
    document.documentElement.dataset.adminLocale = localeDetection.locale;
    document.documentElement.dataset.adminLocaleSource = localeDetection.source;
    if (localeDetection.matchedTag) {
      document.documentElement.dataset.adminLocaleMatchedTag = localeDetection.matchedTag;
    } else {
      delete document.documentElement.dataset.adminLocaleMatchedTag;
    }
  }, [localeDetection]);

  const openDebug = useCallback(() => {
    nav.changeDevEnabled(true);
    nav.goToPanel('debug');
  }, [nav.changeDevEnabled, nav.goToPanel]);

  const onProduct = isProductPanel(nav.activePanel);

  return (
    <div className="app-shell">
      <ProductSidebar
        t={t}
        panel={nav.activePanel}
        onNavigate={nav.navigateSidebar}
        reachable={!healthQuery.isError}
        local={localPage}
        version={healthQuery.data?.version}
        instances={connectedRows}
        devEnabled={nav.devEnabled}
        devOpen={nav.devOpen}
        onToggleDev={() => nav.setDevOpen((open) => !open)}
        devLinks={nav.devLinks}
      />
      <main className={onProduct ? 'main-stage pd-stage' : 'main-stage'}>
        {onProduct ? (
          <ProductApp
            installer={installer}
            activePanel={nav.activePanel}
            settingsVisit={nav.settingsVisit}
            health={healthQuery.data}
            reachable={!healthQuery.isError}
            localPage={localPage}
            gatewayAddress={gatewayAddress}
            connectedRows={connectedRows}
            locale={localeDetection.locale}
            themeMode={themeMode}
            devEnabled={nav.devEnabled}
            onLocale={changeLocale}
            onTheme={changeTheme}
            onDev={nav.changeDevEnabled}
            onNavigate={(panel) => nav.goToPanel(panel)}
            onOpenDebug={openDebug}
            onRecheckWorkers={() => void workersQuery.refetch()}
            t={t}
          />
        ) : (
          <DeveloperOpsShell
            activePanel={nav.activePanel}
            localPage={localPage}
            locale={localeDetection.locale}
            statsRange={nav.statsRange}
            onStatsRangeChange={nav.setStatsRange}
            openApiSource={nav.openApiSource}
            selectedTraceId={nav.selectedTraceId}
            discoverTab={nav.discoverTab}
            onDiscoverTabChange={nav.setDiscoverTab}
            overviewTab={nav.overviewTab}
            tracesTab={nav.tracesTab}
            sessionsTab={nav.sessionsTab}
            reliabilityTab={nav.reliabilityTab}
            opsUi={opsUi}
            healthQuery={healthQuery}
            workersQuery={workersQuery}
            onPushAdminUrl={nav.pushAdminUrl}
            onGoToPanel={nav.goToPanel}
            t={t}
          />
        )}
      </main>
    </div>
  );
}

export default App;
