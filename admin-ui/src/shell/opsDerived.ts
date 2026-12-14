import type {
  ActivityEvent,
  CallRow,
  DebugSignal,
  FailureSignal,
  GovernancePayload,
  HealthPayload,
  InstanceRow,
  InstanceSummary,
  InstanceUpdatePayload,
  OpenApiOperationRow,
  StatsPayload,
  TaskRow,
  TokenBreakdownEntry,
  ToolRow,
  TraceRow,
  TrafficFrameEnvelope,
  Translator,
  WorkflowRow,
} from '../admin-types';
import type { LogRow } from '../logs';
import {
  agentLabel,
  compactId,
  formatDurationMs,
  formatTokenCount,
  haystack,
  isErrStatus,
  isOkStatus,
  isSlowLatency,
  isWarnStatus,
  matchesListFilter,
  totalTraceTokens,
  traceLatency,
  trafficMethod,
  trafficRedactedPaths,
  trafficRequestId,
  trafficSessionId,
} from '../admin-ui-core';
import type { InstanceUpdateNotice } from '../features/instances';

export function instanceUpdateTone(payload: InstanceUpdatePayload): InstanceUpdateNotice['tone'] {
  if (payload.status === 'staged' || payload.status === 'up_to_date') return 'ok';
  if (
    payload.status === 'available'
    || payload.status === 'binary_not_found'
    || payload.status === 'manifest_error'
    || payload.status === 'not_configured'
    || payload.status === 'target_environment_required'
  ) {
    return 'warn';
  }
  return 'err';
}

export function formatInstanceUpdateMessage(payload: InstanceUpdatePayload, t: Translator): string {
  const latest = payload.latest_version ?? '';
  const binary = payload.binary_name ?? 'meshy-dcc-server';
  const detail = payload.message || payload.error || '';
  switch (payload.status) {
    case 'staged':
      return t('instances.update.status.staged', { version: latest });
    case 'up_to_date':
      return t('instances.update.status.upToDate', { version: latest });
    case 'available':
      return t('instances.update.status.available', { version: latest });
    case 'binary_not_found':
      return t('instances.update.status.binaryNotFound', { binary });
    case 'manifest_error':
      return t('instances.update.status.manifestError', { message: detail });
    case 'not_configured':
      return t('instances.update.status.notConfigured');
    case 'download_failed':
      return t('instances.update.status.downloadFailed', { message: detail });
    case 'stage_failed':
      return t('instances.update.status.stageFailed', { message: detail });
    case 'target_environment_required':
      return t('instances.update.status.targetEnvironment');
    default:
      return detail || t('instances.update.status.failed');
  }
}

export function filterActivityEvents(activity: ActivityEvent[], listSearch: string): ActivityEvent[] {
  const q = listSearch.trim().toLowerCase();
  if (!q) return activity;
  return activity.filter((event) =>
    matchesListFilter(
      q,
      haystack(
        event.timestamp,
        event.kind,
        event.severity,
        event.status,
        event.message,
        event.tool ?? '',
        event.correlation?.request_id ?? '',
        event.correlation?.session_id ?? '',
        event.correlation?.instance_id ?? '',
        event.correlation?.dcc_type ?? '',
        event.correlation?.workflow_id ?? '',
        event.correlation?.job_id ?? '',
        event.correlation?.agent_id ?? '',
        event.correlation?.actor_id ?? '',
        event.correlation?.actor_name ?? '',
        event.correlation?.client_platform ?? '',
        event.correlation?.source_ip ?? '',
      ),
    ),
  );
}

export function filterToolRows(tools: ToolRow[], listSearch: string): ToolRow[] {
  const q = listSearch.trim().toLowerCase();
  if (!q) return tools;
  return tools.filter((tool) =>
    matchesListFilter(
      q,
      haystack(tool.slug, tool.dcc_type, tool.summary, tool.instance_id, tool.instance_prefix, tool.skill_name ?? '', tool.name ?? ''),
    ),
  );
}

