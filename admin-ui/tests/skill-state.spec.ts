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
});
