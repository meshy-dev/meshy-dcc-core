import '@testing-library/jest-dom/vitest';
import { act, fireEvent, render, renderHook, waitFor } from '@testing-library/react';
import { QueryClient, QueryClientProvider } from '@tanstack/react-query';
import { afterEach, expect, it, vi } from 'vitest';
import { ConnectorPathForm, useConnectorInstaller } from './ConnectorUpdates';
import type { ConnectorView } from './model';

afterEach(() => vi.unstubAllGlobals());

it('counts only the host and action for the project form and declined restart', async () => {
  const fetch = vi.fn().mockRejectedValue(new Error('offline'));
  vi.stubGlobal('fetch', fetch);
  const client = new QueryClient();
  const { result } = renderHook(() => useConnectorInstaller(), {
    wrapper: ({ children }) => <QueryClientProvider client={client}>{children}</QueryClientProvider>,
  });
  const view = { dccType: 'unity', name: 'private', running: true } as ConnectorView;
  act(() => result.current.openProject(view));
  await act(() => result.current.runInstall(view, { project: '/private/project' }));
  act(() => result.current.respond(false));
  act(() => result.current.closeForm());
  expect(fetch.mock.calls.map(([url, init]) => [url.endsWith('/connectors/activity'), JSON.parse(init.body)]))
    .toEqual(['form_opened', 'restart_declined', 'form_cancelled'].map(outcome => [true, { dcc_type: 'unity', outcome }]));
});

function projectForm(projects: unknown[] | null) {
  const fetch = vi.fn(async (url: string, _init?: RequestInit) => {
    if (url.endsWith('/unity/projects')) return Response.json({ projects }, { status: projects ? 200 : 500 });
    return Response.json({ status: 'partial', adapter_version: '1.0.0' });
  });
  vi.stubGlobal('fetch', fetch);
  const view = { dccType: 'unity', installable: true, adapter: { version: '1.0.0' } } as ConnectorView;
  const t = (key: string) => key;
  function Wrapper() {
    const installer = useConnectorInstaller();
    return <>
      <button onClick={() => installer.openProject(view)}>Open</button>
      <ConnectorPathForm view={view} installer={installer} t={t} />
    </>;
  }
  const ui = render(<QueryClientProvider client={new QueryClient()}><Wrapper /></QueryClientProvider>);
  expect(fetch).not.toHaveBeenCalled();
  fireEvent.click(ui.getByText('Open'));
  return { ui, fetch };
}

it('makes the full recent project row a single install control with an exact path', async () => {
  const { ui, fetch } = projectForm([
    { name: 'Island', path: '/Games/Island', installed: false, source: 'unity_hub' },
    { name: 'Island', path: '/Work/Island', installed: false, source: 'receipt' },
  ]);
  const path = await ui.findByText('/Work/Island');
  const row = ui.getByRole('button', { name: /Island.*\/Work\/Island.*product.connectors.install/ });
  expect(row).toContainElement(path);
  expect(row.querySelector('button')).toBeNull();
  expect(fetch.mock.calls.some(([url]) => url.endsWith('/install'))).toBe(false);
  fireEvent.click(path);
  await waitFor(() => expect(fetch.mock.calls.filter(([url]) => url.endsWith('/install'))).toHaveLength(1));
  const call = fetch.mock.calls.find(([url]) => url.endsWith('/install'));
  expect(JSON.parse(String(call?.[1]?.body))).toEqual({ dcc_type: 'unity', project: '/Work/Island' });
});

it('submits a recent project only to install and keeps manual input available', async () => {
  const { ui, fetch } = projectForm([
    { name: 'Island', path: '/private/Island', engine_version: '6000.4', source: 'unity_hub', installed: false },
    { name: 'Town', path: '/private/Town', installed: true, installed_version: '0.9.0', source: 'receipt' },
  ]);
  await ui.findByText('Island');
  expect(ui.getByText('6000.4')).toBeVisible();
  expect(ui.getByText('product.connectors.update')).toBeVisible();
  expect(ui.queryByRole('textbox')).toBeNull();
  fireEvent.click(ui.getByText('product.connectors.recent.other'));
  expect(ui.getByRole('textbox')).toBeVisible();
  fireEvent.click(ui.getByText('product.connectors.update'));
  await waitFor(() => expect(fetch.mock.calls.filter(([url]) => url.endsWith('/install'))).toHaveLength(1));
  for (const [url, init] of fetch.mock.calls) {
    if (url.endsWith('/install')) expect(JSON.parse(String(init?.body))).toEqual({ dcc_type: 'unity', project: '/private/Town' });
    else expect(JSON.stringify([url, init])).not.toContain('/private/');
  }
});