export function filterOpenApiOperations(operations: OpenApiOperationRow[], listSearch: string): OpenApiOperationRow[] {
  const q = listSearch.trim().toLowerCase();
  if (!q) return operations;
  return operations.filter((operation) =>
    matchesListFilter(
      q,
      haystack(
        operation.method,
        operation.path,
        operation.operationId,
        operation.summary,
        operation.tags.join(' '),
        operation.responseCodes.join(' '),
      ),
    ),
  );
}

export function filterCallRows(calls: CallRow[], listSearch: string, slowOnly: boolean): CallRow[] {
  const q = listSearch.trim().toLowerCase();
  const rows = slowOnly
    ? [...calls].filter((call) => isSlowLatency(call.duration_ms)).sort((a, b) => (b.duration_ms ?? 0) - (a.duration_ms ?? 0))
    : calls;
  if (!q) return rows;
  return rows.filter((c) =>
    matchesListFilter(
      q,
      haystack(
        c.timestamp,
        c.request_id,
        c.tool,
        c.dcc_type,
        c.status,
        c.error ?? '',
        String(c.duration_ms ?? ''),
        c.instance_id ?? '',
        c.transport ?? '',
        c.agent_id ?? '',
        c.agent_name ?? '',
        c.agent_model ?? '',
        c.actor ?? '',
        c.actor_id ?? '',
        c.actor_name ?? '',
        c.actor_email_hash ?? '',
        c.client_platform ?? '',
        c.client_os ?? '',
        c.client_host ?? '',
        c.auth_subject ?? '',
        c.source_ip ?? '',
        ...Object.values(c.attribution_trust ?? {}),
        c.parent_request_id ?? '',
      ),
    ),
  );
}

export function filterTraceRows(traces: TraceRow[], listSearch: string, slowOnly: boolean): TraceRow[] {
  const q = listSearch.trim().toLowerCase();
  const rows = slowOnly
    ? [...traces].filter((trace) => isSlowLatency(trace.total_ms)).sort((a, b) => traceLatency(b) - traceLatency(a))
    : traces;
  if (!q) return rows;
  return rows.filter((trace) =>
    matchesListFilter(
      q,
      haystack(
        trace.timestamp,
        trace.request_id,
        trace.tool,
        trace.status,
        String(trace.total_ms ?? ''),
        trace.instance_id ?? '',
        trace.dcc_type ?? '',
        trace.transport ?? '',
        trace.agent_id ?? '',
        trace.agent_name ?? '',
        trace.agent_model ?? '',
        trace.actor ?? '',
        trace.actor_id ?? '',
        trace.actor_name ?? '',
        trace.actor_email_hash ?? '',
        trace.client_platform ?? '',
        trace.client_os ?? '',
        trace.client_host ?? '',
        trace.auth_subject ?? '',
        trace.source_ip ?? '',
        ...Object.values(trace.attribution_trust ?? {}),
        trace.slowest_span_name ?? '',
        trace.input_tokens != null ? String(trace.input_tokens) : '',
        trace.output_tokens != null ? String(trace.output_tokens) : '',
        trace.total_tokens != null ? String(trace.total_tokens) : '',
      ),
    ),
  );
}

export function filterTrafficFrames(frames: TrafficFrameEnvelope[], listSearch: string): TrafficFrameEnvelope[] {
  const q = listSearch.trim().toLowerCase();
  if (!q) return frames;
  return frames.filter((frame) =>
    matchesListFilter(
      q,
      haystack(
        frame.id ?? '',
        frame.name ?? '',
        trafficRequestId(frame) ?? '',
        frame.correlation?.trace_id ?? '',
        trafficSessionId(frame) ?? '',
        frame.attributes?.capture_id ?? '',
        frame.attributes?.direction ?? '',
        frame.attributes?.leg ?? '',
        frame.attributes?.transport ?? '',
        frame.attributes?.http?.method ?? '',
        frame.attributes?.http?.url ?? '',
        String(frame.attributes?.http?.status ?? ''),
        frame.attributes?.mcp?.kind ?? '',
        trafficMethod(frame),
        trafficRedactedPaths(frame).join(' '),
      ),
    ),
  );
}

