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
