import '@testing-library/jest-dom/vitest';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { createTranslator } from '../../i18n';
import { MemoryPanel } from './MemoryPanel';

const SAMPLE_MEMORY_PAYLOAD = {
  enabled: true,
  memory: [
    {
      id: 42,
      layer: 'longterm',
      key: 'maya.export.preset',
      dcc_name: 'maya',
      session_id: 'sess-alpha-001',
      score: 1.0,
      created_unix_secs: 1_700_000_000,
      payload: { format: 'fbx' },
    },
  ],
  summary: {
    total: 1,
    hit_rate_pct: 100,
    ok_count: 1,
    fail_count: 0,
    positive: 1,
    negative: 0,
    by_dcc: { maya: 1 },
  },
};

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'Content-Type': 'application/json' },
  });
}

function renderPanel(props: { local: boolean; sessionId?: string }) {
  const queryClient = new QueryClient({
    defaultOptions: {
      queries: { retry: false, gcTime: 0 },
      mutations: { retry: false },
    },
  });
  const t = createTranslator('en');
  return render(
    <QueryClientProvider client={queryClient}>
      <MemoryPanel
        active={true}
        local={props.local}
        tab="memory"
        sessionId={props.sessionId ?? 'sess-alpha-001'}
        onSessionIdChange={vi.fn()}
        onTabChange={vi.fn()}
        t={t}
      />
    </QueryClientProvider>,
  );
}

describe('MemoryPanel local-only controls and forget error handling', () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
  });

  it('disables forget controls and shows a local-only hint on remote/LAN pages', async () => {
    const forgetCalls: string[] = [];
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes('/memory/forget')) {
        forgetCalls.push(url);
        return jsonResponse({ ok: false, error: 'origin_not_allowed' }, 403);
      }
      return jsonResponse(SAMPLE_MEMORY_PAYLOAD);
    }));

    renderPanel({ local: false, sessionId: 'sess-alpha-001' });

    const rowKey = await screen.findByText('maya.export.preset');
    expect(rowKey).toBeInTheDocument();

    const localHint = screen.getByRole('status');
    expect(localHint).toHaveTextContent('Forgetting memory is only available on the computer running the gateway.');

    const forgetMatchesBtn = screen.getByRole('button', { name: 'Forget matches' });
    const forgetRowBtn = screen.getByRole('button', { name: 'Forget' });
    expect(forgetMatchesBtn).toBeDisabled();
    expect(forgetRowBtn).toBeDisabled();

    fireEvent.click(forgetMatchesBtn);
    fireEvent.click(forgetRowBtn);
    expect(forgetCalls).toHaveLength(0);
  });

  it('surfaces forget mutation errors visibly instead of failing silently', async () => {
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
      const url = typeof input === 'string' ? input : input instanceof URL ? input.toString() : input.url;
      if (url.includes('/memory/forget')) {
        return jsonResponse(
          {
            ok: false,
            error: 'origin_not_allowed',
            message: 'only the Meshy DCC window of this gateway can make this request',
          },
          403,
        );
      }
      return jsonResponse(SAMPLE_MEMORY_PAYLOAD);
    }));

    renderPanel({ local: true, sessionId: 'sess-alpha-001' });

    await screen.findByText('maya.export.preset');
    const forgetRowBtn = screen.getByRole('button', { name: 'Forget' });
    expect(forgetRowBtn).not.toBeDisabled();

    fireEvent.click(forgetRowBtn);

    await waitFor(() => {
      expect(screen.getByText(/only the Meshy DCC window of this gateway can make this request/i)).toBeInTheDocument();
    });
  });
});
