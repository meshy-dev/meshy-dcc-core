import '@testing-library/jest-dom/vitest';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import * as queries from './hooks/queries';
import * as devShellModule from './shell/DeveloperOpsShell';
import App from './App';

vi.mock('./hooks/queries', { spy: true });
vi.mock('./shell/DeveloperOpsShell', { spy: true });

const OPS_ENDPOINTS = [
  '/admin/api/traces',
  '/admin/api/calls',
  '/admin/api/logs',
  '/admin/api/governance',
  '/admin/api/traffic',
  '/admin/api/workflows',
  '/admin/api/tasks',
  '/admin/api/activity',
  '/admin/api/tools',
];

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

function createFetchMock() {
  const requestedUrls: string[] = [];
  const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
    const urlStr = typeof input === 'string'
      ? input
      : input instanceof URL
        ? input.toString()
        : input.url;
    requestedUrls.push(urlStr);
    const parsed = new URL(urlStr, 'http://127.0.0.1:19765');
    const path = parsed.pathname;

    if (path.endsWith('/health')) {
      return jsonResponse({
        status: 'ok',
        instances_ready: 1,
        instances_total: 1,
        uptime_secs: 120,
        version: '0.3.0',
      });
    }
    if (path.endsWith('/workers')) {
      return jsonResponse({
        workers: [
          {
            instance_id: 'maya-inst-1',
            display_name: 'Maya 2025',
            dcc_type: 'maya',
            status: 'ready',
            mcp_url: 'http://127.0.0.1:8765/mcp',
            stale: false,
          },
        ],
        summary: { live: 1, stale: 0, unhealthy: 0 },
      });
    }
    if (path.endsWith('/connectors')) {
      return jsonResponse({ installed: [], available: [], coming_soon: [] });
    }
    if (path.endsWith('/agents')) {
      return jsonResponse({ agents: [], detected: [], unsupported: [] });
    }
    if (path.endsWith('/settings')) {
      return jsonResponse({ update_check: false, telemetry: true, telemetry_notice: false });
    }
    if (path.endsWith('/pending-imports')) {
      return jsonResponse({ ok: true, items: [] });
    }
    if (path.endsWith('/cloud/auth/status')) {
      return jsonResponse({ ok: true, signed_in: false });
    }
    if (path.endsWith('/skill-library')) {
      return jsonResponse({ instances: [], skills: [], folders: [] });
    }
    if (path.endsWith('/marketplace/catalog')) {
      return jsonResponse({ entries: [] });
    }
    if (path.endsWith('/marketplace/installed')) {
      return jsonResponse({ packages: [] });
    }
    if (path.endsWith('/marketplace/sources')) {
      return jsonResponse({ sources: [] });
    }
    if (path.endsWith('/marketplace/outdated')) {
      return jsonResponse({ count: 0, packages: [] });
    }
    if (path.endsWith('/stats')) {
      return jsonResponse({
        range: parsed.searchParams.get('range') ?? '24h',
        total_calls: 4,
        successful_calls: 4,
        failed_calls: 0,
        success_rate: 100,
      });
    }
    if (path.endsWith('/traces')) {
      return jsonResponse({ traces: [] });
    }
    if (path.endsWith('/calls')) {
      return jsonResponse({ calls: [] });
    }
    if (path.endsWith('/logs')) {
      return jsonResponse({ logs: [], server_version: '0.3.0' });
    }
    if (path.endsWith('/governance')) {
      return jsonResponse({ stats: {}, recent_decisions: [] });
    }
    if (path.endsWith('/traffic')) {
      return jsonResponse({ frames: [], capture: { enabled: false } });
    }
    if (path.endsWith('/workflows')) {
      return jsonResponse({ workflows: [] });
    }
    if (path.endsWith('/tasks')) {
      return jsonResponse({ tasks: [] });
    }
    if (path.endsWith('/activity')) {
      return jsonResponse({ events: [] });
    }
    if (path.endsWith('/tools')) {
      return jsonResponse({ tools: [] });
    }
    if (path.endsWith('/skills')) {
      return jsonResponse({ skills: [] });
    }
    if (path.endsWith('/skill-paths')) {
      return jsonResponse({ paths: [] });
    }
    if (path.endsWith('/integrations')) {
      return jsonResponse({ integrations: [] });
    }
    if (path.endsWith('/v1/openapi.json')) {
      return jsonResponse({
        openapi: '3.1.0',
        info: { title: 'Gateway REST API', version: '0.3.0' },
        paths: {
          '/v1/health': {
            get: { operationId: 'health', summary: 'Health check', responses: { '200': { description: 'OK' } } },
          },
        },
      });
    }
    return jsonResponse({});
  });
  return { fetchMock, requestedUrls };
}

