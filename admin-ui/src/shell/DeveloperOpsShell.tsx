import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  CRITICAL_LATENCY_MS,
  SLOW_LATENCY_MS,
  type HealthPayload,
  type InstanceRow,
  type InstanceSummary,
  type NavigateOptions,
  type OpenApiSource,
  type Panel,
  type TraceDetailPayload,
  type Translator,
} from '../admin-types';
import {
  apiJson,
  downloadJsonText,
  flattenOpenApiOperations,
  formatDurationMs,
  isProblemActivity,
  isSlowLatency,
  issueReportFilename,
  issueReportJsonText,
  openApiSpecFilename,
  statusClass,
  totalTraceTokens,
  traceLatency,
} from '../admin-ui-core';
import { LogsPanel } from '../components/LogsPanel';
import { PanelBoundary } from '../components/PanelBoundary';
import { PanelSearchBar } from '../components/PanelSearchBar';
import { ActivityPanel } from '../features/activity';
import { MemoryPanel } from '../features/agent-memory/MemoryPanel';
import { AnalyticsPanel } from '../features/analytics/AnalyticsPanel';
import { DebugPanel } from '../features/debug';
import { DiscoverPanel, type DiscoverTab } from '../features/discover';
import { ExperimentsPanel } from '../features/experiments';
import { GovernancePanel } from '../features/governance';
import { HealthPanel } from '../features/health';
import { InstancesPanel, type InstanceUpdateNotice } from '../features/instances';
import { OpenApiPanel } from '../features/openapi';
import { OverviewPanel, type OverviewTab } from '../features/overview';
import { ReliabilityPanel } from '../features/reliability';
import { SessionsPanel } from '../features/sessions';
import { TasksPanel } from '../features/tasks';
import { ToolsPanel } from '../features/tools';
import { TracesPanel } from '../features/traces';
import { WorkflowsPanel } from '../features/workflows';
import {
  useActivityQuery,
  useCallsQuery,
  useGovernanceQuery,
  useInstanceServerUpdate,
  useLogsQuery,
  useOpenApiSpecQuery,
  useStatsQuery,
  useTasksQuery,
  useToolsQuery,
  useTraceDetailQuery,
  useTracesQuery,
  useTrafficQuery,
  useWorkflowsQuery,
} from '../hooks/queries';
import type { SupportedLocale } from '../i18n';
import { filterLogs, isProblemLog, normalizeLogRow, summarizeLogSeverity } from '../logs';
import type { ReliabilityTab, SessionsTab } from '../navigation';
import type { OpsUiState, PushAdminUrlOptions, TracesTab } from './navigation';
import {
  buildDebugSignals,
  buildFailureSignals,
  buildGovernanceSummary,
  buildSlowLatencyDetail,
  buildStatsSummary,
  buildTokenPressure,
  buildTraceSummary,
  buildWorkflowSummary,
  filterActivityEvents,
  filterCallRows,
  filterInstanceRows,
  filterNamedEntries,
  filterOpenApiOperations,
  filterTaskRows,
  filterTokenBreakdowns,
  filterToolRows,
  filterTraceRows,
  filterTrafficFrames,
  filterWorkflowRows,
  formatInstanceUpdateMessage,
  instanceUpdateTone,
} from './opsDerived';
import { SetupPanelSection } from './SetupPanelSection';

type QueryMeta = { dataUpdatedAt: number; error: Error | null; isLoading: boolean };

export type SharedHealthQuery = QueryMeta & {
  data: HealthPayload | undefined;
  refetch: () => unknown;
};

export type SharedWorkersQuery = QueryMeta & {
  data: { workers: InstanceRow[]; summary: InstanceSummary } | undefined;
  refetch: () => unknown;
};

export type DeveloperOpsShellProps = {
  activePanel: Panel;
  localPage: boolean;
  locale: SupportedLocale;
  statsRange: string;
  onStatsRangeChange: (range: string) => void;
  openApiSource: OpenApiSource;
  selectedTraceId: string | null;
  discoverTab: DiscoverTab;
  onDiscoverTabChange: (tab: DiscoverTab) => void;
  overviewTab: OverviewTab;
  tracesTab: TracesTab;
  sessionsTab: SessionsTab;
  reliabilityTab: ReliabilityTab;
  opsUi: OpsUiState;
  healthQuery: SharedHealthQuery;
  workersQuery: SharedWorkersQuery;
  onPushAdminUrl: (panel: Panel, opts?: PushAdminUrlOptions) => void;
  onGoToPanel: (panel: Panel, opts?: NavigateOptions) => void;
  t: Translator;
};