export function filterTaskRows(tasks: TaskRow[], listSearch: string): TaskRow[] {
  const q = listSearch.trim().toLowerCase();
  if (!q) return tasks;
  return tasks.filter((task) =>
    matchesListFilter(
      q,
      haystack(
        task.task_id,
        task.task_type,
        task.status,
        task.title,
        task.goal ?? '',
        task.summary ?? '',
        task.final_result ?? '',
        task.failure_reason ?? '',
        task.started_at,
        task.finished_at ?? '',
        String(task.duration_ms ?? ''),
        task.app_types?.join(' ') ?? '',
        task.artifacts?.map((artifact) => haystack(artifact.kind, artifact.name, artifact.request_id ?? '')).join(' ') ?? '',
        task.validation_checks?.map((check) => haystack(check.title, check.status, check.request_id ?? '')).join(' ') ?? '',
        task.related?.workflow_ids?.join(' ') ?? '',
        task.related?.request_ids?.join(' ') ?? '',
        task.related?.trace_ids?.join(' ') ?? '',
        task.related?.session_ids?.join(' ') ?? '',
        task.correlation?.request_id ?? '',
        task.correlation?.instance_id ?? '',
        task.correlation?.dcc_type ?? '',
        task.correlation?.workflow_id ?? '',
        task.correlation?.job_id ?? '',
      ),
    ),
  );
}

export function filterWorkflowRows(workflows: WorkflowRow[], listSearch: string): WorkflowRow[] {
  const q = listSearch.trim().toLowerCase();
  if (!q) return workflows;
  return workflows.filter((workflow) =>
    matchesListFilter(
      q,
      haystack(
        workflow.workflow_id,
        workflow.group_kind,
        workflow.title,
        workflow.status,
        workflow.agent?.agent_id ?? '',
        workflow.agent?.agent_name ?? '',
        workflow.agent?.model ?? '',
        workflow.agent?.task ?? '',
        workflow.correlation.session_id ?? '',
        workflow.correlation.trace_id ?? '',
        workflow.discovery.search_ids?.join(' ') ?? '',
        workflow.steps.map((step) => haystack(step.kind, step.title, step.request_id ?? '', step.search?.search_id ?? '')).join(' '),
      ),
    ),
  );
}

export function filterInstanceRows(instanceRows: InstanceRow[], listSearch: string): InstanceRow[] {
  const q = listSearch.trim().toLowerCase();
  if (!q) return instanceRows;
  return instanceRows.filter((w) =>
    matchesListFilter(
      q,
      haystack(
        w.instance_id,
        w.display_name,
        w.dcc_type,
        w.status,
        w.mcp_url,
        w.version ?? '',
        w.server_version ?? '',
        w.adapter_version ?? '',
        w.instance_type ?? '',
        String(w.pid ?? ''),
        w.scene ?? '',
      ),
    ),
  );
}

export function filterNamedEntries<T extends { name: string }>(rows: T[] | undefined, listSearch: string): T[] {
  const safeRows = rows ?? [];
  const q = listSearch.trim().toLowerCase();
  if (!q) return safeRows;
  return safeRows.filter((row) => row.name.toLowerCase().includes(q));
}

export function filterTokenBreakdowns(rows: TokenBreakdownEntry[] | undefined, listSearch: string): TokenBreakdownEntry[] {
  return filterNamedEntries(rows, listSearch);
}

