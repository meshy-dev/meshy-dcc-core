import '@testing-library/jest-dom/vitest';
import { render, screen, within } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import { normalizeSkillRow } from '../../admin-types';
import { createTranslator } from '../../i18n';
import { SkillInventoryList } from './SkillInventoryList';

it('shows partial load state and counts distinct instances with the same display prefix', () => {
  const skill = normalizeSkillRow({
    name: 'shared-tools',
    dcc_types: ['blender', 'maya'],
    load_state: 'partial',
    instance_count: 2,
    instances: ['deadbeef'],
    instance_details: [
      { id: 'deadbeef-0000-0000-0000-000000000000', prefix: 'deadbeef', dcc_type: 'blender', loaded: true },
      { id: 'deadbeef-0000-0000-0000-000000000001', prefix: 'deadbeef', dcc_type: 'maya', loaded: false },
    ],
  });
  render(<SkillInventoryList skills={[skill]} selected={null} onOpen={vi.fn()} t={createTranslator('en')} />);

  const row = screen.getByRole('listitem');
  expect(within(row).getByText('Partially loaded')).toBeVisible();
  expect(within(row).getByText('Partially loaded')).not.toHaveAttribute('data-variant', 'secondary');
  expect(row).not.toHaveClass('is-unloaded');
  expect(row.querySelector('.skill-inventory-instances-cell strong')).toHaveTextContent(/^2$/);
  expect(row).toHaveTextContent('blender');
  expect(row).toHaveTextContent('maya');
});
