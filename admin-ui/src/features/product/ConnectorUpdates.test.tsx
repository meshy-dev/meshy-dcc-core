import { act, renderHook } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { afterEach, expect, it, vi } from 'vitest';
import { useConnectorInstaller } from './ConnectorUpdates';
import type { ConnectorView } from './model';

afterEach(() => vi.unstubAllGlobals());

it('counts only the host and action for the project form and declined restart', async () => {
  const fetch = vi.fn().mockRejectedValue(new Error('offline'));
  vi.stubGlobal('fetch', fetch);
  vi.stubGlobal('confirm', () => false);
  const client = new QueryClient();
  const { result } = renderHook(() => useConnectorInstaller((key) => key), {
    wrapper: ({ children }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>,
  });
  const view = { dccType: 'unity', name: 'private', running: true } as ConnectorView;
  act(() => result.current.openProject(view));
  await act(() => result.current.runInstall(view, { project: '/private/project' }));
  act(() => result.current.closeForm());
  expect(fetch.mock.calls.map(([url, init]) => [url.endsWith('/connectors/activity'), JSON.parse(init.body)]))
    .toEqual(['form_opened', 'restart_declined', 'form_cancelled'].map(outcome => [true, { dcc_type: 'unity', outcome }]));
});