export function buildFailureSignals(calls: CallRow[], traces: TraceRow[]): FailureSignal[] {
  const rows = new Map<string, FailureSignal>();
  for (const call of calls) {
    if (call.success !== false && !isErrStatus(call.status)) {
      continue;
    }
    rows.set(call.request_id, {
      request_id: call.request_id,
      status: call.status || 'failed',
      tool: call.tool,
      detail: call.error || call.dcc_type || call.instance_id || 'call failed',
      ms: call.duration_ms,
    });
  }
  for (const trace of traces) {
    if (trace.success !== false && !isErrStatus(trace.status)) {
      continue;
    }
    const current = rows.get(trace.request_id);
    const detail = trace.slowest_span_name
      ? `${trace.slowest_span_name} span`
      : trace.dcc_type || trace.instance_id || 'trace failed';
    rows.set(trace.request_id, {
      request_id: trace.request_id,
      status: current?.status || trace.status || 'failed',
      tool: current?.tool || trace.tool,
      detail: current?.detail || detail,
      ms: current?.ms ?? trace.total_ms ?? null,
    });
  }
  return Array.from(rows.values()).slice(0, 8);
}

export function buildGovernanceSummary(governance: GovernancePayload | null) {
  const stats = governance?.stats ?? {};
  const capture = governance?.traffic_capture;
  const policy = governance?.policy;
  return {
    allowed: stats.recent_allowed ?? 0,
    denied: stats.recent_policy_denied ?? 0,
    throttled: stats.recent_throttled ?? 0,
    captured: stats.captured_frames ?? 0,
    skipped: stats.skipped_capture_frames ?? 0,
    redacted: stats.redacted_path_count ?? capture?.redaction?.paths?.length ?? 0,
    captureEnabled: capture?.enabled ?? false,
    readOnly: policy?.read_only ?? false,
    allowlists: Object.values(policy?.allowlists_active ?? {}).filter(Boolean).length,
  };
}

export function buildWorkflowSummary(workflows: WorkflowRow[]) {
  const completed = workflows.filter((workflow) => isOkStatus(workflow.status)).length;
  const failed = workflows.filter((workflow) => isErrStatus(workflow.status)).length;
  const warning = workflows.filter((workflow) => isWarnStatus(workflow.status)).length;
  const zeroResults = workflows.filter((workflow) => workflow.discovery.zero_result_count > 0).length;
  const total = workflows.length;
  const settled = completed + failed;
  const successRate = settled > 0 ? (completed / settled) * 100 : 0;
  const searches = workflows.reduce((sum, workflow) => sum + (workflow.discovery.search_count ?? 0), 0);
  const totalSteps = workflows.reduce((sum, workflow) => sum + (workflow.step_count ?? 0), 0);
  const avgSteps = total > 0 ? totalSteps / total : 0;
  return { completed, failed, warning, zeroResults, total, successRate, searches, avgSteps };
}

export function buildTraceSummary(traces: TraceRow[], stats: StatsPayload | null) {
  const ok = traces.filter((trace) => isOkStatus(trace.status)).length;
  const failed = traces.filter((trace) => isErrStatus(trace.status)).length;
  const p95 = stats?.latency_ms?.p95_ms ?? stats?.p95_ms ?? null;
  const p99 = stats?.latency_ms?.p99_ms ?? null;
  const agentContext = traces.filter((trace) => agentLabel(trace) !== '-').length;
  const spans = traces.reduce((sum, trace) => sum + (trace.span_count ?? 0), 0);
  const slow = traces.filter((trace) => isSlowLatency(trace.total_ms)).length;
  const totalTokens = traces.reduce((sum, trace) => {
    const next = totalTraceTokens(trace);
    return sum + (next ?? 0);
  }, 0);
  const avgTokens = traces.length > 0 ? totalTokens / traces.length : 0;
  const totalInputTokens = traces.reduce((sum, trace) => sum + (trace.input_tokens ?? 0), 0);
  const totalOutputTokens = traces.reduce((sum, trace) => sum + (trace.output_tokens ?? 0), 0);
  return {
    ok,
    failed,
    p95,
    p99,
    slow,
    agentContext,
    spans,
    totalTokens,
    avgTokens,
    totalInputTokens,
    totalOutputTokens,
  };
}

