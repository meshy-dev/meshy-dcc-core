import { expect, test } from '@playwright/test';
import { enableDeveloperDetails, mockAdminApi } from './admin.fixtures';

test('shows catalog availability without a virtual instance', async ({ page }) => {
  await enableDeveloperDetails(page);
  await mockAdminApi(page);
  await page.route('**/admin/api/skills', (route) => route.fulfill({
    json: {
      total: 1,
      loaded: 0,
      unloaded: 0,
      catalog_only: 1,
      skills: [{
        name: 'catalog-tools',
        dcc_types: ['blender', 'maya'],
        load_state: 'catalog_only',
        catalog_only: true,
        instance_count: 0,
        instances: [],
        tools: ['inspect'],
        summary: 'Inspect scenes from the catalog.',
      }],
    },
  }));

  await page.goto('/admin/?panel=skill-paths');
  const row = page.locator('[data-skill-name="catalog-tools"]');
  await expect(row).toContainText('Available in catalog');
  await expect(row).toContainText('blender');
  await expect(row).toContainText('maya');
  await expect(row.locator('.skill-inventory-instances-cell')).toHaveText(/0\s*instances/);
  await expect(row).not.toContainText('00000000');

  await row.getByRole('button', { name: 'catalog-tools', exact: true }).click();
  const detail = page.locator('.skill-detail-panel');
  await expect(detail.locator('.skill-tool-row code')).toHaveText(['inspect']);
  await expect(detail.locator('.skill-detail-description')).toHaveText('Inspect scenes from the catalog.');
});

test('inspects a shared skill on one reporting instance at a time', async ({ page }) => {
  const unloadedId = 'aaaaaaaa-1111-2222-3333-444444444444';
  const loadedId = 'bbbbbbbb-1111-2222-3333-444444444444';
  const requested: (string | null)[] = [];
  await enableDeveloperDetails(page);
  await mockAdminApi(page);
  await page.route('**/admin/api/skills', (route) => route.fulfill({
    json: {
      total: 1,
      loaded: 0,
      partial: 1,
      skills: [{
        name: 'shared-tools',
        dcc_type: 'maya',
        dcc_types: ['maya'],
        load_state: 'partial',
        instance_count: 2,
        instances: ['aaaaaaaa', 'bbbbbbbb'],
        instance_ids: [unloadedId, loadedId],
        instance_details: [
          { id: unloadedId, prefix: 'aaaaaaaa', dcc_type: 'maya', loaded: false },
          { id: loadedId, prefix: 'bbbbbbbb', dcc_type: 'maya', loaded: true },
        ],
        tools: ['inspect'],
      }],
    },
  }));
  await page.route('**/admin/api/skill-detail?*', (route) => {
    const id = new URL(route.request().url()).searchParams.get('instance_id');
    requested.push(id);
    return route.fulfill({
      json: {
        skill: {
          name: 'shared-tools',
          description: `Detail reported by ${id}`,
          dcc_type: 'maya',
          instance_id: id,
          instance_short: id?.slice(0, 8),
          tools: [{ name: 'inspect' }],
          markdown: '# Shared Tools',
        },
        instances: [],
      },
    });
  });

  await page.goto('/admin/?panel=skill-paths');
  const row = page.locator('[data-skill-name="shared-tools"]');
  await expect(row.getByText('Partially loaded')).not.toHaveAttribute('data-variant', 'secondary');
  await row.getByRole('button', { name: 'shared-tools', exact: true }).click();

  const detail = page.locator('.skill-detail-panel');
  await expect(detail.locator('.skill-detail-description')).toHaveText(`Detail reported by ${loadedId}`);
  const picker = detail.getByRole('group', { name: 'Inspect instance' });
  await expect(picker.getByRole('button', { name: /bbbbbbbb/ })).toHaveAttribute('aria-pressed', 'true');

  await picker.getByRole('button', { name: /aaaaaaaa/ }).click();
  await expect(detail.locator('.skill-detail-description')).toHaveText(`Detail reported by ${unloadedId}`);
  expect(requested).toEqual([loadedId, unloadedId]);
});