it.each([{projects: null}, {projects: []}])('falls back to manual input for %j', async ({projects}) => {
  const { ui } = projectForm(projects);
  expect(await ui.findByRole('textbox')).toBeVisible();
  await ui.findByText(projects ? 'product.connectors.recent.empty' : 'product.connectors.recent.failed');
});

it('rejects a relative project folder before sending an install request', async () => {
  const { ui, fetch } = projectForm([]);
  const input = await ui.findByRole('textbox');
  fireEvent.change(input, { target: { value: 'Games/Island' } });
  fireEvent.click(ui.getByText('product.connectors.install'));
  expect(input).toBeInvalid();
  expect(fetch.mock.calls.some(([url]) => url.endsWith('/install'))).toBe(false);
});

it('keeps typed text on cancel, prevents a second dialog and installs only on submit', async () => {
  vi.stubGlobal('navigator', { platform: 'MacIntel' });
  const { ui, fetch } = projectForm([]);
  const input = await ui.findByRole('textbox');
  fireEvent.change(input, { target: { value: '/Games/Island' } });
  const choose = ui.getByText('product.connectors.picker.folder');
  let cancel!: (res: Response) => void;
  fetch.mockImplementationOnce(() => new Promise(resolve => { cancel = resolve; }));
  fireEvent.click(choose);
  fireEvent.click(choose);
  await ui.findByText('product.connectors.picker.busy');
  await waitFor(() => expect(cancel).toBeDefined());
  expect(fetch.mock.calls.filter(([url]) => url.endsWith('/pick-path'))).toHaveLength(1);
  cancel(Response.json({ ok: true, cancelled: true }));
  await waitFor(() => expect(ui.queryByText('product.connectors.picker.busy')).toBeNull());
  expect(input).toHaveValue('/Games/Island');
  const path = String.raw`/Games/中国 "Island" \ $(echo hello) `;
  fetch.mockResolvedValueOnce(Response.json({ ok: true, cancelled: false, path }));
  fireEvent.click(choose);
  await waitFor(() => expect(input).toHaveValue(path));
  expect(fetch.mock.calls.some(([url]) => url.endsWith('/install'))).toBe(false);
  fireEvent.click(ui.getByText('product.connectors.install'));
  await waitFor(() => expect(fetch.mock.calls.filter(([url]) => url.endsWith('/install'))).toHaveLength(1));
  expect(JSON.parse(String(fetch.mock.calls.find(([url]) => url.endsWith('/install'))?.[1]?.body)))
    .toEqual({ dcc_type: 'unity', project: path });
});

it('aborts selection when the form closes without requiring AbortSignal.any', async () => {
  vi.stubGlobal('AbortSignal', { timeout: AbortSignal.timeout.bind(AbortSignal) });
  vi.stubGlobal('navigator', { platform: 'Win32' });
  const { ui, fetch } = projectForm([]);
  await ui.findByRole('textbox');
  fetch.mockImplementationOnce(() => new Promise(() => {}));
  fireEvent.click(ui.getByText('product.connectors.picker.folder'));
  const signal = () => fetch.mock.calls.find(([url]) => url.endsWith('/pick-path'))?.[1]?.signal;
  await waitFor(() => expect(signal()?.aborted).toBe(false));
  fireEvent.click(ui.getByText('product.action.cancel'));
  expect(signal()?.aborted).toBe(true);
});

it('leaves manual entry available on Linux', async () => {
  vi.stubGlobal('navigator', { platform: 'Linux' });
  const { ui } = projectForm([]);
  expect(await ui.findByRole('textbox')).toBeVisible();
  expect(ui.queryByText('product.connectors.picker.folder')).toBeNull();
});

it('keeps manual input on a busy or unavailable dialog', async () => {
  vi.stubGlobal('navigator', { platform: 'MacIntel' });
  const { ui, fetch } = projectForm([]);
  const input = await ui.findByRole('textbox');
  fireEvent.change(input, { target: { value: '/Games/Island' } });
  for (const [status, error, notice] of [
    [409, 'picker_in_progress', 'busy'], [503, 'picker_unavailable', 'unavailable'],
  ] as const) {
    fetch.mockResolvedValueOnce(Response.json({ error }, { status }));
    fireEvent.click(ui.getByText('product.connectors.picker.folder'));
    await ui.findByText(`product.connectors.picker.${notice}`);
    expect(input).toHaveValue('/Games/Island');
    expect(input).toBeEnabled();
  }
});