const PANELS_WITHOUT_TOP_SEARCH: ReadonlySet<Panel> = new Set([
  'setup',
  'health',
  'debug',
  'sessions',
  'experiments',
  'reliability',
  'analytics',
  'discover',
]);

export function DeveloperOpsShell({
  activePanel,
  localPage,
  locale,
  statsRange,
  onStatsRangeChange,
  openApiSource,
  selectedTraceId,
  discoverTab,
  onDiscoverTabChange,
  overviewTab,
  tracesTab,
  sessionsTab,
  reliabilityTab,
  opsUi,
  healthQuery,
  workersQuery,
  onPushAdminUrl,
  onGoToPanel,
  t,
}: DeveloperOpsShellProps) {
  const {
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
  } = opsUi;
  /// Filtered counts from the SkillsPanel for the cross-panel search-meta line.
  const [skillCounts, setSkillCounts] = useState({ skills: 0, paths: 0 });
  const [trafficDetail, setTrafficDetail] = useState<string>('Select a traffic frame row for detail.');
  const [callDetail, setCallDetail] = useState<string>('Select a call row for trace detail.');
  const [copiedNotice, setCopiedNotice] = useState<string>('');
  const [listSearch, setListSearch] = useState('');
  const [instanceUpdateNotices, setInstanceUpdateNotices] = useState<Record<string, InstanceUpdateNotice>>({});
  const [pendingInstanceUpdateId, setPendingInstanceUpdateId] = useState<string | null>(null);

  // SkillsPanel / MarketplacePanel / IntegrationsPanel manage their own data;
  // we keep lightweight status state for them here.
  const [skillPathsUpdatedAt, setSkillPathsUpdatedAt] = useState('');
  const [skillPathsError, setSkillPathsError] = useState<string | undefined>();
  const [highlightSkillName, setHighlightSkillName] = useState<string | null>(null);
  const [marketplaceCounts, setMarketplaceCounts] = useState({ total: 0, installed: 0 });
  const [marketplaceUpdatedAt, setMarketplaceUpdatedAt] = useState('');
  const [marketplaceError, setMarketplaceError] = useState<string | undefined>();
  const [integrationsCounts, setIntegrationsCounts] = useState({ total: 0, active: 0 });
  const [integrationsUpdatedAt, setIntegrationsUpdatedAt] = useState('');
  const [integrationsError, setIntegrationsError] = useState<string | undefined>();

  // ── developer ops queries (mounted only while a Developer Mode panel is active) ──
  const isActive = useCallback((...panels: Panel[]) => panels.includes(activePanel), [activePanel]);

  const activityQuery = useActivityQuery(isActive('activity', 'debug'));
  const toolsQuery = useToolsQuery(isActive('tools', 'debug'));
  const callsQuery = useCallsQuery(isActive('traces', 'debug', 'overview'));
  const tracesQuery = useTracesQuery(isActive('traces', 'debug', 'overview'));
  const trafficQuery = useTrafficQuery(isActive('overview', 'debug'));
  const tasksQuery = useTasksQuery(isActive('tasks', 'debug'));
  const workflowsQuery = useWorkflowsQuery(isActive('workflows', 'debug'));
  const statsQuery = useStatsQuery(isActive('overview', 'debug'), statsRange);
  const governanceQuery = useGovernanceQuery(
    isActive('debug') || (activePanel === 'reliability' && reliabilityTab === 'policy'),
  );
  const logsQuery = useLogsQuery(isActive('logs', 'debug'));
  const openApiQuery = useOpenApiSpecQuery(openApiSource.specUrl, isActive('openapi'));
  const traceDetailQuery = useTraceDetailQuery(selectedTraceId);
  const instanceUpdateMutation = useInstanceServerUpdate();

  const health = healthQuery.data ?? null;
  const activity = activityQuery.data ?? [];
  const tools = toolsQuery.data ?? [];
  const workflows = workflowsQuery.data ?? [];
  const tasks = tasksQuery.data ?? [];
  const calls = callsQuery.data ?? [];
  const traces = tracesQuery.data ?? [];
  const traffic = trafficQuery.data ?? null;
  const stats = statsQuery.data ?? null;
  const governance = governanceQuery.data ?? null;
  const logs = useMemo(() => (logsQuery.data?.logs ?? []).map(normalizeLogRow), [logsQuery.data]);
  const instanceRows = workersQuery.data?.workers ?? [];
  const instanceSummary: InstanceSummary = workersQuery.data?.summary ?? { live: 0, stale: 0, unhealthy: 0 };
  const openApiSpec = openApiQuery.data?.spec ?? null;
  const openApiRaw = openApiQuery.data?.raw ?? '';

  const traceDetail = useMemo(() => {
    if (!selectedTraceId) return t('traces.empty.selectTrace');
    if (traceDetailQuery.isLoading) return t('common.status.loading');
    if (traceDetailQuery.error) return t('common.status.errorPrefix', { message: traceDetailQuery.error.message });
    if (traceDetailQuery.data != null) return JSON.stringify(traceDetailQuery.data, null, 2);
    return t('common.status.noData');
  }, [selectedTraceId, traceDetailQuery, t]);

  const traceDetailPayload: TraceDetailPayload | null = useMemo(() => {
    if (!selectedTraceId || traceDetailQuery.error || traceDetailQuery.isLoading) return null;
    return traceDetailQuery.data as TraceDetailPayload | null;
  }, [selectedTraceId, traceDetailQuery]);

  const queryMeta = useCallback((q: QueryMeta): string => {
    if (q.error) return t('common.status.errorPrefix', { message: q.error.message });
    if (q.isLoading) return t('common.status.loading');
    if (q.dataUpdatedAt > 0) {
      return new Date(q.dataUpdatedAt).toLocaleTimeString();
    }
    return t('common.status.waiting');
  }, [t]);

  const updatedAt = useMemo<Record<string, string>>(() => ({
    setup: queryMeta(healthQuery) || queryMeta(workersQuery),
    debug: 'auto-refreshing',
    activity: queryMeta(activityQuery),
    health: queryMeta(healthQuery),
    instances: queryMeta(workersQuery),
    tools: queryMeta(toolsQuery),
    workflows: queryMeta(workflowsQuery),
    experiments: '',
    tasks: queryMeta(tasksQuery),
    openapi: queryMeta(openApiQuery),
    traces: queryMeta(tracesQuery),
    governance: queryMeta(governanceQuery),
    logs: queryMeta(logsQuery),
    analytics: '',
    discover: '',
    overview: '',
    sessions: '',
    reliability: '',
  }), [
    queryMeta,
    healthQuery,
    workersQuery,
    activityQuery,
    toolsQuery,
    callsQuery,
    tracesQuery,
    trafficQuery,
    tasksQuery,
    workflowsQuery,
    statsQuery,
    governanceQuery,
    logsQuery,
    openApiQuery,
  ]);

  const errors = useMemo<Partial<Record<string, string>>>(() => {
    const errs: Partial<Record<string, string>> = {};
    const set = (panel: string, q: QueryMeta) => {
      if (q.error) errs[panel] = q.error.message;
    };
    set('health', healthQuery);
    set('instances', workersQuery);
    set('activity', activityQuery);
    set('tools', toolsQuery);
    set('traces', tracesQuery);
    set('tasks', tasksQuery);
    set('workflows', workflowsQuery);
    set('governance', governanceQuery);
    set('logs', logsQuery);
    set('openapi', openApiQuery);
    if (skillPathsError) errs['skill-paths'] = skillPathsError;
    if (marketplaceError) errs.marketplace = marketplaceError;
    if (integrationsError) errs.integrations = integrationsError;
    return errs;
  }, [
    healthQuery,
    workersQuery,
    activityQuery,
    toolsQuery,
    callsQuery,
    tracesQuery,
    trafficQuery,
    tasksQuery,
    workflowsQuery,
    statsQuery,
    governanceQuery,
    logsQuery,
    openApiQuery,
    skillPathsError,
    marketplaceError,
    integrationsError,
  ]);

  useEffect(() => {
    setListSearch('');
  }, [activePanel]);

  const filteredActivity = useMemo(() => filterActivityEvents(activity, listSearch), [activity, listSearch]);
  const filteredTools = useMemo(() => filterToolRows(tools, listSearch), [tools, listSearch]);
  const openApiOperations = useMemo(() => flattenOpenApiOperations(openApiSpec), [openApiSpec]);
  const filteredOpenApiOperations = useMemo(
    () => filterOpenApiOperations(openApiOperations, listSearch),
    [openApiOperations, listSearch],
  );
  const filteredCalls = useMemo(() => filterCallRows(calls, listSearch, slowOnly), [calls, listSearch, slowOnly]);
  const filteredTraces = useMemo(() => filterTraceRows(traces, listSearch, slowOnly), [traces, listSearch, slowOnly]);
  const trafficFrames = useMemo(() => traffic?.frames ?? [], [traffic]);
  const filteredTrafficFrames = useMemo(
    () => filterTrafficFrames(trafficFrames, listSearch),
    [trafficFrames, listSearch],
  );
  const filteredTasks = useMemo(() => filterTaskRows(tasks, listSearch), [tasks, listSearch]);
  const filteredWorkflows = useMemo(() => filterWorkflowRows(workflows, listSearch), [workflows, listSearch]);
  const filteredInstanceRows = useMemo(() => filterInstanceRows(instanceRows, listSearch), [instanceRows, listSearch]);
  const filteredLogs = useMemo(() => filterLogs(logs, listSearch, logSeverityFilter), [logSeverityFilter, logs, listSearch]);
  const logSeverityCounts = useMemo(() => summarizeLogSeverity(logs), [logs]);

  const failureSignals = useMemo(() => buildFailureSignals(calls, traces), [calls, traces]);
  const slowTraces = useMemo(
    () => [...traces].filter((trace) => trace.total_ms != null).sort((a, b) => traceLatency(b) - traceLatency(a)).slice(0, 8),
    [traces],
  );
  const slowTraceCount = useMemo(
    () => traces.filter((trace) => isSlowLatency(trace.total_ms)).length,
    [traces],
  );
  const tokenHeavyTraces = useMemo(
    () => [...traces]
      .filter((trace) => totalTraceTokens(trace) != null)
      .sort((a, b) => (totalTraceTokens(b) ?? 0) - (totalTraceTokens(a) ?? 0))
      .slice(0, 8),
    [traces],
  );
  const problemActivity = useMemo(() => activity.filter(isProblemActivity).slice(0, 8), [activity]);
  const problemLogs = useMemo(() => logs.filter(isProblemLog).slice(0, 10), [logs]);
  const unhealthyInstanceRows = useMemo(
    () => instanceRows.filter((instance) => instance.stale || !statusClass(instance.status).includes('ok')),
    [instanceRows],
  );

  const filteredTopTools = useMemo(() => filterNamedEntries(stats?.top_tools, listSearch), [stats, listSearch]);
  const filteredTopInstances = useMemo(() => filterNamedEntries(stats?.top_instances, listSearch), [stats, listSearch]);
  const filteredTopAgents = useMemo(() => filterNamedEntries(stats?.top_agents, listSearch), [stats, listSearch]);
  const filteredTopActors = useMemo(() => filterNamedEntries(stats?.top_actors, listSearch), [stats, listSearch]);
  const filteredTopClientPlatforms = useMemo(
    () => filterNamedEntries(stats?.top_client_platforms, listSearch),
    [stats, listSearch],
  );
  const filteredTopSourceIps = useMemo(() => filterNamedEntries(stats?.top_source_ips, listSearch), [stats, listSearch]);
  const filteredTopAppTypes = useMemo(() => filterNamedEntries(stats?.top_app_types, listSearch), [stats, listSearch]);
  const filteredTokenByFormat = useMemo(
    () => filterTokenBreakdowns(stats?.token_usage?.by_response_format, listSearch),
    [stats, listSearch],
  );

  const governanceDecisions = governance?.recent_decisions ?? [];
  const governanceSummary = useMemo(() => buildGovernanceSummary(governance), [governance]);
  const workflowSummary = useMemo(() => buildWorkflowSummary(workflows), [workflows]);
  const traceSummary = useMemo(() => buildTraceSummary(traces, stats), [stats, traces]);
  const statsSummary = useMemo(() => buildStatsSummary(stats, traceSummary), [stats, traceSummary]);
  const tokenPressure = useMemo(() => buildTokenPressure(stats, health, statsSummary), [health, stats, statsSummary]);
  const slowLatencyDetail = useMemo(
    () => buildSlowLatencyDetail(slowTraces, slowTraceCount, t),
    [slowTraceCount, slowTraces, t],
  );

  const debugSignals = useMemo(
    () => buildDebugSignals({
      callsCount: calls.length,
      failureSignals,
      governanceSummary,
      health,
      problemActivity,
      problemLogs,
      slowTraces,
      stats,
      t,
      tokenPressure,
      traceAgentContext: traceSummary.agentContext,
      tracesCount: traces.length,
      unhealthyInstanceRows,
      instanceSummary,
      workflowZeroResults: workflowSummary.zeroResults,
    }),
    [
      calls.length,
      failureSignals,
      governanceSummary,
      health,
      problemActivity,
      problemLogs,
      slowTraces,
      stats,
      t,
      tokenPressure,
      traceSummary.agentContext,
      traces.length,
      unhealthyInstanceRows,
      instanceSummary,
      workflowSummary.zeroResults,
    ],
  );
  const debugIssues = debugSignals.filter((signal) => signal.tone !== 'ok').length;

  const showNotice = useCallback((message: string, durationMs = 1800) => {
    setCopiedNotice(message);
    window.setTimeout(() => setCopiedNotice(''), durationMs);
  }, []);

  const copyText = useCallback(async (text: string, label: string): Promise<boolean> => {
    if (!text) {
      return false;
    }
    try {
      let copied = false;
      if (navigator.clipboard?.writeText) {
        try {
          await navigator.clipboard.writeText(text);
          copied = true;
        } catch {
          copied = false;
        }
      }
      if (!copied) {
        const textarea = document.createElement('textarea');
        textarea.value = text;
        textarea.setAttribute('readonly', 'true');
        textarea.style.position = 'fixed';
        textarea.style.opacity = '0';
        document.body.appendChild(textarea);
        textarea.select();
        copied = document.execCommand('copy');
        document.body.removeChild(textarea);
      }
      if (!copied) {
        throw new Error('Clipboard write was not accepted by the browser.');
      }
      showNotice(t('common.notice.copied', { label }), 1800);
      return true;
    } catch (error) {
      showNotice(t('common.notice.copyFailed', { message: error instanceof Error ? error.message : String(error) }), 2400);
      return false;
    }
  }, [showNotice, t]);

  const updateInstanceServer = useCallback(async (instance: InstanceRow) => {
    setPendingInstanceUpdateId(instance.instance_id);
    setInstanceUpdateNotices((prev) => ({
      ...prev,
      [instance.instance_id]: {
        tone: 'muted',
        message: t('instances.update.status.checking'),
      },
    }));
    try {
      const payload = await instanceUpdateMutation.mutateAsync({
        instanceId: instance.instance_id,
        apply: false,
      });
      setInstanceUpdateNotices((prev) => ({
        ...prev,
        [instance.instance_id]: {
          tone: instanceUpdateTone(payload),
          message: formatInstanceUpdateMessage(payload, t),
          requiresRestart: payload.requires_restart === true || payload.status === 'staged',
        },
      }));
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      const friendlyMessage = /\b404\b/.test(message)
        ? t('instances.update.status.endpointUnavailable')
        : message;
      setInstanceUpdateNotices((prev) => ({
        ...prev,
        [instance.instance_id]: {
          tone: /\b404\b/.test(message) ? 'warn' : 'err',
          message: friendlyMessage || t('instances.update.status.failed'),
        },
      }));
    } finally {
      setPendingInstanceUpdateId((current) => (current === instance.instance_id ? null : current));
    }
  }, [instanceUpdateMutation, t]);

  const copyIssueReport = useCallback(async (requestId: string) => {
    try {
      const text = await issueReportJsonText(requestId);
      await copyText(text, 'issue report JSON');
    } catch (error) {
      showNotice(t('common.notice.issueReportFailed', { message: error instanceof Error ? error.message : String(error) }), 2400);
    }
  }, [copyText, showNotice, t]);

  const downloadIssueReport = useCallback(async (requestId: string) => {
    try {
      const text = await issueReportJsonText(requestId);
      downloadJsonText(issueReportFilename(requestId), text);
      showNotice(t('common.notice.downloadedIssueReport'), 1800);
    } catch (error) {
      showNotice(t('common.notice.issueReportFailed', { message: error instanceof Error ? error.message : String(error) }), 2400);
    }
  }, [showNotice, t]);

  /// On-demand trace detail expand (one-off, not polled — uses apiJson directly).
  const expandTraceDetail = useCallback(async (requestId: string) => {
    try {
      const payload = await apiJson<unknown>(`/traces/${encodeURIComponent(requestId)}`);
      setCallDetail(JSON.stringify(payload, null, 2));
    } catch (error) {
      setCallDetail(t('common.status.errorPrefix', { message: error instanceof Error ? error.message : String(error) }));
    }
  }, [t]);

  const refreshSetup = useCallback(() => {
    healthQuery.refetch();
    workersQuery.refetch();
  }, [healthQuery, workersQuery]);

  const refreshDebug = useCallback(() => {
    healthQuery.refetch();
    workersQuery.refetch();
    activityQuery.refetch();
    callsQuery.refetch();
    tracesQuery.refetch();
    trafficQuery.refetch();
    statsQuery.refetch();
    governanceQuery.refetch();
    logsQuery.refetch();
  }, [healthQuery, workersQuery, activityQuery, callsQuery, tracesQuery, trafficQuery, statsQuery, governanceQuery, logsQuery]);

  const refreshStats = useCallback(() => {
    statsQuery.refetch();
    callsQuery.refetch();
    tracesQuery.refetch();
  }, [statsQuery, callsQuery, tracesQuery]);

  /// Navigate to Discover→Skills tab and highlight a freshly installed skill.
  const handleNavigateToSkills = useCallback(
    (skillName: string) => {
      setHighlightSkillName(skillName);
      onDiscoverTabChange('skills');
      onGoToPanel('discover', { discoverTab: 'skills' });
    },
    [onDiscoverTabChange, onGoToPanel],
  );

  const hasLatencyFilter = activePanel === 'traces';
  const showListSearchMeta = Boolean(listSearch.trim()) || (hasLatencyFilter && slowOnly);
  const latencyThresholdDetail = t('common.detail.slowThreshold', {
    slow: formatDurationMs(SLOW_LATENCY_MS),
    tail: formatDurationMs(CRITICAL_LATENCY_MS),
  });
  const listSearchPlaceholder =
    activePanel === 'overview'
      ? t('search.input.stats')
      : activePanel === 'openapi'
        ? t('search.input.openapi')
        : t('search.input.default');
  const listSearchMeta = showListSearchMeta
    ? [
        activePanel === 'activity' ? `${filteredActivity.length} / ${activity.length}` : '',
        activePanel === 'instances' ? `${filteredInstanceRows.length} / ${instanceRows.length}` : '',
        activePanel === 'tools' ? `${filteredTools.length} / ${tools.length}` : '',
        activePanel === 'workflows' ? `${filteredWorkflows.length} / ${workflows.length}` : '',
        activePanel === 'openapi' ? `${filteredOpenApiOperations.length} / ${openApiOperations.length}` : '',
        activePanel === 'tasks' ? `${filteredTasks.length} / ${tasks.length}` : '',
        activePanel === 'traces' && tracesTab === 'traces' ? `${filteredTraces.length} / ${traces.length}` : '',
        activePanel === 'traces' && tracesTab === 'calls' ? `${filteredCalls.length} / ${calls.length}` : '',
        activePanel === 'discover' && discoverTab === 'skills' ? t('search.meta.skillsPaths', { skills: skillCounts.skills, paths: skillCounts.paths }) : '',
        activePanel === 'discover' && discoverTab === 'marketplace' ? t('search.meta.marketplace', { total: marketplaceCounts.total }) : '',
        activePanel === 'discover' && discoverTab === 'integrations' ? t('integrations.detail.count', { count: integrationsCounts.total }) : '',
        activePanel === 'overview' && overviewTab === 'stats' ? t('search.meta.statsCharts', {
          apps: filteredTopAppTypes.length,
          tools: filteredTopTools.length,
          instances: filteredTopInstances.length,
          agents: filteredTopAgents.length,
          actors: filteredTopActors.length,
          platforms: filteredTopClientPlatforms.length,
          sources: filteredTopSourceIps.length,
          formats: filteredTokenByFormat.length,
        }) : '',
        activePanel === 'overview' && overviewTab === 'traffic' ? `${filteredTrafficFrames.length} / ${trafficFrames.length}` : '',
        activePanel === 'logs' ? `${filteredLogs.length} / ${logs.length}` : '',
      ].filter(Boolean).join(' ')
    : '';

  return (
    <PanelBoundary key={activePanel} message={(message) => t('common.status.panelError', { message })}>
      {!PANELS_WITHOUT_TOP_SEARCH.has(activePanel) && (
        <PanelSearchBar
          panel={activePanel}
          discoverTab={discoverTab}
          placeholder={listSearchPlaceholder}
          value={listSearch}
          ariaLabel={t('search.input.ariaLabel')}
          meta={listSearchMeta}
          showLatencyFilter={hasLatencyFilter}
          slowOnly={slowOnly}
          slowLabel={t('common.filter.slowOnly')}
          allLabel={t('common.filter.allLatency')}
          latencyTitle={latencyThresholdDetail}
          onChange={setListSearch}
          onToggleLatency={() => setSlowOnly((value) => !value)}
        />
      )}

      {activePanel === 'setup' && (
        <SetupPanelSection
          health={health}
          instanceRows={instanceRows}
          instanceSummary={instanceSummary}
          setupUrlMode={setupUrlMode}
          onSetupUrlModeChange={setSetupUrlMode}
          directInstanceId={directInstanceId}
          onDirectInstanceIdChange={setDirectInstanceId}
          updatedAt={updatedAt.setup}
          error={errors.setup}
          copiedNotice={copiedNotice}
          onCopy={copyText}
          onNotice={showNotice}
          onGoToPanel={onGoToPanel}
          onRefresh={refreshSetup}
          t={t}
        />
      )}

      {activePanel === 'debug' && (
        <DebugPanel
          updatedAt={updatedAt.debug}
          error={errors.debug}
          debugIssues={debugIssues}
          health={health}
          unhealthyInstanceRows={unhealthyInstanceRows}
          instanceSummary={instanceSummary}
          stats={stats}
          tokenPressure={tokenPressure}
          slowLatencyDetail={slowLatencyDetail}
          debugSignals={debugSignals}
          tokenHeavyTraces={tokenHeavyTraces}
          failureSignals={failureSignals}
          slowTraces={slowTraces}
          instanceRows={instanceRows}
          problemLogs={problemLogs}
          problemActivity={problemActivity}
          onGoToPanel={onGoToPanel}
          onRefresh={refreshDebug}
          t={t}
        />
      )}

      {activePanel === 'activity' && (
        <ActivityPanel
          updatedAt={updatedAt.activity}
          error={errors.activity}
          activity={activity}
          filteredActivity={filteredActivity}
          onGoToPanel={onGoToPanel}
          onRefresh={() => activityQuery.refetch()}
          t={t}
        />
      )}

      {activePanel === 'health' && (
        <HealthPanel
          updatedAt={updatedAt.health}
          error={errors.health}
          health={health}
          onRefresh={() => healthQuery.refetch()}
          t={t}
        />
      )}

      {activePanel === 'instances' && (
        <InstancesPanel
          updatedAt={updatedAt.instances}
          error={errors.instances}
          instanceRows={instanceRows}
          filteredInstanceRows={filteredInstanceRows}
          instanceSummary={instanceSummary}
          instanceUpdateNotices={instanceUpdateNotices}
          pendingInstanceUpdateId={pendingInstanceUpdateId}
          onUpdateInstance={(instance) => void updateInstanceServer(instance)}
          onCopy={copyText}
          onRefresh={() => workersQuery.refetch()}
          t={t}
        />
      )}

      {activePanel === 'tools' && (
        <ToolsPanel
          updatedAt={updatedAt.tools}
          error={errors.tools}
          tools={tools}
          filteredTools={filteredTools}
          onRefresh={() => toolsQuery.refetch()}
          t={t}
        />
      )}

      {activePanel === 'openapi' && (
        <OpenApiPanel
          source={openApiSource}
          spec={openApiSpec}
          raw={openApiRaw}
          operations={filteredOpenApiOperations}
          notice={copiedNotice}
          updatedAt={updatedAt.openapi}
          error={errors.openapi}
          onCopy={(text, label) => void copyText(text, label)}
          onDownload={() => {
            downloadJsonText(openApiSpecFilename(openApiSource.label), openApiRaw);
            showNotice(t('openapi.notice.downloadedSpec'), 1800);
          }}
          onShowGatewaySpec={() => onGoToPanel('openapi', { replace: true })}
          onRefresh={() => openApiQuery.refetch()}
          t={t}
        />
      )}

      {activePanel === 'workflows' && (
        <WorkflowsPanel
          updatedAt={updatedAt.workflows}
          error={errors.workflows}
          workflows={workflows}
          filteredWorkflows={filteredWorkflows}
          selectedWorkflowId={selectedWorkflowId}
          onSelectWorkflowId={setSelectedWorkflowId}
          onGoToPanel={onGoToPanel}
          onCopyIssueReport={(requestId) => void copyIssueReport(requestId)}
          onRefresh={() => workflowsQuery.refetch()}
          copiedNotice={copiedNotice || ''}
          t={t}
        />
      )}

      {activePanel === 'tasks' && (
        <TasksPanel
          updatedAt={updatedAt.tasks}
          error={errors.tasks}
          tasks={tasks}
          filteredTasks={filteredTasks}
          onGoToPanel={onGoToPanel}
          onRefresh={() => tasksQuery.refetch()}
          t={t}
        />
      )}

      {activePanel === 'traces' && (
        <TracesPanel
          updatedAt={updatedAt.traces}
          error={errors.traces}
          traces={traces}
          filteredTraces={filteredTraces}
          calls={calls}
          filteredCalls={filteredCalls}
          tracesTab={tracesTab}
          onTracesTabChange={(tab) => onGoToPanel('traces', { tracesTab: tab, replace: true })}
          onSelectTraceId={(id) => onGoToPanel('traces', { traceId: id ?? undefined, tracesTab: 'traces', replace: true })}
          traceDetailPayload={traceDetailPayload}
          traceDetail={traceDetail}
          stats={stats}
          onCopyText={copyText}
          onCopyIssueReport={(requestId) => void copyIssueReport(requestId)}
          onDownloadIssueReport={(requestId) => void downloadIssueReport(requestId)}
          onTracesRefresh={() => tracesQuery.refetch()}
          onCallsRefresh={() => callsQuery.refetch()}
          copiedNotice={copiedNotice || ''}
          callDetail={callDetail}
          onExpandTraceDetail={(requestId) => void expandTraceDetail(requestId)}
          t={t}
        />
      )}

      {activePanel === 'overview' && (
        <OverviewPanel
          active={activePanel === 'overview'}
          overviewTab={overviewTab}
          onTabChange={(tab) => onGoToPanel('overview', { overviewTab: tab, replace: true })}
          stats={stats}
          statsRange={statsRange}
          onStatsRangeChange={(value) => {
            onStatsRangeChange(value);
            onPushAdminUrl('overview', { range: value, replace: true, overviewTab: 'stats' });
          }}
          onStatsRefresh={refreshStats}
          health={health}
          traces={traces}
          calls={calls}
          traffic={traffic}
          search={listSearch}
          trafficDetail={trafficDetail}
          onSetTrafficDetail={setTrafficDetail}
          onGoToPanel={onGoToPanel}
          onCopyText={copyText}
          onTrafficRefresh={() => trafficQuery.refetch()}
          copiedNotice={copiedNotice || ''}
          updatedAt={{ stats: updatedAt.stats, traffic: updatedAt.traffic }}
          errors={{ stats: errors.stats, traffic: errors.traffic }}
          t={t}
        />
      )}

      <AnalyticsPanel
        active={activePanel === 'analytics'}
        locale={locale}
        t={t}
      />

      <DiscoverPanel
        active={activePanel === 'discover'}
        discoverTab={discoverTab}
        search={listSearch}
        searchPlaceholder={listSearchPlaceholder}
        searchAriaLabel={t('search.input.ariaLabel')}
        onSearchChange={setListSearch}
        onTabChange={onDiscoverTabChange}
        skillUpdatedAt={skillPathsUpdatedAt}
        skillError={skillPathsError}
        onSkillUpdated={setSkillPathsUpdatedAt}
        onSkillError={(err: unknown) => setSkillPathsError(err instanceof Error ? err.message : String(err))}
        onSkillCountsChange={setSkillCounts}
        highlightSkillName={highlightSkillName}
        onHighlightConsumed={() => setHighlightSkillName(null)}
        marketplaceUpdatedAt={marketplaceUpdatedAt}
        marketplaceError={marketplaceError}
        onMarketplaceUpdated={setMarketplaceUpdatedAt}
        onMarketplaceError={(err: unknown) => setMarketplaceError(err instanceof Error ? err.message : String(err))}
        onMarketplaceCountsChange={setMarketplaceCounts}
        coreVersion={health?.version ?? null}
        integrationsUpdatedAt={integrationsUpdatedAt}
        integrationsError={integrationsError}
        onIntegrationsUpdated={setIntegrationsUpdatedAt}
        onIntegrationsError={(err: unknown) => setIntegrationsError(err instanceof Error ? err.message : String(err))}
        onIntegrationsCountsChange={setIntegrationsCounts}
        onNavigateToSkills={handleNavigateToSkills}
        t={t}
      />

      {activePanel === 'logs' && (
        <LogsPanel
          logs={logs}
          filteredLogs={filteredLogs}
          serverVersion={logsQuery.data?.serverVersion ?? null}
          severityCounts={logSeverityCounts}
          severityFilter={logSeverityFilter}
          updatedAt={updatedAt.logs}
          error={errors.logs}
          onSeverityFilterChange={setLogSeverityFilter}
          onRefresh={() => logsQuery.refetch()}
          t={t}
        />
      )}

      {activePanel === 'sessions' && sessionsTab === 'sessions' && (
        <SessionsPanel
          active={true}
          tab={sessionsTab}
          onTabChange={(tab) => onGoToPanel('sessions', { sessionsTab: tab, replace: true })}
          onOpenMemory={(sessionId) => {
            setMemorySessionId(sessionId);
            onGoToPanel('sessions', { sessionsTab: 'memory' });
          }}
          t={t}
        />
      )}

      {activePanel === 'sessions' && sessionsTab === 'memory' && (
        <MemoryPanel
          active={true}
          local={localPage}
          tab={sessionsTab}
          sessionId={memorySessionId}
          onSessionIdChange={setMemorySessionId}
          onTabChange={(tab) => onGoToPanel('sessions', { sessionsTab: tab, replace: true })}
          t={t}
        />
      )}

      {activePanel === 'experiments' && (
        <ExperimentsPanel
          active={activePanel === 'experiments'}
          t={t}
        />
      )}

      {activePanel === 'reliability' && reliabilityTab === 'status' && (
        <ReliabilityPanel
          active={true}
          tab={reliabilityTab}
          onTabChange={(tab) => onGoToPanel('reliability', { reliabilityTab: tab, replace: true })}
          t={t}
        />
      )}

      {activePanel === 'reliability' && reliabilityTab === 'policy' && (
        <GovernancePanel
          governance={governance}
          governanceSummary={governanceSummary}
          filteredGovernanceDecisions={governanceDecisions}
          updatedAt={updatedAt.governance}
          error={errors.governance}
          onRefresh={() => governanceQuery.refetch()}
          tab={reliabilityTab}
          onTabChange={(tab) => onGoToPanel('reliability', { reliabilityTab: tab, replace: true })}
          t={t}
        />
      )}
    </PanelBoundary>
  );
}