function setUrl(search: string) {
  window.history.replaceState(null, '', `/admin/${search}`);
}

function renderApp() {
  const queryClient = new QueryClient({
    defaultOptions: {
      queries: {
        retry: false,
        gcTime: 0,
      },
    },
  });
  return render(
    <QueryClientProvider client={queryClient}>
      <App />
    </QueryClientProvider>,
  );
}

describe('App ProductApp / DeveloperOpsShell split', () => {
  let requestedUrls: string[] = [];

  beforeEach(() => {
    vi.clearAllMocks();
    window.localStorage.clear();
    window.localStorage.setItem('meshy-dcc-admin-locale', 'en');
    window.localStorage.setItem('meshy-dcc-ui-start-dismissed', '1');
    const mock = createFetchMock();
    requestedUrls = mock.requestedUrls;
    vi.stubGlobal('fetch', mock.fetchMock);
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it.each([
    'home',
    'library',
    'connectors',
    'skills',
    'agents',
    'settings',
  ] as const)(
    'does not mount DeveloperOpsShell or invoke ops query hooks on Product page "%s"',
    async (panel) => {
      setUrl(`?panel=${panel}`);
      const { container } = renderApp();

      expect(container.querySelector('main.main-stage.pd-stage')).toBeInTheDocument();
      await waitFor(() => {
        expect(requestedUrls.some((url) => url.includes('/admin/api/health'))).toBe(true);
      });

      expect(devShellModule.DeveloperOpsShell).not.toHaveBeenCalled();

      // None of the Developer Mode ops query/mutation hooks may mount or execute.
      expect(queries.useActivityQuery).not.toHaveBeenCalled();
      expect(queries.useToolsQuery).not.toHaveBeenCalled();
      expect(queries.useCallsQuery).not.toHaveBeenCalled();
      expect(queries.useTracesQuery).not.toHaveBeenCalled();
      expect(queries.useTrafficQuery).not.toHaveBeenCalled();
      expect(queries.useTasksQuery).not.toHaveBeenCalled();
      expect(queries.useWorkflowsQuery).not.toHaveBeenCalled();
      expect(queries.useGovernanceQuery).not.toHaveBeenCalled();
      expect(queries.useLogsQuery).not.toHaveBeenCalled();
      expect(queries.useOpenApiSpecQuery).not.toHaveBeenCalled();
      expect(queries.useTraceDetailQuery).not.toHaveBeenCalled();
      expect(queries.useInstanceServerUpdate).not.toHaveBeenCalled();

      // useStatsQuery is used ONLY by ProductApp with range='all' (enabled only on home).
      for (const call of vi.mocked(queries.useStatsQuery).mock.calls) {
        expect(call).toEqual([panel === 'home', 'all']);
      }

      // Verify zero HTTP requests hit ops endpoints.
      for (const endpoint of OPS_ENDPOINTS) {
        expect(
          requestedUrls.some((url) => url.includes(endpoint)),
          `unexpected fetch to ${endpoint} on product page "${panel}"`,
        ).toBe(false);
      }
    },
  );

  it.each([
    ['?tab=traces', '.traces-panel', '/admin/api/traces'],
    ['?tab=overview', '.overview-panel', '/admin/api/stats?range=24h'],
    ['?tab=health', '.health-panel', '/admin/api/health'],
    ['?tab=openapi', '.openapi-panel', '/v1/openapi.json'],
    ['?tab=logs', '.logs-panel', '/admin/api/logs'],
    ['?tab=debug', '.debug-panel', '/admin/api/activity'],
    ['?tab=governance', '.governance-panel', '/admin/api/governance'],
    ['?tab=setup', '.setup-panel', '/admin/api/health'],
    ['?tab=skill-paths', '.discover-panel', '/admin/api/skills'],
    ['?tab=integrations', '.discover-panel', '/admin/api/integrations'],
  ] as const)(
    'mounts DeveloperOpsShell on demand for direct URL deep-link "%s"',
    async (search, panelSelector, expectedEndpoint) => {
      setUrl(search);
      const { container } = renderApp();

      expect(devShellModule.DeveloperOpsShell).toHaveBeenCalled();
      expect(container.querySelector('main.main-stage')).toBeInTheDocument();
      expect(container.querySelector('main.pd-stage')).not.toBeInTheDocument();
      expect(container.querySelector(panelSelector)).toBeInTheDocument();

      await waitFor(() => {
        expect(requestedUrls.some((url) => url.includes(expectedEndpoint))).toBe(true);
      });
    },
  );

  it('mounts DeveloperOpsShell when turning on Developer Mode and navigating, and unmounts when returning to Product pages', async () => {
    setUrl('?panel=settings');
    const { container } = renderApp();

    // Initially on Settings: ProductApp only, zero ops hooks.
    expect(devShellModule.DeveloperOpsShell).not.toHaveBeenCalled();
    expect(queries.useTracesQuery).not.toHaveBeenCalled();

    // Enable Developer Mode in Settings. Still on Settings so DeveloperOpsShell stays unmounted.
    const devSwitch = await screen.findByRole('switch', { name: 'Show developer details' });
    fireEvent.click(devSwitch);
    expect(devShellModule.DeveloperOpsShell).not.toHaveBeenCalled();

    // Click "Tool calls and traces" in the Developer sidebar section -> mounts DeveloperOpsShell on demand.
    const nav = screen.getByRole('navigation');
    fireEvent.click(screen.getByRole('button', { name: 'Tool calls and traces' }));

    expect(devShellModule.DeveloperOpsShell).toHaveBeenCalled();
    expect(container.querySelector('.traces-panel')).toBeInTheDocument();
    await waitFor(() => {
      expect(requestedUrls.some((url) => url.includes('/admin/api/traces'))).toBe(true);
    });

    // Switch between Discover (Skill index / Integrations) and Product Skills cleanly.
    const devLinks = Array.from(nav.querySelectorAll<HTMLButtonElement>('.pd-dev-link'));
    const skillIndexBtn = devLinks.find((btn) => btn.textContent === 'Skill index');
    const integrationsBtn = devLinks.find((btn) => btn.textContent === 'Integrations');
    expect(skillIndexBtn).toBeDefined();
    expect(integrationsBtn).toBeDefined();

    fireEvent.click(skillIndexBtn!);
    expect(container.querySelector('.discover-panel')).toBeInTheDocument();
    expect(skillIndexBtn).toHaveAttribute('aria-current', 'page');

    fireEvent.click(integrationsBtn!);
    expect(container.querySelector('.discover-panel')).toBeInTheDocument();
    expect(integrationsBtn).toHaveAttribute('aria-current', 'page');

    // Return to Product Skills page -> DeveloperOpsShell unmounts cleanly.
    const opsCountBeforeReturn = vi.mocked(devShellModule.DeveloperOpsShell).mock.calls.length;
    const productSkillsBtn = screen.getByRole('button', { name: 'Skills' });
    fireEvent.click(productSkillsBtn);

    expect(container.querySelector('main.main-stage.pd-stage')).toBeInTheDocument();
    expect(container.querySelector('.discover-panel')).not.toBeInTheDocument();
    expect(vi.mocked(devShellModule.DeveloperOpsShell).mock.calls.length).toBe(opsCountBeforeReturn);
  });
});