export function buildStatsSummary(
  stats: StatsPayload | null,
  traceSummary: ReturnType<typeof buildTraceSummary>,
) {
  const failed = stats?.failed_calls ?? Math.max(0, (stats?.total_calls ?? 0) - (stats?.successful_calls ?? 0));
  const success = stats?.successful_calls ?? Math.max(0, (stats?.total_calls ?? 0) - failed);
  return {
    success,
    failed,
    totalTokens: stats?.total_tokens ?? traceSummary.totalTokens,
    totalInputTokens: stats?.total_input_tokens ?? traceSummary.totalInputTokens,
    totalOutputTokens: stats?.total_output_tokens ?? traceSummary.totalOutputTokens,
    avgTokens: stats?.avg_tokens_per_call ?? stats?.avg_total_tokens_per_call ?? traceSummary.avgTokens,
  };
}

export function buildTokenPressure(
  stats: StatsPayload | null,
  health: HealthPayload | null,
  statsSummary: ReturnType<typeof buildStatsSummary>,
) {
  return {
    total: statsSummary.totalTokens,
    input: statsSummary.totalInputTokens,
    output: statsSummary.totalOutputTokens,
    avg: statsSummary.avgTokens,
    returned: stats?.token_usage?.total_returned_tokens ?? 0,
    saved: stats?.token_usage?.total_saved_tokens ?? 0,
    estimator: stats?.payload_token_estimator ?? health?.response_format?.token_estimator ?? '-',
  };
}

export function buildSlowLatencyDetail(slowTraces: TraceRow[], slowTraceCount: number, t: Translator): string {
  const slowest = slowTraces[0];
  if (!slowest) {
    return t('stats.detail.slowTraces', { count: slowTraceCount });
  }
  const span = slowest.slowest_span_name
    ? t('traces.detail.slowestSpan', { name: slowest.slowest_span_name, duration: formatDurationMs(slowest.slowest_span_ms) })
    : t('stats.detail.noSlowestSpan');
  return t('stats.detail.slowestTrace', {
    id: compactId(slowest.request_id),
    latency: formatDurationMs(slowest.total_ms),
    span,
  });
}

