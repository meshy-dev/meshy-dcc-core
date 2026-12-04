import '@testing-library/jest-dom/vitest';
import { act, fireEvent, render, screen, within } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { createTranslator } from '../../i18n';
import { SkillsPanel } from './SkillsPanel';

vi.mock('../../admin-ui-core', { spy: true });

it('finds a catalog-only skill by a supported DCC and shows its zero instance count', async () => {
  const { apiJson } = await import('../../admin-ui-core');
  let resolveDetail: (value: unknown) => void = () => {};
  const pendingDetail = new Promise((resolve) => { resolveDetail = resolve; });
  vi.mocked(apiJson).mockImplementation(async (path) => {
    if (path.startsWith('/skill-detail?')) return pendingDetail;
    if (path !== '/skills') return { paths: [] };
    return {
      skills: [
        {
          name: 'catalog-tools',
          dcc_types: ['blender', 'maya'],
          load_state: 'catalog_only',
          instance_count: 0,
          instances: [],
        },
        { name: 'live-tools', dcc_type: 'maya', loaded: true, instances: ['deadbeef'] },
      ],
    };
  });

  render(<SkillsPanel active search="maya" updatedAt="" onUpdated={vi.fn()} onError={vi.fn()} t={createTranslator('en')} />);

  const catalog = await screen.findByRole('button', { name: 'catalog-tools' });
  const row = catalog.closest('article')!;
  expect(within(row).getByText('Available in catalog')).toBeVisible();
  expect(row.querySelector('.skill-inventory-instances-cell strong')).toHaveTextContent(/^0$/);

  fireEvent.click(screen.getByRole('button', { name: 'live-tools' }));
  fireEvent.keyDown(document, { key: 'Escape' });
  fireEvent.click(catalog);
  await act(async () => resolveDetail({ skill: { name: 'live-tools' } }));

  const dialog = screen.getByRole('dialog');
  expect(within(dialog).getByRole('heading', { name: 'catalog-tools' })).toBeVisible();
  expect(within(dialog).getByRole('button', { name: 'Reload' })).toBeDisabled();
  expect(apiJson).not.toHaveBeenCalledWith(expect.stringContaining('name=catalog-tools'));
});

it('asks only instances that report the skill, starting with a loaded one, and can switch instance', async () => {
  const { apiJson } = await import('../../admin-ui-core');
  const unloadedId = 'aaaaaaaa-0000-0000-0000-000000000001';
  const loadedId = 'bbbbbbbb-0000-0000-0000-000000000002';
  vi.mocked(apiJson).mockReset();
  vi.mocked(apiJson).mockImplementation(async (path) => {
    if (path.startsWith('/skill-detail?')) {
      const id = new URLSearchParams(path.split('?')[1]).get('instance_id');
      return {
        skill: {
          name: 'shared-tools',
          description: `detail from ${id}`,
          instance_id: id,
          instance_short: id?.slice(0, 8),
          state: id === unloadedId ? 'error: missing module' : 'loaded',
          tools: [{ name: 'inspect' }],
        },
      };
    }
    if (path !== '/skills') return { paths: [] };
    return {
      skills: [{
        name: 'shared-tools',
        dcc_types: ['maya'],
        dcc_type: 'maya',
        load_state: 'partial',
        instance_count: 2,
        instance_details: [
          { id: unloadedId, prefix: 'aaaaaaaa', dcc_type: 'maya', loaded: false },
          { id: loadedId, prefix: 'bbbbbbbb', dcc_type: 'maya', loaded: true },
        ],
        tools: ['inspect'],
      }],
    };
  });

  render(<SkillsPanel active search="" updatedAt="" onUpdated={vi.fn()} onError={vi.fn()} t={createTranslator('en')} />);
  fireEvent.click(await screen.findByRole('button', { name: 'shared-tools' }));

  const dialog = screen.getByRole('dialog');
  expect(await within(dialog).findByText(`detail from ${loadedId}`)).toBeVisible();
  const picker = within(dialog).getByRole('group', { name: 'Inspect instance' });
  expect(within(picker).getByRole('button', { name: /bbbbbbbb/ })).toHaveAttribute('aria-pressed', 'true');

  fireEvent.click(within(picker).getByRole('button', { name: /aaaaaaaa/ }));
  expect(await within(dialog).findByText(`detail from ${unloadedId}`)).toBeVisible();
  expect(within(picker).getByRole('button', { name: /aaaaaaaa/ })).toHaveAttribute('aria-pressed', 'true');
  expect(dialog.querySelector('.skill-detail-summary-grid')).toHaveTextContent('error: missing module');

  fireEvent.click(within(dialog).getByRole('button', { name: 'Reload' }));
  expect(await within(dialog).findByText(`detail from ${unloadedId}`)).toBeVisible();

  const detailCalls = vi.mocked(apiJson).mock.calls
    .map(([path]) => path)
    .filter((path) => path.startsWith('/skill-detail?'));
  expect(detailCalls.map((path) => new URLSearchParams(path.split('?')[1]).get('instance_id')))
    .toEqual([loadedId, unloadedId, unloadedId]);
});

it('shows inventory tools and summary for a catalog-only skill without asking the backend', async () => {
  const { apiJson } = await import('../../admin-ui-core');
  vi.mocked(apiJson).mockReset();
  vi.mocked(apiJson).mockImplementation(async (path) => {
    if (path !== '/skills') return { paths: [] };
    return {
      skills: [{
        name: 'catalog-tools',
        dcc_types: ['maya'],
        load_state: 'catalog_only',
        instance_count: 0,
        tools: ['inspect', 'export'],
        summary: 'Inspect and export scenes.',
      }],
    };
  });

  render(<SkillsPanel active search="" updatedAt="" onUpdated={vi.fn()} onError={vi.fn()} t={createTranslator('en')} />);
  fireEvent.click(await screen.findByRole('button', { name: 'catalog-tools' }));

  const dialog = screen.getByRole('dialog');
  expect(within(dialog).getByText('Inspect and export scenes.')).toBeVisible();
  const toolNames = [...dialog.querySelectorAll('.skill-tool-row code')].map((node) => node.textContent);
  expect(toolNames).toEqual(['inspect', 'export']);
  expect(apiJson).not.toHaveBeenCalledWith(expect.stringContaining('/skill-detail'));
});

it('matches English and localized state and adoption words in a non-English UI', async () => {
  const { apiJson } = await import('../../admin-ui-core');
  vi.mocked(apiJson).mockReset();
  vi.mocked(apiJson).mockImplementation(async (path) => {
    if (path !== '/skills') return { paths: [] };
    return {
      skills: [
        { name: 'partial-tools', dcc_type: 'maya', load_state: 'partial', instance_count: 2 },
        {
          name: 'quiet-tools',
          dcc_type: 'maya',
          load_state: 'loaded',
          instance_count: 1,
          adoption: { searched: true, low_adoption: true },
        },
      ],
    };
  });
  const t = createTranslator('zh-CN');
  const names = async (search: string) => {
    const view = render(<SkillsPanel active search={search} updatedAt="" onUpdated={vi.fn()} onError={vi.fn()} t={t} />);
    await screen.findAllByRole('listitem');
    const found = screen.getAllByRole('listitem').map((row) => row.getAttribute('data-skill-name'));
    view.unmount();
    return found;
  };

  expect(await names('partial')).toEqual(['partial-tools']);
  expect(await names('部分已加载')).toEqual(['partial-tools']);
  expect(await names('low adoption')).toEqual(['quiet-tools']);
  expect(await names('低采用')).toEqual(['quiet-tools']);
  expect(await names('已搜索')).toEqual(['quiet-tools']);
});