export function buildDebugSignals(params: {
  callsCount: number;
  failureSignals: FailureSignal[];
  governanceSummary: ReturnType<typeof buildGovernanceSummary>;
  health: HealthPayload | null;
  problemActivity: ActivityEvent[];
  problemLogs: LogRow[];
  slowTraces: TraceRow[];
  stats: StatsPayload | null;
  t: Translator;
  tokenPressure: ReturnType<typeof buildTokenPressure>;
  traceAgentContext: number;
  tracesCount: number;
  unhealthyInstanceRows: InstanceRow[];
  instanceSummary: InstanceSummary;
  workflowZeroResults: number;
}): DebugSignal[] {
  const {
    callsCount,
    failureSignals,
    governanceSummary,
    health,
    problemActivity,
    problemLogs,
    slowTraces,
    stats,
    t,
    tokenPressure,
    traceAgentContext,
    tracesCount,
    unhealthyInstanceRows,
    instanceSummary,
    workflowZeroResults,
  } = params;
  const signals: DebugSignal[] = [];
  const p95Latency = stats?.latency_ms?.p95_ms ?? stats?.p95_ms ?? null;
  const p99Latency = stats?.latency_ms?.p99_ms ?? null;
  const eventWarnings = problemLogs.length + problemActivity.length;
  if (health && !isOkStatus(health.status)) {
    signals.push({
      key: 'gateway',
      label: t('debug.signal.gatewayHealth'),
      value: health.status,
      detail: t('debug.detail.instancesReady', { ready: health.instances_ready, total: health.instances_total }),
      tone: 'err',
      panel: 'health',
    });
  }
  if (failureSignals.length > 0) {
    const first = failureSignals[0];
    signals.push({
      key: 'failures',
      label: t('debug.signal.failedExecution'),
      value: t('debug.detail.requestCount', { count: failureSignals.length }),
      detail: `${compactId(first.request_id)} · ${first.detail}`,
      tone: 'err',
      panel: 'traces',
      traceId: first.request_id,
    });
  }
  if (unhealthyInstanceRows.length > 0) {
    const first = unhealthyInstanceRows[0];
    signals.push({
      key: 'instances',
      label: t('debug.signal.instanceHealth'),
      value: t('debug.detail.flagged', { count: unhealthyInstanceRows.length }),
      detail: first.failure_reason || first.failure_stage || `${first.dcc_type} ${first.status}`,
      tone: 'warn',
      panel: 'instances',
    });
  }
  if (governanceSummary.denied > 0 || governanceSummary.throttled > 0) {
    signals.push({
      key: 'governance',
      label: t('debug.signal.governancePressure'),
      value: t('debug.detail.governancePressure', { denied: governanceSummary.denied, throttled: governanceSummary.throttled }),
      detail: governanceSummary.redacted ? t('debug.detail.redactedPaths', { count: governanceSummary.redacted }) : t('debug.detail.policyQuota'),
      tone: governanceSummary.denied > 0 ? 'err' : 'warn',
      panel: 'governance',
    });
  }
  if (workflowZeroResults > 0) {
    signals.push({
      key: 'discovery',
      label: t('debug.signal.discoveryQuality'),
      value: t('debug.detail.zeroResultWorkflows', { count: workflowZeroResults }),
      detail: t('debug.detail.discoveryReview'),
      tone: 'warn',
      panel: 'workflows',
    });
  }
  if (isSlowLatency(p95Latency) || isSlowLatency(p99Latency)) {
    const slowest = slowTraces[0];
    const slowestSpan = slowest?.slowest_span_name
      ? ` · ${t('traces.detail.slowestSpan', { name: slowest.slowest_span_name, duration: formatDurationMs(slowest.slowest_span_ms) })}`
      : '';
    signals.push({
      key: 'latency',
      label: t('debug.signal.latency'),
      value: `${formatDurationMs(p95Latency)} p95 / ${formatDurationMs(p99Latency)} p99`,
      detail: slowest ? `${compactId(slowest.request_id)} · ${slowest.tool}${slowestSpan}` : t('debug.detail.retainedGatewayCalls'),
      tone: 'warn',
      panel: 'traces',
      traceId: slowest?.request_id,
    });
  }
  if (eventWarnings > 0) {
    signals.push({
      key: 'events',
      label: t('debug.signal.warningEvents'),
      value: t('debug.detail.retained', { count: eventWarnings }),
      detail: problemLogs[0]?.message || problemActivity[0]?.message || t('debug.detail.logsActivityWarnings'),
      tone: 'warn',
      panel: problemLogs.length ? 'logs' : 'activity',
    });
  }
  if (tokenPressure.total > 0) {
    signals.push({
      key: 'tokens',
      label: t('debug.signal.payloadBudget'),
      value: t('debug.detail.perCall', { value: formatTokenCount(tokenPressure.avg) }),
      detail: t('debug.detail.payloadBudget', { total: formatTokenCount(tokenPressure.total), saved: formatTokenCount(tokenPressure.saved) }),
      tone: tokenPressure.avg > 4_000 ? 'warn' : 'ok',
      panel: 'overview',
    });
  }
  signals.push({
    key: 'coverage',
    label: t('debug.signal.evidenceCoverage'),
    value: t('debug.detail.traceCount', { count: tracesCount }),
    detail: t('debug.detail.callsWithAgentContext', { calls: callsCount, agents: traceAgentContext }),
    tone: tracesCount > 0 && traceAgentContext === 0 ? 'warn' : 'ok',
    panel: 'traces',
  });
  if (signals.length === 1 && signals[0].key === 'coverage' && signals[0].tone === 'ok') {
    return [{
      key: 'ready',
      label: t('debug.signal.gatewayReady'),
      value: t('debug.detail.live', { count: instanceSummary.live }),
      detail: t('debug.detail.noWarnings'),
      tone: 'ok',
      panel: 'health',
    }, signals[0]];
  }
  return signals.slice(0, 8);
}
