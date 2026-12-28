/// The user-facing pages of `meshy-dcc ui`, against the dev-server mocks.
/// Set PRODUCT_SHOTS=<dir> to also save a screenshot of every page and locale.

import { readFile } from 'node:fs/promises';
import path from 'node:path';

import { expect, test, type Page, type Route } from '@playwright/test';

import { SUPPORTED_LOCALES } from '../src/i18n';
import { choose } from './admin.fixtures';

const SHOTS = process.env.PRODUCT_SHOTS;

async function setPlatform(page: Page, platform: 'MacIntel' | 'Win32') {
  await page.addInitScript(value => Object.defineProperty(navigator, 'platform', { value }), platform);
}

async function open(page: Page, panel: string, options: { locale?: string; start?: 'dismissed' | 'shown' } = {}) {
  await page.addInitScript(({ locale, start }) => {
    if (locale) localStorage.setItem('meshy-dcc-admin-locale', locale);
    if (start === 'dismissed') localStorage.setItem('meshy-dcc-ui-start-dismissed', '1');
    else localStorage.removeItem('meshy-dcc-ui-start-dismissed');
  }, { locale: options.locale ?? 'en', start: options.start ?? 'dismissed' });
  await page.setViewportSize({ width: 1280, height: 1000 });
  await page.goto(`/admin/?panel=${panel}`);
  await expect(page.locator('.pd-sidebar')).toBeVisible();
}

/// One `meshy-dcc://import` link waiting for confirmation, a signed-in
/// account, the instances that can import it (one Blender unless the link
/// names a host and instance IDs), and the confirmation the gateway answers
/// for the link. Like the gateway, the mock starts an attempt with a request
/// ID of its own (`attempt-<n>`, never the link's) on the first confirmation
/// and on `new_attempt`, keeps it for later confirmations, and names the job
/// that request ID started. The returned map (request ID to job ID) is for
/// the test's import route to fill.
async function mockLinkImport(
  page: Page,
  link: { dcc?: string; instances?: string[] },
  confirms: Array<Record<string, unknown>> = [],
): Promise<Map<string, string>> {
  const jobs = new Map<string, string>();
  const dcc = link.dcc ?? 'blender';
  const item = {
    id: 'link-item', request_id: 'link-req', dcc_type: dcc, name: 'Hero', region: 'global',
    created_at_unix: 1, expires_at_unix: 4_000_000_000, status: 'pending',
  };
  await page.route('**/admin/api/cloud/auth/status', (route) =>
    route.fulfill({
      json: { ok: true, signed_in: true, source: 'o_auth_store', region: 'global', expired: false, has_refresh_token: true, generation: 1 },
    }));
  await page.route('**/admin/api/pending-imports', (route) => route.fulfill({ json: { ok: true, items: [item] } }));
  await page.route('**/admin/api/pending-imports/link-item/dismiss', (route) =>
    route.fulfill({ json: { ok: true, item: { ...item, status: 'dismissed' } } }));
  let attempts = 0;
  let requestId: string | null = null;
  await page.route('**/admin/api/pending-imports/link-item/confirm', (route) => {
    const body = route.request().postDataJSON() ?? {};
    confirms.push(body);
    if (body.new_attempt || requestId === null) {
      attempts += 1;
      requestId = `attempt-${attempts}`;
    }
    return route.fulfill({
      json: {
        ok: true,
        id: 'link-item',
        import_request: {
          request_id: requestId, dcc_type: dcc, ticket: 'mdt_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG',
          conflict_policy: 'ask', instance_id: body.instance_id,
        },
        job_id: jobs.get(requestId),
      },
    });
  });
  await page.route('**/admin/api/imports/targets', (route) =>
    route.fulfill({
      json: {
        protocol_version: 2,
        instances: (link.instances ?? ['b1e2c3d4-0000-4000-8000-000000000001']).map((id) => ({
          instance_id: id, instance_short: id.slice(0, 8), dcc_type: dcc,
          display_name: dcc === 'blender' ? 'Blender' : 'Painter', host_version: '5.0.1', adapter_version: '0.1.4',
          status: 'available', import_supported: true, unsupported_reason: null, upgrade_command: null,
          import_contract: {
            formats: ['glb', 'fbx', 'obj'], accepts_animation: true, max_file_size_mb: 1024,
            supports_project_open_options: dcc !== 'blender',
          },
        })),
        installed_dccs: [],
        install_commands: [],
      },
    }));
  return jobs;
}

async function shot(page: Page, name: string) {
  if (!SHOTS) return;
  await page.waitForTimeout(300);
  await page.screenshot({ path: path.join(SHOTS, `${name}.png`), fullPage: true });
}

/// One library model, a signed-in account and one instance of `dcc` to send it
/// to, whose import job is `job-lib`. Returns the URLs sent for import.
async function mockLibrarySend(page: Page, dcc: string, name: string): Promise<string[]> {
  const submitted: string[] = [];
  await page.route('**/admin/api/cloud/auth/status', (route) =>
    route.fulfill({ json: { ok: true, signed_in: true, source: 'o_auth_store', region: 'global', expired: false, has_refresh_token: true, generation: 1 } }));
  await page.route('**/admin/api/cloud/library?**', (route) =>
    route.fulfill({ json: { ok: true, data: { items: [{ id: 'task-1', name: 'Sci-fi crate', status: 'SUCCEEDED', model_urls: { glb: 'https://assets.meshy.ai/models/1/crate.glb' } }] } } }));
  await page.route('**/admin/api/imports/targets', (route) =>
    route.fulfill({
      json: {
        protocol_version: 2,
        instances: [{
          instance_id: 'b1e2c3d4-0000-4000-8000-000000000001', instance_short: 'b1e2c3d4', dcc_type: dcc,
          display_name: name, host_version: '5.0.1', adapter_version: '0.1.4',
          status: 'available', import_supported: true, unsupported_reason: null, upgrade_command: null,
          import_contract: { formats: ['glb', 'fbx', 'obj'], accepts_animation: true, max_file_size_mb: 1024, supports_project_open_options: false },
        }],
        installed_dccs: [],
        install_commands: [],
      },
    }));
  await page.route('**/admin/api/cloud/library/resolve-download', (route) =>
    route.fulfill({ json: { ok: true, url: 'https://assets.meshy.ai/models/1/crate.glb', format: 'glb', task_id: 'task-1' } }));
  await page.route('**/admin/api/imports/import', (route) => {
    submitted.push(route.request().postDataJSON().url);
    return route.fulfill({ status: 202, json: { job_id: 'job-lib', request_id: 'req-lib', status: 'running', stage: 'downloading' } });
  });
  return submitted;
}

test.describe('meshy-dcc ui', () => {
  test('the product shell loads every Barlow weight without a remote font service', async ({ page, baseURL }) => {
    const external: string[] = [];
    await page.route('**/*', route => {
      const request = route.request();
      if (['font', 'stylesheet'].includes(request.resourceType()) && new URL(request.url()).origin !== new URL(baseURL!).origin) {
        external.push(request.url());
        return route.abort();
      }
      return route.continue();
    });
    await open(page, 'connectors');
    const heading = page.getByRole('heading', { name: 'Connectors', exact: true });
    await expect(heading).toHaveCSS('font-size', '24px');
    await expect(heading).toHaveCSS('font-weight', '600');
    await expect(heading).toHaveCSS('font-family', /^Barlow,/);
    const weights = await page.evaluate(async () => Promise.all([400, 500, 600].map(async weight => {
      const faces = await document.fonts.load(`${weight} 14px Barlow`);
      return faces.map(face => [face.weight, face.status]);
    })));
    expect(weights).toEqual([[['400', 'loaded']], [['500', 'loaded']], [['600', 'loaded']]]);
    expect(external).toEqual([]);
  });

  test('Settings offers the full Barlow license without an external request', async ({ page }) => {
    await open(page, 'settings');
    const link = page.getByRole('link', { name: 'Barlow font license' });
    await expect(link).toHaveAttribute('href', /^data:text\/plain/);
    const download = page.waitForEvent('download');
    await link.click();
    const file = await download;
    expect(file.suggestedFilename()).toBe('Barlow-OFL.txt');
    const license = await readFile(new URL('../src/assets/fonts/OFL.txt', import.meta.url));
    expect(await readFile(await file.path())).toEqual(license);
  });

  test('the sidebar has the three pages, open apps and the links out', async ({ page }) => {
    await open(page, 'home');
    const nav = page.locator('.pd-sidebar');
    await expect(nav.getByText('DCC Core', { exact: true })).toBeVisible();
    await expect(nav.locator('.pd-status-link, .pd-dot')).toHaveCount(0);
    await expect(nav.getByRole('button', { name: 'Maya shot010.ma' })).toBeVisible();
    for (const label of ['Overview', 'Connectors', 'Skills', 'Agents', 'Settings']) {
      await expect(nav.getByRole('button', { name: label, exact: true })).toBeVisible();
    }
    await expect(nav.getByRole('link', { name: /Docs/ })).toHaveAttribute('href', 'https://docs.meshy.ai/en/webapp/plugins/meshy-dcc/introduction');
    await expect(nav.getByRole('link', { name: /Official Website/ })).toHaveAttribute('href', 'https://www.meshy.ai');
    // Developer pages stay hidden until Settings turns them on.
    await expect(nav.getByRole('button', { name: 'Developer' })).toHaveCount(0);
    await nav.getByRole('button', { name: 'Settings', exact: true }).click();
    const service = page.locator('section[aria-labelledby="pd-core"]');
    await expect(service).toContainText('Running');
    await expect(service).toContainText('0.17.38-dev');
    await expect(service).toContainText('Local');
  });

  test('overview shows the core service, open apps and what is installed', async ({ page }) => {
    await open(page, 'home');
    await expect(page.getByRole('heading', { name: 'Meshy DCC Core', level: 1 })).toBeVisible();
    await expect(page.getByText('Local gateway', { exact: true })).toBeVisible();
    await expect(page.getByText('Network access off')).toBeVisible();
    await expect(page.getByText('Stops 30 s after the last app closes')).toBeVisible();
    await expect(page.getByText('Blender connector')).toBeVisible();
    await expect(page.locator('.pd-installed-in')).toContainText('Claude Code');
    await expect(page.getByRole('row').filter({ hasText: 'Maya' })).toContainText('Ready');
    await expect(page.getByRole('row').filter({ hasText: 'Houdini' })).toContainText('Starting');
    await shot(page, 'overview-en');
  });

  test('a gateway with its idle timer disabled keeps running without the persist flag', async ({ page }) => {
    await page.route('**/admin/api/health', async (route) => {
      const health = await (await route.fetch()).json();
      await route.fulfill({ json: { ...health, service: { ...health.service, persist: false, idle_timeout_secs: 0 } } });
    });
    await open(page, 'home');
    await expect(page.getByText('Keeps running when apps close')).toBeVisible();
  });

  test('get started lists three steps and can be closed', async ({ page }) => {
    // No successful call yet, so step 3 is open and the checklist shows.
    await page.route('**/admin/api/stats?range=all', (route) =>
      route.fulfill({ json: { range: 'all', total_calls: 0, successful_calls: 0, success_rate: 0 } }));
    await open(page, 'home', { start: 'shown' });
    await expect(page.getByRole('heading', { name: 'Welcome to Meshy DCC Core' })).toBeVisible();
    await expect(page.locator('.pd-step')).toHaveCount(3);
    await shot(page, 'get-started-en');
    await page.getByRole('button', { name: 'Go to overview' }).click();
    await expect(page.getByRole('heading', { name: 'Meshy DCC Core', level: 1 })).toBeVisible();
    await page.getByRole('button', { name: 'Show getting started' }).click();
    await expect(page.locator('.pd-step')).toHaveCount(3);
  });

  test('a connector link focuses a card and opens its project form without installing', async ({ page }) => {
    let installs = 0;
    const actions: unknown[] = [];
    await page.route('**/admin/api/connectors/activity', (route) => {
      actions.push(route.request().postDataJSON());
      return route.fulfill({ json: { ok: true } });
    });
    await page.route('**/admin/api/connectors/install', (route) => { installs++; return route.abort(); });
    await page.setViewportSize({ width: 1050, height: 330 });
    await page.goto('/admin/?tab=connectors&dcc=godot');
    const card = page.locator('.pd-list li[aria-current="true"]');
    await expect(card).toContainText('Godot');
    await expect(card).toBeInViewport();
    await expect(card.getByRole('textbox')).toBeFocused();
    await expect.poll(() => page.locator('main').evaluate((main) => main.scrollTop)).toBeGreaterThan(0);
    await expect(page.getByRole('searchbox')).toHaveValue('');
    await expect(page.locator('.pd-list li').filter({ hasText: 'Blender' })).toBeVisible();
    await card.getByRole('textbox').fill('/private/project');
    await card.getByRole('button', { name: 'Cancel' }).click();
    await expect.poll(() => actions).toEqual([
      { dcc_type: 'godot', outcome: 'form_opened' },
      { dcc_type: 'godot', outcome: 'form_cancelled' },
    ]);
    expect(installs).toBe(0);
  });

  test('a connector link offers a recent project and installs only on click', async ({ page }) => {
    await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: { instances: [] } }));
    const requests: unknown[] = [];
    await page.route('**/admin/api/connectors/unity/projects', (route) => route.fulfill({ json: {
      dcc_type: 'unity', projects: [{
        path: '/Games/Island', name: 'Island', engine_version: '6000.4.10f1', last_modified_unix: 1,
        installed: false, installed_version: null, source: 'unity_hub',
      }],
    } }));
    await page.route('**/admin/api/connectors/install', (route) => {
      requests.push(route.request().postDataJSON());
      return route.fulfill({ json: { status: 'partial', adapter_version: '0.1.0' } });
    });
    await open(page, 'connectors&dcc=unity');
    const row = page.locator('.pd-recent-row');
    await expect(row).toContainText('Island');
    await expect(row).toContainText('6000.4.10f1');
    expect(requests).toEqual([]);
    await expect(row).toHaveRole('button');
    await expect(row).toHaveAccessibleName(/Island.*\/Games\/Island.*Install/);
    await row.press('Enter');
    await expect(row).toHaveCount(0);
    await expect(page.locator('.pd-list li[aria-current]')).toContainText('Restart Unity if it is open');
    expect(requests).toEqual([{ dcc_type: 'unity', project: '/Games/Island' }]);
  });

  test('checking again refreshes the connector catalog and updates the selected project', async ({ page }) => {
    await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: { instances: [] } }));
    let latest = '0.1.0';
    let installed = '0.1.0';
    await page.route('**/v1/update/check**', (route) => route.fulfill({ json: { update_available: false } }));
    await page.route('**/admin/api/connectors', (route) => route.fulfill({ json: {
      dcc_types: [{ dcc_type: 'unity', adapters: [{ version: latest, per_project: true, catalog_install_available: true }] }],
      installed: [{ dcc_type: 'unity', adapter_version: installed, project: '/demo' }],
    } }));
    const requests: unknown[] = [];
    await page.route('**/admin/api/connectors/install', (route) => {
      requests.push(route.request().postDataJSON());
      installed = latest;
      return route.fulfill({ json: { status: 'partial', adapter_version: installed } });
    });
    await open(page, 'home');
    await expect(page.locator('.pd-installed')).toContainText('Everything is up to date');
    latest = '0.1.1';
    await page.getByRole('button', { name: 'Check for updates' }).click();
    const panel = page.locator('.pd-installed');
    await expect(panel).toContainText('0.1.0 → 0.1.1');
    await expect(panel).not.toContainText('Everything is up to date');
    await panel.getByRole('button', { name: /Update .*demo/ }).click();
    await expect(panel).toContainText('Unity connector 0.1.1 installed');
    expect(requests).toEqual([{ dcc_type: 'unity', project: '/demo' }]);
  });

  test('a connector update on Overview preserves the project when the app path is required', async ({ page }) => {
    await setPlatform(page, 'MacIntel');
    await page.route('**/admin/api/connectors', (route) => route.fulfill({ json: {
      dcc_types: [{ dcc_type: 'godot', adapters: [{ version: '0.1.5', per_project: true, catalog_install_available: true }] }],
      installed: [{ dcc_type: 'godot', adapter_version: '0.1.4', project: '/game' }],
    } }));
    const sent: unknown[] = [];
    await page.route('**/admin/api/connectors/install', (route) => {
      const body = route.request().postDataJSON();
      sent.push(body);
      return route.fulfill({ json: body.dcc_path ? { status: 'partial', adapter_version: '0.1.5' }
        : { status: 'failed', error: { code: 'DCC_PATH_REQUIRED' } } });
    });
    await page.route('**/admin/api/pick-path', (route) => {
      expect(route.request().postDataJSON()).toEqual({ dcc_type: 'godot', mode: 'app' });
      return route.fulfill({ json: { ok: true, cancelled: false, path: '/apps/Godot.app' } });
    });
    await open(page, 'home');
    const panel = page.locator('.pd-installed');
    await panel.getByRole('button', { name: /Update .*game/ }).click();
    await panel.getByRole('button', { name: 'Choose app…' }).click();
    await expect(panel.getByRole('textbox')).toHaveValue('/apps/Godot.app');
    await panel.getByRole('button', { name: 'Install', exact: true }).click();
    await expect(panel).toContainText('Godot connector 0.1.5 installed');
    expect(sent).toEqual([{ dcc_type: 'godot', project: '/game' }, { dcc_type: 'godot', project: '/game', dcc_path: '/apps/Godot.app' }]);
  });

  test('the banner updates only the chosen project and preserves it when the app path is missing', async ({ page }) => {
    await setPlatform(page, 'MacIntel');
    await page.route('**/admin/api/imports/targets', (route) => route.fulfill({ json: {
      instances: [{ dcc_type: 'godot', adapter_version: '0.1.3', unsupported_reason: 'adapter_upgrade_required' }],
    } }));
    await page.route('**/admin/api/connectors', (route) => route.fulfill({ json: {
      dcc_types: [{ dcc_type: 'godot', adapters: [{ version: '0.1.5', per_project: true, catalog_install_available: true }] }],
      installed: [{ dcc_type: 'godot', adapter_version: '0.1.4', project: '/other' }],
    } }));
    const sent: unknown[] = [];
    await page.route('**/admin/api/connectors/install', (route) => {
      const body = route.request().postDataJSON();
      sent.push(body);
      return route.fulfill({ json: body.dcc_path ? { status: 'partial', adapter_version: '0.1.5' }
        : { status: 'failed', error: { code: 'DCC_PATH_REQUIRED' } } });
    });
    await open(page, 'home');
    const banner = page.locator('.pd-upgrade');
    await expect(banner.getByTitle('/other').first()).toContainText('other');
    await expect(banner.getByRole('button', { name: 'Choose another folder…' })).toBeVisible();
    await banner.getByRole('button', { name: 'Update other' }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toContainText('/other');
    await dialog.getByRole('button', { name: 'Continue' }).click();
    await banner.getByRole('textbox', { name: 'Where Godot is installed' }).fill('/apps/Godot');
    await banner.getByRole('button', { name: 'Install', exact: true }).click();
    await dialog.getByRole('button', { name: 'Continue' }).click();
    await expect(banner).toContainText('Godot connector 0.1.5 installed');
    expect(sent).toEqual([{ dcc_type: 'godot', project: '/other' }, { dcc_type: 'godot', project: '/other', dcc_path: '/apps/Godot' }]);
  });

  test('an old running connector prompts before updating and can be declined', async ({ page }) => {
    await page.route('**/admin/api/imports/targets', (route) => route.fulfill({ json: {
      instances: [{ dcc_type: 'blender', adapter_version: '0.0.9', unsupported_reason: 'adapter_upgrade_required' }],
    } }));
    let installs = 0;
    await page.route('**/admin/api/connectors/install', (route) => { installs++; return route.abort(); });
    await open(page, 'home', { start: 'shown' });
    const banner = page.locator('.pd-banner').filter({ hasText: 'Blender' });
    await expect(banner).toContainText('Restart Blender');
    await banner.getByRole('button', { name: 'Update', exact: true }).click();
    const dialog = page.getByRole('dialog');
    await expect(dialog).toContainText('Restart Blender');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    await expect(dialog).toHaveCount(0);
    expect(installs).toBe(0);
  });

  test('connectors are grouped and a per-project connector asks for the folder', async ({ page }) => {
    await setPlatform(page, 'MacIntel');
    await open(page, 'connectors');
    const list = page.locator('.pd-list');
    const installed = page.getByRole('region', { name: 'Installed', exact: true });
    await expect(installed.getByRole('heading', { name: 'Blender' })).toBeVisible();
    const unity = installed.locator('li').filter({ hasText: 'Unity' });
    await expect(unity.locator('.pd-project-row')).toHaveCount(1);
    await expect(unity.locator('.pd-project-row')).toContainText('/Users/demo/Projects/Racer');
    await expect(page.locator('.pd-chips')).toContainText('Cinema 4D');
    await expect(list.locator('li').filter({ hasText: 'Maya' })).toContainText('Experimental');
    await expect(list.locator('.pd-tag, .pd-btn.primary')).toHaveCount(0);
    await shot(page, 'connectors-en');

    const godot = list.locator('li').filter({ hasText: 'Godot' });
    await godot.getByRole('button', { name: 'Choose project' }).click();
    await expect(godot.locator('.pd-btn.primary')).toHaveCount(1);
    await godot.getByPlaceholder('Full path of the project folder').fill('/Users/demo/Projects/Platformer');
    await godot.getByRole('button', { name: 'Install', exact: true }).click();
    await expect(godot.getByRole('status')).toContainText('Godot connector 0.1.0 installed');

    await page.getByRole('searchbox', { name: 'Search connectors' }).fill('cinema');
    await expect(list).toHaveCount(0);
    await expect(installed).toHaveCount(0);
    await expect(page.locator('.pd-chips li')).toHaveText(['Cinema 4D']);
    await expect(page.locator('.pd-chips img, .pd-chips button')).toHaveCount(0);
  });

  test('connector actions give distinct feedback on hover and press', async ({ page }) => {
    await page.route('**/admin/api/connectors', async route => {
      const catalog = await (await route.fetch()).json();
      await route.fulfill({ json: { ...catalog, installed: [] } });
    });
    await open(page, 'connectors');
    const godot = page.locator('.pd-connector').filter({ hasText: 'Godot' });
    for (const name of ['Choose project', 'Cancel']) {
      const button = godot.getByRole('button', { name, exact: true });
      await page.mouse.move(0, 0);
      await expect(button).toBeEnabled();
      const background = () => button.evaluate(el => getComputedStyle(el).backgroundColor);
      const initial = await background();
      await button.hover();
      const hovered = await background();
      expect(hovered).not.toEqual(initial);
      await page.mouse.down();
      const pressed = await background();
      await page.mouse.up();
      expect([initial, hovered]).not.toContain(pressed);
    }
    await expect(godot.locator('.pd-project-form')).toHaveCount(0);
  });

  test('connector search filters all groups and only one project form opens', async ({ page }) => {
    const requests: unknown[] = [];
    await page.route('**/admin/api/connectors', async route => {
      const catalog = await (await route.fetch()).json();
      await route.fulfill({ json: { ...catalog, installed: [{ dcc_type: 'blender', adapter_version: '0.1.0' }] } });
    });
    await page.route('**/admin/api/connectors/install', route => {
      requests.push(route.request().postDataJSON());
      return route.abort();
    });
    await open(page, 'connectors');
    const search = page.getByRole('searchbox');
    await search.fill('  ER ');
    for (const [section, name] of [['Installed', 'Blender'], ['Available', 'Substance 3D Painter'], ['Coming soon', 'Substance 3D Designer']]) {
      const group = page.getByRole('region', { name: section, exact: true });
      await expect(group).toContainText(name);
      await expect(group).not.toContainText(/Unity|Godot|Photoshop/);
    }
    await search.fill('Godot');
    await expect(page.getByRole('region', { name: 'Installed', exact: true })).toHaveCount(0);
    await expect(page.locator('.pd-list li')).toHaveCount(1);
    await search.clear();
    const host = (name: string) => page.locator('.pd-list li').filter({ has: page.getByRole('heading', { name }) });
    await host('Godot').getByRole('button', { name: 'Choose project' }).click();
    await expect(host('Godot').getByRole('textbox')).toBeFocused();
    await host('Unreal Engine').getByRole('button', { name: 'Choose project' }).click();
    await expect(host('Godot').getByRole('textbox')).toHaveCount(0);
    await expect(host('Unreal Engine').getByRole('textbox')).toBeFocused();
    await expect(page.locator('.pd-connectors .pd-btn.primary')).toHaveCount(1);
    await host('Unreal Engine').getByRole('button', { name: 'Cancel' }).click();
    await expect(page.locator('.pd-project-form')).toHaveCount(0);
    expect(requests).toEqual([]);
  });

  test('installed project paths are available without a hover at phone width', async ({ page }) => {
    await open(page, 'connectors');
    await page.setViewportSize({ width: 390, height: 844 });
    const project = page.locator('.pd-project-row').filter({ hasText: 'Racer' });
    await project.locator('summary').press('Enter');
    await expect(project.getByText('/Users/demo/Projects/Racer', { exact: true }).filter({ visible: true })).toBeVisible();
    await project.locator('summary').press('Enter');
    await expect(project.locator('details')).not.toHaveAttribute('open');
    await expect(page.locator('.pd-project-form, dialog[open]')).toHaveCount(0);
  });

  test('a project path stays readable beside version and reinstall controls on a phone', async ({ page }) => {
    const project = '/Games/Environment studies/Work in progress/Island Quest';
    await page.route('**/admin/api/connectors/godot/projects', route => route.fulfill({ json: {
      projects: [{ name: 'Island Quest', path: project, engine_version: '4.4', installed: true, installed_version: '0.1.5' }],
    } }));
    await open(page, 'connectors&dcc=godot');
    await page.setViewportSize({ width: 390, height: 844 });
    const row = page.locator('.pd-recent-row');
    await expect(row).toHaveAccessibleName(/Island Quest.*4\.4.*Installed v0\.1\.5.*Reinstall/);
    const label = row.getByText(project, { exact: true });
    await expect(label).toBeVisible();
    const [line, button] = await Promise.all([label.boundingBox(), row.boundingBox()]);
    expect(line!.width).toBeGreaterThan(button!.width / 2);
    expect(line!.x + line!.width).toBeLessThanOrEqual(button!.x + button!.width);
  });

  test('retrying a known failure sends a second install only on request', async ({ page }) => {
    const requests: unknown[] = [];
    await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: { instances: [] } }));
    await page.route('**/admin/api/connectors/install', route => {
      requests.push(route.request().postDataJSON());
      return route.fulfill({ json: requests.length === 1
        ? { status: 'failed', error: { code: 'INSTALL_FAILED', message: 'file in use' } }
        : { status: 'ok', adapter_version: '0.1.5' } });
    });
    await open(page, 'connectors&dcc=maya');
    const maya = page.locator('.pd-list li[aria-current]');
    await maya.getByRole('button', { name: 'Install', exact: true }).click();
    await expect(maya.getByRole('status')).toContainText('close Maya');
    await maya.locator('summary').click();
    await expect(maya.locator('pre')).toHaveText('file in use');
    expect(requests).toEqual([{ dcc_type: 'maya' }]);
    await maya.getByRole('button', { name: 'Retry', exact: true }).click();
    await expect(maya.getByRole('status')).toContainText('Maya connector 0.1.5 installed');
    expect(requests).toEqual([{ dcc_type: 'maya' }, { dcc_type: 'maya' }]);
  });

  test('an app the CLI cannot find asks for its location', async ({ page }) => {
    await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: { instances: [] } }));
    await page.route('**/admin/api/connectors', async (route) => {
      const body = await (await route.fetch()).json();
      body.installed = body.installed.filter((r: { dcc_type: string }) => r.dcc_type !== 'blender');
      return route.fulfill({ json: body });
    });
    const sent: Record<string, unknown>[] = [];
    await page.route('**/admin/api/connectors/install', (route) => {
      const body = route.request().postDataJSON();
      sent.push(body);
      return route.fulfill({ json: body.dcc_path
        ? { status: 'partial', dcc_type: 'blender', adapter_version: '0.1.0' }
        : { status: 'failed', dcc_type: 'blender', adapter_version: '0.1.0', error: { code: 'DCC_PATH_REQUIRED', message: 'blender was not found' } } });
    });
    await setPlatform(page, 'MacIntel');
    await open(page, 'connectors');
    const blender = page.locator('.pd-list li').filter({ hasText: 'Blender' });
    await blender.getByRole('button', { name: 'Install', exact: true }).click();
    await expect(blender.getByRole('status')).toContainText('Blender was not found where it is usually installed');
    await blender.getByPlaceholder('Full path, for example /Applications/Blender.app').fill('/Applications/Blender.app');
    await blender.getByRole('button', { name: 'Install', exact: true }).last().click();
    await expect(blender.getByRole('status')).toContainText('Blender connector 0.1.0 installed');
    expect(sent).toEqual([{ dcc_type: 'blender' }, { dcc_type: 'blender', dcc_path: '/Applications/Blender.app' }]);
  });

  test('skills show what each instance loaded and where the user\'s own skills stand', async ({ page }) => {
    // Own the reload round trip so the result does not depend on earlier runs.
    let reloaded = false;
    await page.route('**/admin/api/skill-library/reload', (route) => {
      reloaded = true;
      return route.fulfill({ json: { ok: true, reloaded: 1, failed: 0, instances: [{ instance_id: 'maya-1234567890', dcc_type: 'maya' }] } });
    });
    await page.route('**/admin/api/skill-library', async (route) => {
      const response = await route.fetch();
      const body = await response.json();
      const state = reloaded ? 'active' : 'pending';
      body.folders[0].skills = body.folders[0].skills.map((skill: { name: string; state: string }) =>
        (skill.name === 'my-cleanup' ? { ...skill, state } : skill));
      return route.fulfill({ response, json: body });
    });
    await open(page, 'skills');

    const card = page.locator('.pd-skill-instance');
    await expect(card).toContainText('shot010.ma');
    await expect(card).toContainText('2 loaded, 6 available');
    await expect(card.locator('.pd-chips li')).toHaveText(['maya-scene', 'my-shot-setup']);

    const all = page.locator('section', { has: page.getByRole('heading', { name: 'All skills' }) });
    await expect(all.locator('.pd-list li').first()).toContainText('my-shot-setup');
    await expect(all.locator('.pd-list li').filter({ hasText: 'maya-scene' })).toContainText('Loaded');
    await all.getByRole('button', { name: 'Mine 1' }).click();
    await expect(all.locator('.pd-list li')).toHaveCount(1);

    const folder = page.locator('.pd-skill-folder').first();
    await expect(folder).toContainText('Maya default folder');
    await expect(folder.locator('li').filter({ hasText: 'maya-render' })).toContainText('Same name as a built-in skill');
    await expect(folder.locator('li').filter({ hasText: 'my-cleanup' })).toContainText('Waiting for reload');
    await expect(page.locator('.pd-prompt')).toContainText('~/.meshy-dcc/maya/skills');
    await expect(page.getByRole('heading', { name: 'Get more skills' })).toBeVisible();
    await shot(page, 'skills-en');

    await page.getByRole('button', { name: 'Reload in open apps' }).click();
    await expect(page.getByRole('status')).toContainText('Instances updated: 1');
    await expect(folder.locator('li').filter({ hasText: 'my-cleanup' })).toContainText('In use');

    const input = page.getByPlaceholder('Full path of another folder');
    await input.fill('team/skills');
    await page.getByRole('button', { name: 'Add folder' }).click();
    await expect(page.getByRole('status')).toContainText('Enter the full path of a folder that exists.');
    await input.fill('/Volumes/Team/skills');
    await page.getByRole('button', { name: 'Add folder' }).click();
    const added = page.locator('.pd-skill-folder').filter({ hasText: '/Volumes/Team/skills' });
    await expect(added).toContainText('Added folder');
    await added.getByRole('button', { name: 'Remove' }).click();
    await expect(added).toHaveCount(0);
  });

  test('agents found on this computer switch the skill on and off', async ({ page }) => {
    await open(page, 'agents');
    await expect(page.locator('.pd-agent-card').filter({ hasText: 'Codex' })).toContainText('shared with Cline, Warp, Zed');
    const cursor = page.getByRole('switch', { name: 'Meshy DCC skill for Cursor' });
    const before = await cursor.getAttribute('aria-checked');
    await cursor.click();
    await expect(cursor).toHaveAttribute('aria-checked', before === 'true' ? 'false' : 'true');
    const copilot = page.locator('.pd-agent-grid li').filter({ hasText: 'GitHub Copilot' });
    await expect(copilot).toBeVisible();
    await copilot.locator('summary').press('Enter');
    await expect(copilot.locator('.pd-agent-path')).toBeVisible();
    await expect(copilot.locator('.pd-agent-path')).toContainText('skills');
    await copilot.locator('summary').press('Enter');
    await expect(copilot.locator('.pd-agent-path')).toBeHidden();
    await expect(page.locator('.pd-code').last()).toContainText('meshy-dcc agent-skill --dir');
    await shot(page, 'agents-en');
  });

  test('a long agent path does not widen the page in a narrow window', async ({ page }) => {
    await open(page, 'agents');
    await page.setViewportSize({ width: 600, height: 900 });
    await expect(page.locator('.pd-agent-card').filter({ hasText: 'Codex' })).toBeVisible();
    const overflow = await page.locator('main').evaluate((main) => main.scrollWidth - main.clientWidth);
    expect(overflow).toBeLessThanOrEqual(1);
  });

  test('the daily update check is a saved setting', async ({ page }) => {
    let saved: unknown = null;
    let checks = 0;
    await page.route('**/admin/api/settings', (route) => {
      if (route.request().method() === 'PUT') saved = route.request().postDataJSON();
      return route.fulfill({ json: { update_check: saved === null } });
    });
    await page.route('**/v1/update/check**', (route) => {
      checks += 1;
      return route.fulfill({ json: { update_available: false, current_version: '0.2.0', latest_version: '0.2.0' } });
    });
    await open(page, 'settings');
    const daily = page.getByRole('switch', { name: 'Check for updates once a day' });
    await expect(daily).toHaveAttribute('aria-checked', 'true');
    await expect.poll(() => checks).toBe(1);
    await daily.click();
    await expect(daily).toHaveAttribute('aria-checked', 'false');
    expect(saved).toEqual({ update_check: false });
  });

  test('usage telemetry: a banner until answered, then a switch in Settings', async ({ page }) => {
    const puts: Record<string, unknown>[] = [];
    let state: Record<string, unknown> = {
      update_check: true,
      telemetry: true,
      telemetry_off_reason: null,
      telemetry_notice: true,
      telemetry_docs: 'https://docs.meshy.ai/en/webapp/plugins/meshy-dcc/telemetry',
    };
    await page.route('**/admin/api/settings', (route) => {
      if (route.request().method() === 'PUT') {
        const body = route.request().postDataJSON() as Record<string, unknown>;
        puts.push(body);
        state = { ...state, ...('telemetry' in body ? { telemetry: body.telemetry } : {}), telemetry_notice: false };
      }
      return route.fulfill({ json: state });
    });
    await open(page, 'home');
    const banner = page.getByRole('status').filter({ hasText: 'anonymous, aggregate usage statistics' });
    await expect(banner).toBeVisible();
    await expect(banner.getByRole('link', { name: 'What is sent' })).toHaveAttribute('href', /meshy-dcc\/telemetry$/);
    await shot(page, 'telemetry-banner-en');
    await banner.getByRole('button', { name: 'OK' }).click();
    await expect(banner).toHaveCount(0);

    await page.locator('.pd-sidebar').getByRole('button', { name: 'Settings', exact: true }).click();
    const toggle = page.getByRole('switch', { name: 'Send anonymous usage statistics' });
    await expect(toggle).toHaveAttribute('aria-checked', 'true');
    await toggle.click();
    await expect(toggle).toHaveAttribute('aria-checked', 'false');
    expect(puts).toEqual([{ telemetry_notice_seen: true }, { telemetry: false }]);

    // An environment override (DO_NOT_TRACK, CI, ...) wins and locks the switch.
    state = { ...state, telemetry: true, telemetry_off_reason: 'DO_NOT_TRACK' };
    await page.reload();
    await expect(page.getByText('Turned off on this computer by DO_NOT_TRACK.')).toBeVisible();
    await expect(toggle).toHaveAttribute('aria-checked', 'false');
    await expect(toggle).toBeDisabled();
  });

  /// Mocks a gateway on `version` that offers 0.2.2. `/admin/api/update` is
  /// answered by `onUpdate`; health fails `restartingFor` times after it.
  async function mockUpdate(page: Page, onUpdate: () => { status: number; json: unknown }) {
    const state = { version: '0.2.1', restartingFor: 0, updates: 0 };
    await page.route('**/admin/api/settings', (route) => route.fulfill({ json: { update_check: true } }));
    await page.route('**/v1/update/check**', (route) => route.fulfill({
      json: { update_available: state.version !== '0.2.2', current_version: state.version, latest_version: '0.2.2' },
    }));
    await page.route('**/admin/api/health', async (route) => {
      if (state.restartingFor > 0) {
        state.restartingFor -= 1;
        return route.abort('connectionrefused');
      }
      const health = await (await route.fetch()).json();
      return route.fulfill({ json: { ...health, version: state.version } });
    });
    await page.route('**/admin/api/update', (route) => {
      state.updates += 1;
      return route.fulfill(onUpdate());
    });
    return state;
  }

  test('update now restarts the core service and reloads on the new version', async ({ page }) => {
    const state = await mockUpdate(page, () => {
      state.version = '0.2.2';
      state.restartingFor = 2;
      return { status: 202, json: { ok: true, status: 'restarting', target_version: '0.2.2' } };
    });
    await open(page, 'home');
    const versionTile = page.locator('.pd-tile').filter({ hasText: 'Version' });
    await expect(versionTile).toContainText('0.2.1');
    await expect(page.locator('.pd-installed-foot')).toContainText('Meshy DCC Core 0.2.2 is available');
    await page.getByRole('button', { name: 'Update now' }).click();
    // The page reloads once the gateway answers as 0.2.2.
    await expect(versionTile).toContainText('0.2.2', { timeout: 15_000 });
    await expect(page.getByRole('button', { name: 'Update now' })).toHaveCount(0);
    expect(state.updates).toBe(1);
  });

  test('a failed update says why and changes nothing', async ({ page }) => {
    const state = await mockUpdate(page, () => ({
      status: 502,
      json: { ok: false, error: 'update_failed', message: 'the download failed its checksum' },
    }));
    await open(page, 'home');
    await page.getByRole('button', { name: 'Update now' }).click();
    await expect(page.locator('.pd-installed-foot')).toContainText('Update failed: the download failed its checksum');
    await expect(page.locator('.pd-tile').filter({ hasText: 'Version' })).toContainText('0.2.1');
    await expect(page.getByRole('button', { name: 'Update now' })).toBeEnabled();
    expect(state.updates).toBe(1);
  });

  test('a problem report is previewed first, and only that text can be sent', async ({ page }) => {
    const calls: { summary: string; send: boolean }[] = [];
    await page.route('**/admin/api/report', (route) => {
      calls.push(route.request().postDataJSON());
      return route.fallback();
    });
    await open(page, 'settings');
    await page.getByRole('button', { name: /Report a problem/ }).click();
    const text = page.getByLabel('What happened?');
    const preview = page.getByRole('button', { name: 'Preview' });
    const send = page.getByRole('button', { name: 'Send', exact: true });
    await expect(preview).toBeDisabled();
    await expect(send).toBeDisabled();

    await text.fill('Blender import failed');
    await expect(page.getByText('21 / 4000')).toBeVisible();
    await expect(send).toBeDisabled();
    await preview.click();
    await expect(page.locator('.pd-report-payload pre')).toContainText('"schema": "meshy-dcc.report.v1"');
    await expect(page.locator('.pd-report-payload summary')).toContainText('KB');
    await expect(send).toBeEnabled();
    await shot(page, 'report-en');

    await text.fill('Blender import failed again');
    await expect(send).toBeDisabled();
    await expect(page.locator('.pd-report-payload')).toHaveCount(0);
    await preview.click();
    await expect(send).toBeEnabled();
    await send.click();
    await expect(page.getByRole('status')).toContainText('Report ID: 20261027T031500Z-1a2b3c4d');
    await expect(page.getByRole('link', { name: 'View reported problems' })).toHaveAttribute('href', /label%3Auser-report$/);
    await expect(send).toBeDisabled();
    expect(calls).toEqual([
      { summary: 'Blender import failed', send: false },
      { summary: 'Blender import failed again', send: false },
      { summary: 'Blender import failed again', send: true },
    ]);

    await page.locator('main').getByRole('button', { name: 'Settings', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();

    // Settings in the sidebar leaves the report view too.
    await page.getByRole('button', { name: /Report a problem/ }).click();
    await page.locator('.pd-sidebar').getByRole('button', { name: 'Settings', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();
  });

  test('a link import that was cancelled is sent again as a new import', async ({ page }) => {
    const submitted: string[] = [];
    const resolved: string[] = [];
    const jobs = await mockLinkImport(page, {});
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      submitted.push(body.request_id);
      jobs.set(body.request_id, `job-${submitted.length}`);
      return route.fulfill({
        status: 202,
        json: { job_id: `job-${submitted.length}`, request_id: body.request_id, status: 'running', stage: 'downloading' },
      });
    });
    await page.route('**/admin/api/imports/jobs/job-1', (route) =>
      route.fulfill({
        json: resolved.length > 0
          ? { job_id: 'job-1', request_id: 'attempt-1', status: 'error', stage: 'awaiting_resolution', code: 'cancelled', duration_ms: 5 }
          : {
            job_id: 'job-1', request_id: 'attempt-1', status: 'needs_action', stage: 'awaiting_resolution', duration_ms: 5,
            code: 'project_open', message: 'A project is open.', details: { dirty: true, allowed_policies: ['import_resource'] },
          },
      }));
    await page.route('**/admin/api/imports/jobs/job-1/resolve', (route) => {
      resolved.push(route.request().postDataJSON().conflict_policy);
      return route.fulfill({
        json: { job_id: 'job-1', request_id: 'attempt-1', status: 'error', stage: 'awaiting_resolution', code: 'cancelled', duration_ms: 5 },
      });
    });
    await page.route('**/admin/api/imports/jobs/job-2', (route) =>
      route.fulfill({
        json: {
          job_id: 'job-2', status: 'ok', stage: 'completed', duration_ms: 5, request_id: submitted[1],
          readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [] },
        },
      }));

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    const alert = card.locator('.pd-pending-alert');
    await expect(alert.getByRole('button', { name: 'Import as Resource' })).toBeVisible();
    await expect(alert.getByRole('button', { name: 'Close & New Project' })).toHaveCount(0);
    await alert.getByRole('button', { name: 'Cancel' }).click();
    await expect(alert).toHaveCount(0);
    expect(resolved).toEqual(['cancel']);

    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('Imported “Hero” into Blender')).toBeVisible();
    expect(submitted).toEqual(['attempt-1', 'attempt-2']);
  });

  for (const [route, code] of [['the first job', 'outcome_unknown'], ['a resolved project conflict', 'readback_empty']] as const) {
    test(`a link import that may have reached the scene is sent again only on request (${route})`, async ({ page }) => {
      const submitted: string[] = [];
      let resolved = false;
      const jobs = await mockLinkImport(page, {});
      await page.route('**/admin/api/imports/import', (route) => {
        const body = route.request().postDataJSON();
        submitted.push(body.request_id);
        const jobId = body.request_id === 'attempt-1' ? 'job-1' : 'job-new';
        jobs.set(body.request_id, jobId);
        return route.fulfill({
          status: 202,
          json: { job_id: jobId, request_id: body.request_id, status: 'running', stage: 'downloading' },
        });
      });
      const ended = {
        job_id: 'job-1', request_id: 'attempt-1', status: 'error', stage: 'importing', duration_ms: 5,
        code, message: 'Blender did not answer in time.',
      };
      const waiting = {
        job_id: 'job-1', request_id: 'attempt-1', status: 'needs_action', stage: 'awaiting_resolution', duration_ms: 5,
        code: 'project_open', message: 'A project is open.', details: { allowed_policies: ['import_resource'] },
      };
      await page.route('**/admin/api/imports/jobs/job-1', (route) =>
        route.fulfill({ json: code === 'outcome_unknown' || resolved ? ended : waiting }));
      await page.route('**/admin/api/imports/jobs/job-new', (route) =>
        route.fulfill({
          json: {
            job_id: 'job-new', request_id: submitted[1], status: 'ok', stage: 'completed', duration_ms: 5,
            readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [] },
          },
        }));
      await page.route('**/admin/api/imports/jobs/job-1/resolve', (route) => {
        resolved = true;
        return route.fulfill({
          status: 202,
          json: { job_id: 'job-1', request_id: 'attempt-1', status: 'running', stage: 'importing' },
        });
      });

      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      if (code === 'readback_empty') {
        await card.locator('.pd-pending-alert').getByRole('button', { name: 'Import as Resource' }).click();
      }
      await expect(card.getByText('Blender did not answer in time.')).toBeVisible();
      await expect(card.getByText('may still be importing', { exact: false })).toBeVisible();

      // Confirming again would only find that job; an explicit retry is a
      // new import.
      await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeDisabled();
      await card.getByRole('button', { name: 'Not in Blender? Import again' }).click();
      await expect(card.getByText('Imported “Hero” into Blender')).toBeVisible();
      expect(submitted).toEqual(['attempt-1', 'attempt-2']);
    });
  }

  test('a reloaded page follows the job its retry started instead of importing again', async ({ page }) => {
    const confirms: Array<Record<string, unknown>> = [];
    const submitted: string[] = [];
    let reloaded = false;
    let retryPolls = 0;
    const jobs = await mockLinkImport(page, {}, confirms);
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      submitted.push(body.request_id);
      const jobId = `job-${submitted.length}`;
      jobs.set(body.request_id, jobId);
      return route.fulfill({
        status: 202,
        json: { job_id: jobId, request_id: body.request_id, status: 'running', stage: 'downloading' },
      });
    });
    await page.route('**/admin/api/imports/jobs/job-1', (route) =>
      route.fulfill({
        json: {
          job_id: 'job-1', request_id: 'attempt-1', status: 'error', stage: 'downloading', duration_ms: 5,
          code: 'download_failed', message: 'The download did not finish.', retryable: true,
        },
      }));
    await page.route('**/admin/api/imports/jobs/job-2', (route) => {
      retryPolls += 1;
      return route.fulfill({
        json: reloaded
          ? {
            job_id: 'job-2', request_id: 'attempt-2', status: 'ok', stage: 'completed', duration_ms: 5,
            readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [] },
          }
          : { job_id: 'job-2', request_id: 'attempt-2', status: 'running', stage: 'importing', duration_ms: 5 },
      });
    });

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('The download did not finish.')).toBeVisible();
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect.poll(() => retryPolls).toBeGreaterThan(0);

    await page.reload();
    reloaded = true;
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('Imported “Hero” into Blender')).toBeVisible();
    expect(submitted).toEqual(['attempt-1', 'attempt-2']);
    expect(confirms.at(-1)?.new_attempt).toBeUndefined();
  });

  test('a job whose file Meshy is still preparing says so until it is ready', async ({ page }) => {
    let ready = false;
    const jobs = await mockLinkImport(page, {});
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      jobs.set(body.request_id, 'job-1');
      return route.fulfill({
        status: 202,
        json: { job_id: 'job-1', request_id: body.request_id, status: 'running', stage: 'downloading' },
      });
    });
    await page.route('**/admin/api/imports/jobs/job-1', (route) =>
      route.fulfill({
        json: ready
          ? {
            job_id: 'job-1', request_id: 'attempt-1', status: 'ok', stage: 'completed', duration_ms: 5,
            format: 'glb', readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [] },
          }
          : { job_id: 'job-1', request_id: 'attempt-1', status: 'running', stage: 'preparing', duration_ms: 5 },
      }));

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('Meshy is preparing the file…')).toBeVisible();
    ready = true;
    await expect(card.getByText('Imported “Hero” into Blender')).toBeVisible();
  });

  test('a reloaded page decides a waiting job in its own instance, whatever the page selects', async ({ page }) => {
    const painterA = 'a1a1a1a1-0000-4000-8000-00000000000a';
    const painterB = 'b2b2b2b2-0000-4000-8000-00000000000b';
    const resolved: string[] = [];
    const jobs = await mockLinkImport(page, {
      dcc: 'substance3d_painter',
      instances: [painterA, painterB],
    });
    const submitted: string[] = [];
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      submitted.push(body.instance_id);
      jobs.set(body.request_id, 'job-1');
      return route.fulfill({
        status: 202,
        json: { job_id: 'job-1', request_id: body.request_id, status: 'running', stage: 'downloading' },
      });
    });
    await page.route('**/admin/api/imports/jobs/job-1', (route) =>
      route.fulfill({
        json: {
          job_id: 'job-1', request_id: 'attempt-1', status: 'needs_action', stage: 'awaiting_resolution',
          duration_ms: 5, instance_id: painterA, code: 'project_open', message: 'A saved project is open.',
          details: { allowed_policies: ['close_and_new', 'import_resource'] },
        },
      }));
    await page.route('**/admin/api/imports/jobs/job-1/resolve', (route) => {
      resolved.push(route.request().postDataJSON().conflict_policy);
      return route.fulfill({
        status: 202,
        json: { job_id: 'job-1', request_id: 'attempt-1', status: 'running', stage: 'importing' },
      });
    });

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    const target = card.getByLabel('Target instance');
    await choose(target, painterA);
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('A saved project is open.')).toBeVisible();
    // The job waits for this decision: only the prompt's own Cancel ends it.
    await expect(card.locator('.pd-pending-head').getByRole('button', { name: 'Cancel' })).toBeDisabled();

    await page.reload();
    await choose(target, painterB);
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('A saved project is open.')).toBeVisible();
    await expect(target).toHaveAttribute('value', painterA);
    await expect(target).toBeDisabled();
    await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeDisabled();
    await card.locator('.pd-pending-alert').getByRole('button', { name: 'Close & New Project' }).click();
    await expect.poll(() => resolved).toEqual(['close_and_new']);
    expect(submitted).toEqual([painterA]);
  });

  test('a request ID the gateway says was used for another import is sent again only on request', async ({ page }) => {
    const submitted: string[] = [];
    const jobs = await mockLinkImport(page, {});
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      submitted.push(body.request_id);
      // The first attempt's request ID names another import already.
      if (body.request_id === 'attempt-1') {
        return route.fulfill({
          status: 409,
          json: {
            status: 'error', code: 'request_id_conflict', retryable: false,
            message: 'this request_id was already used for a different import',
          },
        });
      }
      jobs.set(body.request_id, 'job-new');
      return route.fulfill({
        status: 202,
        json: { job_id: 'job-new', request_id: body.request_id, status: 'running', stage: 'downloading' },
      });
    });
    await page.route('**/admin/api/imports/jobs/job-new', (route) =>
      route.fulfill({
        json: {
          job_id: 'job-new', request_id: 'attempt-2', status: 'ok', stage: 'completed', duration_ms: 5,
          readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [] },
        },
      }));

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('this request_id was already used for a different import')).toBeVisible();
    await expect(card.getByText('Wait for the app to finish and check the scene before sending again.', { exact: false })).toBeVisible();
    await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeDisabled();

    await card.getByRole('button', { name: 'Not in Blender? Import again' }).click();
    await expect(card.getByText('Imported “Hero” into Blender')).toBeVisible();
    expect(submitted).toEqual(['attempt-1', 'attempt-2']);
  });

  test('a library send whose download the gateway retries past three minutes is followed to the end, never sent twice', async ({ page }) => {
    let done = false;
    const submitted = await mockLibrarySend(page, 'blender', 'Blender');
    await page.route('**/admin/api/imports/jobs/job-lib', (route) =>
      route.fulfill({
        json: done
          ? {
            job_id: 'job-lib', request_id: 'req-lib', status: 'ok', stage: 'completed', duration_ms: 230_000, format: 'glb',
            readback: { imported_nodes: ['Crate'], imported_count: 1, warnings: [] },
          }
          : { job_id: 'job-lib', request_id: 'req-lib', status: 'running', stage: 'downloading', duration_ms: 5 },
      }));

    await page.clock.install();
    await open(page, 'library');
    const card = page.locator('.pd-library-card', { hasText: 'Sci-fi crate' });
    await expect(page.getByRole('combobox', { name: 'Target DCC' })).toHaveText('Blender (b1e2c3d4)');
    await expect(page.getByRole('button', { name: 'Models' })).toHaveAttribute('aria-pressed', 'true');
    await expect(page.getByRole('button', { name: 'Images' })).toHaveAttribute('aria-pressed', 'false');
    const send = card.locator('.pd-library-card-foot').getByRole('button');
    await expect(send).toHaveText('Send to Blender');
    await send.click();
    await expect(send).toHaveText('downloading');

    // A download retry runs past the three minutes the page used to wait.
    await page.clock.fastForward('03:50');
    await page.waitForTimeout(2_000);
    await expect(card.locator('.pd-error')).toHaveCount(0);
    await expect(send).toBeDisabled();
    await expect(send).toHaveText('downloading');

    done = true;
    await expect(card.getByText('Sent to Blender')).toBeVisible();
    expect(submitted).toEqual(['https://assets.meshy.ai/models/1/crate.glb']);
  });

  test('a connector that would lose animations is explained in every language', async ({ page }) => {
    const refused = {
      status: 'error', stage: 'downloading', duration_ms: 5, code: 'multiple_animations_not_supported',
      message: 'raw refusal', retryable: false, command: 'meshy-dcc install --dcc-type maya --execute',
    };
    await mockLinkImport(page, { dcc: 'maya', instances: ['b1e2c3d4-0000-4000-8000-000000000001'] });
    await mockLibrarySend(page, 'maya', 'Maya');
    await page.route('**/admin/api/imports/jobs/job-lib', (route) =>
      route.fulfill({ json: { job_id: 'job-lib', request_id: 'req-lib', ...refused } }));
    for (const locale of SUPPORTED_LOCALES) {
      await open(page, 'library', { locale });
      const expected = JSON.parse(await readFile(path.join(import.meta.dirname, `../src/locales/${locale}/product.json`), 'utf8'))['pendingImport.multipleAnimations']
        .replaceAll('{app}', 'Maya');
      const library = page.locator('.pd-library-card');
      await library.locator('.pd-library-card-foot').getByRole('button').click();
      await expect(library.locator('.pd-error')).toHaveText(expected);
      const link = page.locator('.pd-pending-card');
      await link.locator('.pd-pending-foot .pd-btn').click();
      await expect(link.locator('.pd-error')).toHaveText(expected);
      await expect(page.getByText('raw refusal')).toHaveCount(0);
      await shot(page, `multiple-animations-${locale}`);
    }
  });

  /// The link card and the library card of a page where both imports into Maya
  /// end with `readback`. As in the gateway, a dismissed link leaves the list
  /// and a link names the job it started.
  async function mockImported(page: Page, readback: Record<string, unknown>) {
    const jobs = await mockLinkImport(page, { dcc: 'maya' });
    await mockLibrarySend(page, 'maya', 'Maya');
    let dismissed = false;
    let listed = true;
    await page.route('**/admin/api/pending-imports', async (route) => {
      const item = {
        id: 'link-item', request_id: 'link-req', dcc_type: 'maya', name: 'Hero', region: 'global',
        created_at_unix: 1, expires_at_unix: 4_000_000_000, status: 'pending', job_id: [...jobs.values()].at(-1),
      };
      await route.fulfill({ json: { ok: true, items: listed ? [item] : [] } });
    });
    await page.route('**/admin/api/pending-imports/link-item/dismiss', (route) => {
      dismissed = true;
      if (!listed) return route.fulfill({ status: 404, json: { ok: false, error: 'not_found', message: 'no such link' } });
      listed = false;
      return route.fulfill({ json: { ok: true } });
    });
    let libraryAttempts = 0;
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      const requestId = body.ticket ? body.request_id : `lib-${++libraryAttempts}`;
      const jobId = `job-${requestId}`;
      if (body.ticket) jobs.set(requestId, jobId);
      return route.fulfill({
        status: 202,
        json: { job_id: jobId, request_id: requestId, status: 'running', stage: 'downloading' },
      });
    });
    await page.route('**/admin/api/imports/jobs/*', (route) =>
      route.fulfill({
        json: {
          job_id: route.request().url().split('/').pop(), request_id: 'r', status: 'ok', stage: 'completed', duration_ms: 5,
          readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [], ...readback },
        },
      }));
    const library = page.locator('.pd-library-card');
    const link = page.locator('.pd-pending-card');
    return {
      library,
      link,
      dismissed: () => dismissed,
      /// The link's fifteen minutes end: the gateway forgets it.
      expire: () => { listed = false; },
      sendBoth: async () => {
        await library.locator('.pd-library-card-foot').getByRole('button').click();
        await link.locator('.pd-pending-foot .pd-btn').click();
      },
    };
  }

  test('both cards warn against resending an import with no confirmed result', async ({ page }) => {
    const cards = await mockImported(page, {});
    await page.route('**/admin/api/imports/jobs/*', (route) =>
      route.fulfill({ json: {
        job_id: route.request().url().split('/').pop(), status: 'error', stage: 'importing',
        code: 'outcome_unknown', message: 'Timed out', duration_ms: 5,
      } }));
    await open(page, 'library', { locale: 'zh-CN' });
    await cards.sendBoth();
    for (const card of [cards.library, cards.link]) {
      await expect(card).toContainText('Maya 可能还在导入');
      await expect(card).toContainText('请先别重发');
    }
  });

  const MISSING = { code: 'missing_animations', message: 'raw warning: secret dance' };

  test('after a restart both cards replace the restart message with the missing animation counts', async ({ page }) => {
    const cards = await mockImported(page, {
      warnings: [MISSING], imported_animation_count: 1, expected_animation_count: 8,
    });
    const firstJobs: string[] = [];
    await page.route('**/admin/api/imports/jobs/job-{attempt,lib}-1', (route) => {
      const jobId = route.request().url().split('/').pop()!;
      firstJobs.push(jobId);
      return route.fulfill({
        json: {
          job_id: jobId, status: 'error', stage: 'launching_host',
          code: 'host_restart_required', message: 'raw failure', retryable: false, duration_ms: 5,
        },
      });
    });
    await open(page, 'library', { locale: 'zh-CN' });
    await cards.sendBoth();
    for (const card of [cards.library, cards.link]) {
      await expect(card.locator('.pd-error')).toHaveText('Maya 已经打开，但还没加载连接器。请保存后重启 Maya，再导入一次。');
    }

    // The list still names the first job when the user confirms again.
    await page.waitForResponse('**/admin/api/pending-imports');
    await cards.sendBoth();
    for (const card of [cards.library, cards.link]) {
      await expect(card.locator('.pd-tag.warn')).toHaveText('模型已导入 Maya，但 8 个动作只导入了 1 个。');
      await expect(card.locator('.pd-error')).toHaveCount(0);
    }
    await expect(cards.link).not.toContainText('在你确认之前不会执行导入');
    await page.waitForResponse('**/admin/api/pending-imports');
    await expect(cards.link.locator('.pd-tag.warn')).toBeVisible();
    expect(firstJobs.sort()).toEqual(['job-attempt-1', 'job-lib-1']);
    expect(cards.dismissed()).toBe(false);
  });

  for (const locale of SUPPORTED_LOCALES) {
    test(`an import that lost animations says how many and stays until it is closed (${locale})`, async ({ page }) => {
      const cards = await mockImported(page, {
        warnings: [MISSING], imported_animations: ['secret dance'], imported_animation_count: 1, expected_animation_count: 8,
      });
      await open(page, 'library', { locale });
      const messages = async (file: string) => JSON.parse(await readFile(path.join(import.meta.dirname, `../src/locales/${locale}/${file}.json`), 'utf8'));
      const product = await messages('product');
      const expected = product['pendingImport.missingAnimations']
        .replaceAll('{app}', 'Maya').replaceAll('{imported}', '1').replaceAll('{expected}', '8');
      await cards.sendBoth();
      await expect(cards.library.locator('.pd-tag.warn')).toHaveText(expected);
      await expect(cards.link.locator('.pd-tag.warn')).toHaveText(expected);
      await expect(page.getByText('secret dance')).toHaveCount(0);
      // The import is over: nothing on the card asks to confirm it.
      const imported = product['pendingImport.imported'].replaceAll('{asset}', 'Hero').replaceAll('{app}', 'Maya');
      const close = (await messages('action')).close;
      await expect(cards.link).toHaveText(`${product['pendingImport.done']}${imported}${close}${expected}`);
      await expect(cards.link).toHaveAccessibleName(product['pendingImport.done']);
      await expect(cards.link.getByRole('button')).toHaveText([close]);
      for (const theme of ['dark', 'light']) {
        await page.evaluate((dark) => document.documentElement.classList.toggle('dark', dark), theme === 'dark');
        for (const width of [1280, 390]) {
          await page.setViewportSize({ width, height: 1000 });
          expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
          await shot(page, `missing-animations-${locale}-${theme}-${width}`);
        }
      }

      // The list is read again every four seconds, and by a reloaded page.
      await page.waitForTimeout(4_500);
      expect(cards.dismissed()).toBe(false);
      await page.reload();
      await expect(cards.link.locator('.pd-tag.warn')).toHaveText(expected);
      await cards.link.getByRole('button', { name: close }).click();
      await expect(cards.link).toHaveCount(0);
      const listed = page.waitForResponse('**/admin/api/pending-imports');
      await page.reload();
      await listed;
      await expect(cards.library).toBeVisible();
      await expect(cards.link).toHaveCount(0);
    });
  }

  test('an import that lost animations says so past the fifteen minutes of its link', async ({ page }) => {
    const cards = await mockImported(page, { warnings: [MISSING] });
    await open(page, 'library');
    await cards.sendBoth();
    await expect(cards.link.locator('.pd-tag.warn')).toBeVisible();
    cards.expire();
    await page.waitForResponse('**/admin/api/pending-imports');
    await page.waitForResponse('**/admin/api/pending-imports');
    await expect(cards.link.locator('.pd-tag.warn')).toBeVisible();
    await page.locator('.pd-sidebar').getByRole('button', { name: 'Connectors', exact: true }).click();
    await expect(cards.link.locator('.pd-tag.warn')).toBeVisible();
    await cards.link.getByRole('button', { name: 'Close' }).click();
    await expect(cards.link).toHaveCount(0);
  });

  test('an import that lost animations asks for no account and no choice', async ({ page }) => {
    const cards = await mockImported(page, { warnings: [MISSING] });
    await open(page, 'library');
    await cards.sendBoth();
    await expect(cards.link.locator('.pd-tag.warn')).toBeVisible();
    // Signed out and with Maya closed since.
    await page.route('**/admin/api/cloud/auth/status', (route) =>
      route.fulfill({ json: { ok: true, signed_in: false, source: 'none', region: 'global', expired: false, has_refresh_token: false, generation: 2 } }));
    await page.route('**/admin/api/imports/targets', (route) =>
      route.fulfill({
        json: {
          protocol_version: 2, instances: [], install_commands: [],
          installed_dccs: [{ dcc_type: 'maya', display_name: 'Maya', installed: true, can_auto_launch: true, per_project: false }],
        },
      }));
    await page.reload();
    await expect(cards.link.locator('.pd-tag.warn')).toBeVisible();
    await expect(cards.link.getByRole('button')).toHaveText(['Close']);
    await expect(cards.link.getByRole('checkbox')).toHaveCount(0);
  });

  test('a card whose import waits, runs, fails or simply went through asks as before', async ({ page }) => {
    const cards = await mockImported(page, {});
    let job: Record<string, unknown> = { status: 'running', stage: 'downloading' };
    await page.route('**/admin/api/imports/jobs/*', (route) =>
      route.fulfill({ json: { job_id: 'job-link', request_id: 'r', duration_ms: 5, ...job } }));
    // A newer attempt keeps the link, so the card of a success stays to look at.
    await page.route('**/admin/api/pending-imports/link-item/dismiss', (route) =>
      route.fulfill({ status: 409, json: { ok: false, error: 'import_running', message: 'still running' } }));
    await open(page, 'home');
    const { link } = cards;
    const head = 'Confirm Send To ImportImport “Hero” into Maya, sent from meshy.ai.Cancel';
    const instance = 'Maya (b1e2c3d4)';
    const hint = 'Triggered via meshy-dcc://import. Nothing runs until you confirm.Connect and confirm within 15 minutes.';
    const cancel = link.locator('.pd-pending-head').getByRole('button', { name: 'Cancel' });
    const confirm = link.locator('.pd-pending-foot').getByRole('button');
    const shows = async (rest: string, enabled: boolean) => {
      await expect(link).toHaveText(`${head}${instance}${rest}`);
      await expect(link).toHaveAccessibleName('Confirm Send To Import');
      await expect(cancel).toBeEnabled({ enabled });
      await expect(confirm).toBeEnabled({ enabled });
    };

    await shows(`${hint}Confirm & Import`, true);
    await confirm.click();
    await shows('downloadingImporting…', false);
    job = { status: 'error', stage: 'importing', code: 'import_failed', message: 'It broke.' };
    await shows(`It broke.${hint}Confirm & Import`, true);
    job = { status: 'ok', stage: 'completed', readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [] } };
    await confirm.click();
    await shows(`Imported “Hero” into Maya${hint}Confirm & Import`, true);
  });

  test('an import that lost animations without saying how many still says so', async ({ page }) => {
    const cards = await mockImported(page, { warnings: [MISSING], imported_animation_count: 1 });
    await open(page, 'library');
    await cards.sendBoth();
    const expected = 'The model was imported into Maya, but some of its animations were not.';
    await expect(cards.library.locator('.pd-tag.warn')).toHaveText(expected);
    await expect(cards.link.locator('.pd-tag.warn')).toHaveText(expected);
  });

  test('other import warnings leave the plain success', async ({ page }) => {
    const cards = await mockImported(page, {
      warnings: [{ code: 'from_a_newer_connector', message: 'raw warning' }], imported_animation_count: 1, expected_animation_count: 8,
    });
    await open(page, 'library');
    await cards.sendBoth();
    await expect(cards.library.locator('.pd-tag.ok')).toHaveText('Sent to Maya');
    await expect.poll(cards.dismissed).toBe(true);
    await expect(page.locator('.pd-tag.warn')).toHaveCount(0);
    await expect(page.getByText('raw warning')).toHaveCount(0);
  });

  test('an import that waited for a decision says what it lost', async ({ page }) => {
    const cards = await mockImported(page, {});
    const decided = new Set<string>();
    await page.route('**/admin/api/imports/jobs/*', (route) => {
      const id = route.request().url().split('/').pop()!;
      const job = decided.has(id)
        ? {
          status: 'ok', stage: 'completed',
          readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [MISSING], imported_animation_count: 1, expected_animation_count: 8 },
        }
        : { status: 'needs_action', stage: 'awaiting_resolution', message: 'A project is open.', details: { allowed_policies: ['import_resource'] } };
      return route.fulfill({ json: { job_id: id, request_id: 'r', duration_ms: 5, ...job } });
    });
    await page.route('**/admin/api/imports/jobs/*/resolve', (route) => {
      const id = route.request().url().split('/').at(-2)!;
      decided.add(id);
      return route.fulfill({ json: { job_id: id, request_id: 'r', status: 'running', stage: 'importing' } });
    });
    await open(page, 'library');
    await cards.sendBoth();
    for (const card of [cards.library, cards.link]) {
      await card.getByRole('button', { name: 'Import as Resource' }).click();
      await expect(card.locator('.pd-tag.warn'))
        .toHaveText('The model was imported into Maya, but not all of its animations were (1 of 8).');
    }
    expect(cards.dismissed()).toBe(false);
  });

  test('a confirmed link whose fifteen minutes run out keeps its card while its import waits, and starts no other', async ({ page }) => {
    const confirms: Array<Record<string, unknown>> = [];
    const jobs = await mockLinkImport(page, { dcc: 'substance3d_painter' }, confirms);
    // The gateway lists the link past its window while its import runs and
    // refuses a new attempt with its ticket.
    let expired = false;
    await page.route('**/admin/api/pending-imports/link-item/confirm', (route) => {
      const body = route.request().postDataJSON() ?? {};
      if (expired && body.new_attempt) {
        confirms.push(body);
        return route.fulfill({
          status: 410,
          json: { ok: false, error: 'ticket_expired', message: 'This link expired; send the model from the Meshy website again.' },
        });
      }
      return route.fallback();
    });
    const submitted: string[] = [];
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      submitted.push(body.request_id);
      jobs.set(body.request_id, 'job-1');
      return route.fulfill({
        status: 202,
        json: { job_id: 'job-1', request_id: body.request_id, status: 'running', stage: 'downloading' },
      });
    });
    let decided = false;
    await page.route('**/admin/api/imports/jobs/job-1', (route) =>
      route.fulfill({
        json: decided
          ? {
            job_id: 'job-1', request_id: 'attempt-1', status: 'error', stage: 'awaiting_resolution', duration_ms: 5,
            code: 'cancelled', message: 'Cancelled.',
          }
          : {
            job_id: 'job-1', request_id: 'attempt-1', status: 'needs_action', stage: 'awaiting_resolution',
            duration_ms: 5, code: 'project_open', message: 'A saved project is open.',
            details: { allowed_policies: ['close_and_new', 'import_resource'] },
          },
      }));
    await page.route('**/admin/api/imports/jobs/job-1/resolve', (route) => {
      decided = true;
      return route.fulfill({
        json: { job_id: 'job-1', request_id: 'attempt-1', status: 'error', stage: 'awaiting_resolution', code: 'cancelled', duration_ms: 5 },
      });
    });

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('A saved project is open.')).toBeVisible();

    // The window closes while Painter waits for the decision: after a
    // reload the card is still there and follows that job.
    expired = true;
    await page.reload();
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('A saved project is open.')).toBeVisible();
    await card.locator('.pd-pending-alert').getByRole('button', { name: 'Cancel' }).click();

    // The expired ticket starts no new import.
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('This link has expired. Go back to meshy.ai and send the model again.')).toBeVisible();
    await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeDisabled();
    expect(submitted).toEqual(['attempt-1']);
    expect(confirms.map((body) => Boolean(body.new_attempt))).toEqual([false, false, true]);
  });

  test('a confirmed link whose fifteen minutes run out while its import waits for an account still offers to connect and cancel', async ({ page }) => {
    const confirms: Array<Record<string, unknown>> = [];
    const jobs = await mockLinkImport(page, {}, confirms);
    // The gateway lists the link past its window while its import runs and
    // refuses a new attempt with its ticket.
    let expired = false;
    await page.route('**/admin/api/pending-imports/link-item/confirm', (route) => {
      const body = route.request().postDataJSON() ?? {};
      if (expired && body.new_attempt) {
        confirms.push(body);
        return route.fulfill({
          status: 410,
          json: { ok: false, error: 'ticket_expired', message: 'This link expired; send the model from the Meshy website again.' },
        });
      }
      return route.fallback();
    });
    const submitted: string[] = [];
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      submitted.push(body.request_id);
      jobs.set(body.request_id, 'job-1');
      return route.fulfill({
        status: 202,
        json: { job_id: 'job-1', request_id: body.request_id, status: 'running', stage: 'downloading' },
      });
    });
    let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked' };
    const cancels: string[] = [];
    await page.route('**/admin/api/imports/jobs/job-1', (route) =>
      route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } }));
    await page.route('**/admin/api/imports/jobs/job-1/cancel', (route) => {
      cancels.push(route.request().method());
      job = { status: 'error', stage: 'awaiting_account', code: 'cancelled', retryable: true, message: 'Cancelled by the user' };
      return route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } });
    });

    await page.clock.install();
    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card).toContainText('Waiting for a Meshy account');

    // Eight minutes into the wait the link's fifteen minutes run out: the
    // card stays and still offers to connect and to cancel.
    expired = true;
    await page.waitForTimeout(300);
    await page.clock.fastForward('08:00');
    await page.waitForTimeout(1_500);
    await expect(card).toContainText('Waiting for a Meshy account');
    await expect(card.getByRole('button', { name: 'Connect account' })).toBeEnabled();
    await expect(card.getByRole('button', { name: 'Cancel import' })).toBeEnabled();

    // So does a reloaded page once it follows the import again.
    await page.reload();
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card).toContainText('Waiting for a Meshy account');
    await expect(card.getByRole('button', { name: 'Connect account' })).toBeEnabled();
    await card.getByRole('button', { name: 'Cancel import' }).click();
    await expect(card).not.toContainText('Waiting for a Meshy account');
    expect(cancels).toEqual(['POST']);

    // The expired ticket starts no new import.
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('This link has expired. Go back to meshy.ai and send the model again.')).toBeVisible();
    await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeDisabled();
    expect(submitted).toEqual(['attempt-1']);
    expect(confirms.map((body) => Boolean(body.new_attempt))).toEqual([false, false, true]);
  });

  test('an expired sign-in that can be renewed still loads the library', async ({ page }) => {
    let libraryCalls = 0;
    await page.route('**/admin/api/cloud/auth/status', (route) =>
      route.fulfill({ json: { ok: true, signed_in: true, source: 'o_auth_store', region: 'global', expired: true, has_refresh_token: true, generation: 4 } }));
    await page.route('**/admin/api/cloud/library?**', (route) => {
      libraryCalls += 1;
      return route.fulfill({ json: { ok: true, data: { items: [{ id: 'task-1', name: 'Sci-fi crate', status: 'SUCCEEDED', model_urls: { glb: 'https://assets.meshy.ai/models/1/crate.glb' } }] } } });
    });
    await open(page, 'library');
    await expect(page.getByText('Sci-fi crate')).toBeVisible();
    await expect(page.getByText('Signed in', { exact: true })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
    expect(libraryCalls).toBeGreaterThan(0);
  });

  test('a renewal the server refuses asks for sign-in again', async ({ page }) => {
    await page.route('**/admin/api/cloud/auth/status', (route) =>
      route.fulfill({ json: { ok: true, signed_in: true, source: 'o_auth_store', region: 'global', expired: true, has_refresh_token: true, generation: 4 } }));
    await page.route('**/admin/api/cloud/library?**', (route) =>
      route.fulfill({ status: 401, json: { ok: false, error: 'not_signed_in', message: 'not signed in' } }));
    await open(page, 'library');
    await expect(page.getByRole('button', { name: 'Sign in with Meshy' })).toBeVisible();
    await expect(page.getByText('Not signed in', { exact: true })).toBeVisible();
    await expect(page.getByText(/Could not load Meshy Library/)).toHaveCount(0);
  });

  test('after a refused renewal settings offer sign-in too', async ({ page }) => {
    // The gateway signs out when the server refuses the renewal, so the
    // status it reports afterwards is signed out.
    let refused = false;
    await page.route('**/admin/api/cloud/auth/status', (route) =>
      route.fulfill({
        json: refused
          ? { ok: true, signed_in: false, source: 'none', expired: false, has_refresh_token: false }
          : { ok: true, signed_in: true, source: 'o_auth_store', region: 'global', expired: true, has_refresh_token: true, generation: 4 },
      }));
    await page.route('**/admin/api/cloud/library?**', (route) => {
      refused = true;
      return route.fulfill({ status: 401, json: { ok: false, error: 'not_signed_in', message: 'not signed in' } });
    });
    await open(page, 'library');
    await expect(page.getByRole('button', { name: 'Sign in with Meshy' })).toBeVisible();
    await page.locator('.pd-sidebar').getByRole('button', { name: 'Settings', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();
    await expect(page.getByText('Not signed in', { exact: true })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Sign in with Meshy' })).toBeVisible();
    await expect(page.getByRole('button', { name: 'Sign out' })).toHaveCount(0);
  });

  test('settings count a renewable sign-in as signed in', async ({ page }) => {
    await page.route('**/admin/api/cloud/auth/status', (route) =>
      route.fulfill({ json: { ok: true, signed_in: true, source: 'o_auth_store', region: 'global', expired: true, has_refresh_token: true, generation: 4 } }));
    await open(page, 'settings');
    await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
  });

  test('settings turn on the collapsed Developer section', async ({ page }) => {
    await open(page, 'settings');
    await shot(page, 'settings-en');
    await page.getByRole('switch', { name: 'Show developer details' }).click();
    const nav = page.locator('.pd-sidebar');
    const developer = nav.getByRole('button', { name: 'Developer' });
    await expect(developer).toHaveAttribute('aria-expanded', 'true');
    await nav.getByRole('button', { name: 'Logs', exact: true }).click();
    await expect(page).toHaveURL(/panel=logs/);
    await developer.click();
    await expect(nav.getByRole('button', { name: 'Logs', exact: true })).toHaveCount(0);
  });

  test.describe('a website link waiting for confirmation', () => {
    type Calls = { login: unknown[]; confirm: number; imports: Array<Record<string, unknown>>; dismissed: number };

    /// Queue one `meshy-dcc://import` link from `region` and answer the
    /// gateway routes the card uses. `auth` is the account status; `jobs` the
    /// end state of each confirmed import in turn.
    async function linkWaiting(
      page: Page,
      options: {
        region?: 'global' | 'cn';
        auth: () => Record<string, unknown>;
        jobs?: Array<Record<string, unknown>>;
      },
    ): Promise<Calls> {
      const calls: Calls = { login: [], confirm: 0, imports: [], dismissed: 0 };
      const jobs = [...(options.jobs ?? [{ status: 'ok' }])];
      await page.addInitScript(() => {
        window.open = () => null;
      });
      await page.route('**/admin/api/pending-imports', (route) =>
        route.fulfill({
          json: {
            ok: true,
            items: calls.dismissed
              ? []
              : [{
                  id: 'pend-1',
                  request_id: 'link-req',
                  dcc_type: 'blender',
                  region: options.region ?? 'global',
                  name: 'Crate',
                  created_at_unix: 1,
                  expires_at_unix: 4102444800,
                  status: 'pending',
                }],
          },
        }));
      await page.route('**/admin/api/cloud/auth/status', (route) => route.fulfill({ json: options.auth() }));
      await page.route('**/admin/api/cloud/auth/login', (route) => {
        calls.login.push(route.request().postDataJSON());
        return route.fulfill({
          status: 202,
          json: { ok: true, status: 'awaiting_browser', authorize_url: 'https://www.meshy.ai/oauth/authorize?x=1', region: options.region ?? 'global' },
        });
      });
      await page.route('**/admin/api/imports/targets', (route) =>
        route.fulfill({
          json: {
            protocol_version: 1,
            instances: [{
              instance_id: 'inst-1', instance_short: 'inst1', dcc_type: 'blender', display_name: 'Blender',
              status: 'ready', import_supported: true, unsupported_reason: null, upgrade_command: null,
              import_contract: { formats: ['fbx', 'glb'], accepts_animation: true, max_file_size_mb: 512, supports_project_open_options: false },
            }],
            installed_dccs: [],
            install_commands: [],
          },
        }));
      // Like the gateway: the first confirmation and `new_attempt` start an
      // attempt with its own request ID, never the link's.
      let attempts = 0;
      await page.route('**/admin/api/pending-imports/pend-1/confirm', (route) => {
        calls.confirm += 1;
        if (route.request().postDataJSON()?.new_attempt || attempts === 0) attempts += 1;
        return route.fulfill({
          json: {
            ok: true,
            id: 'pend-1',
            import_request: {
              request_id: `attempt-${attempts}`,
              dcc_type: 'blender',
              ticket: 'mdt_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG',
              name: 'Crate',
              instance_id: 'inst-1',
            },
          },
        });
      });
      await page.route('**/admin/api/imports/import', (route) => {
        const body = route.request().postDataJSON() as Record<string, unknown>;
        calls.imports.push(body);
        return route.fulfill({
          status: 202,
          json: { job_id: `job-${calls.imports.length}`, request_id: body.request_id, status: 'running', stage: 'downloading' },
        });
      });
      await page.route('**/admin/api/imports/jobs/*', (route) => {
        const end = jobs.length > 1 ? jobs.shift()! : jobs[0];
        return route.fulfill({
          json: { job_id: 'job', request_id: 'r', stage: 'done', duration_ms: 5, ...end },
        });
      });
      await page.route('**/admin/api/pending-imports/pend-1/dismiss', (route) => {
        calls.dismissed += 1;
        return route.fulfill({ json: { ok: true } });
      });
      return calls;
    }

    const signedIn = (region: string, generation = 1) => ({
      ok: true, signed_in: true, source: 'o_auth_store', region, expired: false, has_refresh_token: true, generation,
    });
    const signedOut = { ok: true, signed_in: false, source: 'none', expired: false, has_refresh_token: false };

    test('a sign-in that ends without signing in stops the wait for the browser', async ({ page }) => {
      let auth: Record<string, unknown> = { ...signedOut, link_pending: false, link_error: 'expired' };
      const calls = await linkWaiting(page, { auth: () => auth });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      // An earlier sign-in's ending does not count.
      auth = { ...signedOut, link_pending: true };
      await card.getByRole('button', { name: 'Connect account' }).click();
      await expect(card).toContainText('Finish signing in in your browser.');
      await expect(card).not.toContainText('The sign-in did not finish.');

      auth = { ...signedOut, link_pending: false, link_error: 'access_denied' };
      await expect(card).toContainText('The sign-in did not finish. Connect again to continue.');
      await expect(card).not.toContainText('Finish signing in in your browser.');
      // Confirming still works: the import would wait for the account.
      await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeEnabled();

      // Connecting again starts over.
      auth = { ...signedOut, link_pending: true };
      await card.getByRole('button', { name: 'Connect account' }).click();
      await expect(card).toContainText('Finish signing in in your browser.');
      await expect(card).not.toContainText('The sign-in did not finish.');
      expect(calls.login).toHaveLength(2);
    });

    test('a signed-out computer connects the link’s region first, then imports the ticket', async ({ page }) => {
      let auth: Record<string, unknown> = signedOut;
      const calls = await linkWaiting(page, { region: 'cn', auth: () => auth });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await expect(card).toContainText('Import “Crate” into Blender, sent from meshy.cn.');
      // The link names no format: Meshy picks one when the ticket is redeemed.
      await expect(card.locator('.pd-pending-title .pd-tag')).toHaveCount(0);
      await expect(card).not.toContainText(/\b(FBX|GLB)\b/);
      await expect(card).toContainText('Connect your meshy.cn account');
      await expect(card).toContainText('Connect and confirm within 15 minutes.');
      const confirm = card.getByRole('button', { name: 'Confirm & Import' });
      // The import could wait for the account; connecting first is offered.
      await expect(confirm).toBeEnabled();
      await shot(page, 'pending-import-signed-out-en');

      await card.getByRole('button', { name: 'Connect account' }).click();
      await expect(card).toContainText('Finish signing in in your browser.');
      expect(calls.login).toEqual([{ region: 'cn' }]);

      auth = signedIn('cn');
      await expect(card.getByRole('button', { name: 'Connect account' })).toHaveCount(0);
      await expect(confirm).toBeEnabled();
      await confirm.click();
      // A finished import leaves the queue, and its card goes.
      await expect(card).toHaveCount(0);
      expect(calls.imports).toHaveLength(1);
      expect(calls.imports[0]).toMatchObject({ ticket: 'mdt_0123456789abcdefghijklmnopqrstuvwxyzABCDEFG', request_id: 'attempt-1' });
      expect(calls.imports[0]).not.toHaveProperty('url');
      expect(calls.imports[0]).not.toHaveProperty('format');
      expect(calls.dismissed).toBe(1);
    });

    test('a refused sign-in, an API key and another region each ask for the right account', async ({ page }) => {
      let auth: Record<string, unknown> = { ...signedOut, reauth_required: true, region: 'global', generation: 3 };
      const calls = await linkWaiting(page, { auth: () => auth });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await expect(card).toContainText('The Meshy account sign-in has expired. Reconnect your meshy.ai account');
      await expect(card.getByRole('button', { name: 'Reconnect account' })).toBeVisible();
      await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeEnabled();

      auth = { ok: true, signed_in: true, source: 'env_api_key', expired: false, has_refresh_token: false };
      await page.reload();
      await expect(card).toContainText('Meshy DCC only has an API key. Connect your meshy.ai account');
      await expect(card.getByRole('button', { name: 'Connect account' })).toBeVisible();
      await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeEnabled();

      auth = signedIn('cn');
      await page.reload();
      await expect(card).toContainText('Meshy DCC is connected to a meshy.cn account, but this model was sent from meshy.ai.');
      await card.getByRole('button', { name: 'Connect account' }).click();
      expect(calls.login).toEqual([{ region: 'global' }]);
      expect(calls.confirm).toBe(0);
    });

    test('another account’s ticket asks to connect it, and the retry is a new import', async ({ page }) => {
      let auth: Record<string, unknown> = signedIn('global', 1);
      const calls = await linkWaiting(page, {
        auth: () => auth,
        jobs: [
          { status: 'error', code: 'account_mismatch', message: 'The model belongs to another Meshy account.' },
          { status: 'ok' },
        ],
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toContainText('This model belongs to another Meshy account. Connect the meshy.ai account that sent it, then confirm again.');
      await card.getByRole('button', { name: 'Connect account' }).click();
      expect(calls.login).toEqual([{ region: 'global' }]);
      auth = signedIn('global', 2);
      await expect(card.getByRole('button', { name: 'Connect account' })).toHaveCount(0);

      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toHaveCount(0);
      expect(calls.imports.map((body) => body.request_id)).toEqual(['attempt-1', 'attempt-2']);
      expect(calls.dismissed).toBe(1);
    });

    test('connecting another account that ends without signing in stops the wait', async ({ page }) => {
      // The computer stays signed in to the first account the whole time.
      let auth: Record<string, unknown> = signedIn('global', 1);
      const calls = await linkWaiting(page, {
        auth: () => auth,
        jobs: [{ status: 'error', code: 'account_mismatch', message: 'The model belongs to another Meshy account.' }],
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toContainText('This model belongs to another Meshy account.');

      for (const linkError of ['access_denied', 'exchange_failed', 'expired']) {
        auth = { ...signedIn('global', 1), link_pending: true };
        await card.getByRole('button', { name: 'Connect account' }).click();
        await expect(card).toContainText('Finish signing in in your browser.');
        await expect(card).not.toContainText('The sign-in did not finish.');

        auth = { ...signedIn('global', 1), link_pending: false, link_error: linkError };
        await expect(card).toContainText('The sign-in did not finish. Connect again to continue.');
        await expect(card).not.toContainText('Finish signing in in your browser.');
        await expect(card.getByRole('button', { name: 'Connect account' })).toBeEnabled();
      }
      expect(calls.login).toHaveLength(3);
    });

    test('an account read sent before the sign-in started does not end the wait', async ({ page }) => {
      let auth: Record<string, unknown> = { ...signedIn('global', 1), link_pending: false };
      const calls = await linkWaiting(page, {
        auth: () => auth,
        jobs: [{ status: 'error', code: 'account_mismatch', message: 'The model belongs to another Meshy account.' }],
      });
      // Hold the read the refused import makes, and answer it with what it
      // read (no sign-in running) only after the sign-in has started.
      let holding = false;
      let held = 0;
      let release = () => {};
      const released = new Promise<void>((resolve) => { release = resolve; });
      let reads = 0;
      await page.route('**/admin/api/cloud/auth/status', async (route) => {
        if (holding) {
          holding = false;
          held += 1;
          const stale = auth;
          await released;
          await route.fulfill({ json: stale }).catch(() => {});
          return;
        }
        reads += 1;
        await route.fulfill({ json: auth });
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await expect.poll(() => reads).toBeGreaterThan(0);
      holding = true;
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toContainText('This model belongs to another Meshy account.');
      await expect.poll(() => held).toBe(1);

      auth = { ...signedIn('global', 1), link_pending: true };
      await card.getByRole('button', { name: 'Connect account' }).click();
      await expect(card).toContainText('Finish signing in in your browser.');
      release();
      // Two polls after the late answer: the card has seen all of them.
      const readsAtRelease = reads;
      await expect.poll(() => reads - readsAtRelease, { timeout: 10_000 }).toBeGreaterThan(1);
      await expect(card).toContainText('Finish signing in in your browser.');
      await expect(card).not.toContainText('The sign-in did not finish.');

      auth = { ...signedIn('global', 1), link_pending: false, link_error: 'access_denied' };
      await expect(card).toContainText('The sign-in did not finish. Connect again to continue.');
    });

    test('an import waiting for an account offers to connect it and goes on once connected', async ({ page }) => {
      let auth: Record<string, unknown> = signedIn('global', 1);
      const calls = await linkWaiting(page, { auth: () => auth });
      let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_mismatch' };
      let polls = 0;
      await page.route('**/admin/api/imports/jobs/*', (route) => {
        polls += 1;
        return route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } });
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toContainText(
        'This model belongs to another Meshy account. Connect the meshy.ai account that sent it and the import continues on its own.',
      );
      await expect(card).toContainText('Waiting for a Meshy account…');
      await expect(card.getByRole('button', { name: 'Cancel import' })).toBeEnabled();
      await expect(card.getByRole('button', { name: 'Importing…' })).toBeDisabled();
      await shot(page, 'pending-import-awaiting-account-en');

      await card.getByRole('button', { name: 'Connect account' }).click();
      expect(calls.login).toEqual([{ region: 'global' }]);
      // The gateway goes on with the same job once the new sign-in is in.
      auth = signedIn('global', 2);
      const before = polls;
      await expect.poll(() => polls).toBeGreaterThan(before);
      job = { status: 'running', stage: 'importing' };
      await expect(card).not.toContainText('Waiting for a Meshy account');
      job = { status: 'ok' };
      await expect(card).toHaveCount(0);
      expect(calls.imports).toHaveLength(1);
      expect(calls.dismissed).toBe(1);
    });

    test('an import waiting for an account can be cancelled, and confirming again is a new import', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedOut });
      let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked' };
      const cancels: string[] = [];
      await page.route('**/admin/api/imports/jobs/*', (route) =>
        route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } }));
      await page.route('**/admin/api/imports/jobs/*/cancel', (route) => {
        cancels.push(route.request().method());
        job = { status: 'error', stage: 'awaiting_account', code: 'cancelled', retryable: true, message: 'Cancelled by the user' };
        return route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } });
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      const confirm = card.getByRole('button', { name: 'Confirm & Import' });
      await confirm.click();
      await expect(card).toContainText('Waiting for a Meshy account. Connect your meshy.ai account and the import continues on its own.');
      await expect(card.getByRole('button', { name: 'Connect account' })).toBeEnabled();

      await card.getByRole('button', { name: 'Cancel import' }).click();
      await expect(confirm).toBeEnabled();
      expect(cancels).toEqual(['POST']);
      await expect(card).not.toContainText('Cancelled by the user');
      await expect(card).not.toContainText('Waiting for a Meshy account');

      job = { status: 'ok' };
      await confirm.click();
      await expect(card).toHaveCount(0);
      expect(calls.imports.map((body) => body.request_id)).toEqual(['attempt-1', 'attempt-2']);
    });

    test('a reloaded page follows an import that waits for an account, and its cancel stops the import', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedOut });
      // The gateway lists the job the link's current attempt started.
      await page.route('**/admin/api/pending-imports', (route) =>
        route.fulfill({
          json: {
            ok: true,
            items: [{
              id: 'pend-1', request_id: 'link-req', dcc_type: 'blender', region: 'global',
              name: 'Crate', created_at_unix: 1, expires_at_unix: 4102444800, status: 'pending', job_id: 'job-1',
            }],
          },
        }));
      let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked' };
      const cancels: string[] = [];
      await page.route('**/admin/api/imports/jobs/*', (route) =>
        route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } }));
      await page.route('**/admin/api/imports/jobs/job-1/cancel', (route) => {
        cancels.push(route.request().method());
        job = { status: 'error', stage: 'awaiting_account', code: 'cancelled', retryable: true, message: 'Cancelled by the user' };
        return route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } });
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await expect(card).toContainText('Waiting for a Meshy account');
      // Only the job's own cancel ends the wait: closing the card would leave
      // the import to go on at the next sign-in.
      await expect(card.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled();

      await card.getByRole('button', { name: 'Cancel import' }).click();
      await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeEnabled();
      expect(cancels).toEqual(['POST']);
      expect(calls.dismissed).toBe(0);
      expect(calls.confirm).toBe(0);
      expect(calls.imports).toHaveLength(0);
    });

    test('an open card follows an import another window started, and its cancel stops the import', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedOut });
      // Another window confirms the link: the next list names its job.
      let listedJob: string | undefined;
      await page.route('**/admin/api/pending-imports', (route) =>
        route.fulfill({
          json: {
            ok: true,
            items: [{
              id: 'pend-1', request_id: 'link-req', dcc_type: 'blender', region: 'global',
              name: 'Crate', created_at_unix: 1, expires_at_unix: 4102444800, status: 'pending', job_id: listedJob,
            }],
          },
        }));
      let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked' };
      const cancels: string[] = [];
      await page.route('**/admin/api/imports/jobs/*', (route) =>
        route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } }));
      await page.route('**/admin/api/imports/jobs/job-1/cancel', (route) => {
        cancels.push(route.request().method());
        job = { status: 'error', stage: 'awaiting_account', code: 'cancelled', retryable: true, message: 'Cancelled by the user' };
        return route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } });
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeEnabled();

      listedJob = 'job-1';
      await expect(card).toContainText('Waiting for a Meshy account', { timeout: 10_000 });
      await expect(card.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled();
      await card.getByRole('button', { name: 'Cancel import' }).click();
      await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeEnabled();
      expect(cancels).toEqual(['POST']);
      expect(calls.dismissed).toBe(0);
      expect(calls.confirm).toBe(0);
      expect(calls.imports).toHaveLength(0);
    });

    test('a card that leaves the page stops following its import, and follows it again on return', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedOut });
      await page.addInitScript(() => localStorage.setItem('meshy-dcc-ui-developer', '1'));
      await page.route('**/admin/api/pending-imports', (route) =>
        route.fulfill({
          json: {
            ok: true,
            items: calls.dismissed
              ? []
              : [{
                  id: 'pend-1', request_id: 'link-req', dcc_type: 'blender', region: 'global',
                  name: 'Crate', created_at_unix: 1, expires_at_unix: 4102444800, status: 'pending', job_id: 'job-1',
                }],
          },
        }));
      let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked' };
      let polls = 0;
      await page.route('**/admin/api/imports/jobs/job-1', (route) => {
        polls += 1;
        return route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } });
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await expect(card).toContainText('Waiting for a Meshy account');

      // A developer page has no cards: nothing polls the job meanwhile.
      const nav = page.locator('.pd-sidebar');
      await nav.getByRole('button', { name: 'Developer' }).click();
      await nav.getByRole('button', { name: 'Logs', exact: true }).click();
      await expect(card).toHaveCount(0);
      const away = polls;
      await page.waitForTimeout(2_500);
      expect(polls - away).toBeLessThanOrEqual(1);

      await nav.getByRole('button', { name: 'Overview', exact: true }).click();
      await expect(card).toContainText('Waiting for a Meshy account');
      // One card follows the job: its end clears the link once.
      job = { status: 'ok', stage: 'completed' };
      await expect(card).toHaveCount(0);
      await page.waitForTimeout(1_500);
      expect(calls.dismissed).toBe(1);
    });

    test('a card that follows a newer attempt ignores how the older one ends', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedOut });
      let listedJob = 'job-1';
      await page.route('**/admin/api/pending-imports', (route) =>
        route.fulfill({
          json: {
            ok: true,
            items: [{
              id: 'pend-1', request_id: 'link-req', dcc_type: 'blender', region: 'global',
              name: 'Crate', created_at_unix: 1, expires_at_unix: 4102444800, status: 'pending', job_id: listedJob,
            }],
          },
        }));
      // The first job's last poll gets its answer only after the card
      // follows the newer job, which waits for a decision.
      let holdFirst = false;
      const held: Route[] = [];
      await page.route('**/admin/api/imports/jobs/job-1', (route) => {
        if (holdFirst) {
          held.push(route);
          return;
        }
        return route.fulfill({
          json: { job_id: 'job-1', request_id: 'attempt-1', status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked', duration_ms: 5 },
        });
      });
      await page.route('**/admin/api/imports/jobs/job-2', (route) =>
        route.fulfill({
          json: {
            job_id: 'job-2', request_id: 'attempt-2', status: 'needs_action', stage: 'awaiting_resolution', duration_ms: 5,
            code: 'project_open', message: 'A project is open.', details: { dirty: true, allowed_policies: ['import_resource'] },
          },
        }));
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await expect(card).toContainText('Waiting for a Meshy account');

      holdFirst = true;
      await expect.poll(() => held.length).toBeGreaterThan(0);
      listedJob = 'job-2';
      const decide = card.locator('.pd-pending-alert').getByRole('button', { name: 'Import as Resource' });
      await expect(decide).toBeVisible({ timeout: 10_000 });

      for (const route of held.splice(0)) {
        await route.fulfill({
          json: { job_id: 'job-1', request_id: 'attempt-1', status: 'error', stage: 'awaiting_account', code: 'cancelled', retryable: true, message: 'Cancelled by the user', duration_ms: 5 },
        });
      }
      await page.waitForTimeout(1_500);
      await expect(decide).toBeVisible();
      await expect(card).toContainText('A project is open.');
      expect(calls.confirm).toBe(0);
      expect(calls.imports).toHaveLength(0);
    });

    test('an import that ends while another window runs a newer attempt still says it imported', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedIn('global') });
      // The newer attempt keeps the link: the gateway refuses to dismiss it.
      await page.route('**/admin/api/pending-imports/pend-1/dismiss', (route) =>
        route.fulfill({ status: 409, json: { ok: false, error: 'import_running', message: 'the link’s import is still running' } }));
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toContainText('Imported “Crate” into Blender');
      await expect(card).not.toContainText('still running');
      expect(calls.imports).toHaveLength(1);
    });

    test('a cancel that fails keeps the card waiting and follows the job to its end', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedOut });
      let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked' };
      const cancels: string[] = [];
      await page.route('**/admin/api/imports/jobs/*', (route) =>
        route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } }));
      await page.route('**/admin/api/imports/jobs/*/cancel', (route) => {
        cancels.push(route.request().method());
        return route.fulfill({
          status: 500,
          json: { status: 'error', code: 'internal_error', message: 'the gateway stumbled', retryable: true },
        });
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      const confirm = card.getByRole('button', { name: 'Confirm & Import' });
      await confirm.click();
      await expect(card).toContainText('Waiting for a Meshy account');

      await card.getByRole('button', { name: 'Cancel import' }).click();
      await expect(card).toContainText('Could not cancel the import. It is still waiting; try again.');
      expect(cancels).toEqual(['POST']);
      // The card still follows the job: nothing lets the user confirm a
      // second import meanwhile, also across the polls that follow.
      const importing = card.getByRole('button', { name: 'Importing…' });
      for (let poll = 0; poll < 3; poll += 1) {
        expect(await confirm.count()).toBe(0);
        expect(await importing.isDisabled()).toBe(true);
        expect(await card.getByRole('button', { name: 'Cancel', exact: true }).isDisabled()).toBe(true);
        expect(await card.getByRole('button', { name: 'Cancel import' }).isVisible()).toBe(true);
        await page.waitForTimeout(400);
      }
      await expect(card).toContainText('Waiting for a Meshy account');
      await expect(card).not.toContainText('the gateway stumbled');

      job = { status: 'ok' };
      await expect(card).toHaveCount(0);
      expect(calls.imports).toHaveLength(1);
      expect(calls.confirm).toBe(1);
    });

    test('a cancel that gets no answer while the import waits for minutes never lets it be confirmed again', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedOut });
      let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked' };
      const cancels: string[] = [];
      await page.route('**/admin/api/imports/jobs/*', (route) =>
        route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } }));
      await page.route('**/admin/api/imports/jobs/*/cancel', (route) => {
        cancels.push(route.request().method());
        return route.abort('failed');
      });
      await page.clock.install();
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      const confirm = card.getByRole('button', { name: 'Confirm & Import' });
      await confirm.click();
      await expect(card).toContainText('Waiting for a Meshy account');
      await card.getByRole('button', { name: 'Cancel import' }).click();
      await expect(card).toContainText('Could not cancel the import. It is still waiting; try again.');

      // Eight minutes pass, well past the three the page once waited for a
      // job: the card follows the job and offers no second import.
      for (let step = 0; step < 2; step += 1) {
        await page.clock.fastForward('04:00');
        await page.waitForTimeout(1_500);
      }
      await expect(card).toContainText('Waiting for a Meshy account');
      await expect(card).not.toContainText('Timed out');
      await expect(confirm).toHaveCount(0);
      await expect(card.getByRole('button', { name: 'Importing…' })).toBeDisabled();
      await expect(card.getByRole('button', { name: 'Cancel', exact: true })).toBeDisabled();

      job = { status: 'running', stage: 'importing' };
      await expect(card).not.toContainText('Waiting for a Meshy account');
      await expect(card.getByRole('button', { name: 'Cancel import' })).toHaveCount(0);
      job = { status: 'ok' };
      await expect(card).toHaveCount(0);
      expect(calls.imports).toHaveLength(1);
      expect(calls.confirm).toBe(1);
      expect(cancels).toEqual(['POST']);
    });

    test('a cancel that comes after the import started follows the import to its end', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedOut });
      let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked' };
      const cancels: string[] = [];
      await page.route('**/admin/api/imports/jobs/*', (route) =>
        route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } }));
      await page.route('**/admin/api/imports/jobs/*/cancel', (route) => {
        cancels.push(route.request().method());
        job = { status: 'running', stage: 'importing' };
        return route.fulfill({
          status: 409,
          json: { status: 'error', code: 'job_not_cancellable', message: 'the import has started', retryable: false },
        });
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toContainText('Waiting for a Meshy account');

      await card.getByRole('button', { name: 'Cancel import' }).click();
      await expect(card).not.toContainText('Waiting for a Meshy account');
      await expect(card.getByRole('button', { name: 'Cancel import' })).toHaveCount(0);
      expect(cancels).toEqual(['POST']);

      job = { status: 'ok' };
      await expect(card).toHaveCount(0);
      expect(calls.imports).toHaveLength(1);
    });

    test('a cancel answered only after the import ended leaves the card showing how it ended', async ({ page }) => {
      const calls = await linkWaiting(page, { auth: () => signedOut });
      let job: Record<string, unknown> = { status: 'running', stage: 'awaiting_account', account_issue: 'account_not_linked' };
      let answerCancel = () => {};
      const cancelAnswered = new Promise<void>((resolve) => {
        answerCancel = resolve;
      });
      await page.route('**/admin/api/imports/jobs/*', (route) =>
        route.fulfill({ json: { job_id: 'job-1', request_id: 'attempt-1', duration_ms: 5, ...job } }));
      await page.route('**/admin/api/imports/jobs/*/cancel', async (route) => {
        // The import starts, and fails, before the gateway's answer arrives.
        job = {
          status: 'error',
          stage: 'importing',
          code: 'import_failed',
          message: 'Blender could not read the file.',
          retryable: false,
        };
        await cancelAnswered;
        return route.fulfill({
          status: 409,
          json: { status: 'error', code: 'job_not_cancellable', message: 'the import has started', retryable: false },
        });
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toContainText('Waiting for a Meshy account');

      await card.getByRole('button', { name: 'Cancel import' }).click();
      await expect(card).toContainText('Blender could not read the file.');
      const answered = page.waitForResponse((response) => response.url().endsWith('/cancel'));
      answerCancel();
      expect((await answered).status()).toBe(409);
      // Nothing follows the job any more: the late answer changes nothing.
      for (let look = 0; look < 3; look += 1) {
        await page.waitForTimeout(300);
        expect(await card.getByRole('button', { name: 'Importing…' }).count()).toBe(0);
        await expect(card).toContainText('Blender could not read the file.');
      }
      expect(calls.imports).toHaveLength(1);
    });

    test('an expired ticket sends the user back to the website', async ({ page }) => {
      const calls = await linkWaiting(page, {
        auth: () => signedIn('global'),
        jobs: [{ status: 'error', code: 'ticket_expired', message: 'The import ticket has expired.', retryable: true }],
      });
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toContainText('This link has expired. Go back to meshy.ai and send the model again.');
      await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeDisabled();
      expect(calls.imports).toHaveLength(1);
    });

    test('a gateway without the account asks to connect it', async ({ page }) => {
      // The status said signed in, but the gateway no longer has the sign-in.
      const calls = await linkWaiting(page, { auth: () => signedIn('global') });
      await page.route('**/admin/api/imports/import', (route) =>
        route.fulfill({
          status: 409,
          json: { status: 'error', code: 'account_not_linked', message: 'not linked', retryable: false },
        }));
      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      await expect(card).toContainText('Meshy DCC is not connected to a Meshy account yet.');
      await expect(card.getByRole('button', { name: 'Connect account' })).toBeVisible();
      expect(calls.confirm).toBe(1);
    });

    for (const locale of SUPPORTED_LOCALES) {
      test(`the card renders in ${locale}`, async ({ page }) => {
        await linkWaiting(page, { region: 'cn', auth: () => signedOut });
        await open(page, 'home', { locale });
        const card = page.locator('.pd-pending-card');
        await expect(card).toContainText('meshy.cn');
        await expect(card).toContainText('15');
        await expect(card).not.toContainText('product.');
        await expect(card).not.toContainText('{');
        if (locale !== 'en') await shot(page, `pending-import-signed-out-${locale}`);
      });
    }
  });

  for (const locale of SUPPORTED_LOCALES) {
    test(`every page renders in ${locale}`, async ({ page }) => {
      await open(page, 'home', { locale });
      await expect(page.locator('html')).not.toContainText('product.');
      await shot(page, `overview-${locale}`);
      for (const panel of ['connectors', 'skills', 'agents', 'settings', 'library']) {
        await page.goto(`/admin/?panel=${panel}`);
        await expect(page.locator('.pd-page')).toBeVisible();
        await expect(page.locator('.pd-page')).not.toContainText('product.');
        await expect(page.locator('.pd-page, .pd-sidebar').filter({ hasText: ' · ' })).toHaveCount(0);
        if (locale !== 'en') await shot(page, `${panel}-${locale}`);
      }
    });
  }
});

test('a Send To link explains system limits separately from release and Core updates', async ({ page }) => {
  let reads = 0;
  await page.route('**/admin/api/connectors', route => {
    reads++;
    return route.fulfill({ json: { catalog: { latest_checked: false }, dcc_types: [
      { dcc_type: '3dsmax', adapters: [{ catalog_install_available: false, unavailable_kind: 'unsupported_platform', supported_platforms: ['windows-x86_64'] }] },
      { dcc_type: 'maya', adapters: [{ catalog_install_available: false, unavailable_kind: 'core_upgrade_required', min_core_version: '1.2.3' }] },
      { dcc_type: 'c4d', adapters: [{ catalog_install_available: false, unavailable_kind: 'planned', version: '0.1.0' }] },
    ] } });
  });
  await open(page, 'connectors&dcc=3dsmax');
  const target = page.locator('.pd-list li[aria-current]');
  await expect(target).toContainText('Windows only');
  await expect(target.getByRole('button')).toHaveCount(0);
  await expect(page.locator('.pd-chips li')).toHaveText(['Cinema 4D']);
  await expect(page.getByText(/Meshy DCC Core 1.2.3/)).toBeVisible();
  await expect(page.getByText(/saved list/)).toBeVisible();
  const previous = reads;
  await page.getByRole('button', { name: 'Check for updates' }).click();
  await expect.poll(() => reads).toBeGreaterThan(previous);
  await page.locator('.pd-connector').filter({ hasText: 'Meshy DCC Core 1.2.3' }).getByRole('button', { name: 'Update', exact: true }).click();
  await expect(page.locator('.pd-installed-foot')).toBeInViewport();
});

test('a connector keeps progress and failure details across tabs', async ({ page }) => {
  await setPlatform(page, 'MacIntel');
  await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: { instances: [] } }));
  const sent: unknown[] = [];
  let finish!: () => void;
  const delay = new Promise<void>(resolve => { finish = resolve; });
  await page.route('**/admin/api/connectors/install', async route => {
    sent.push(route.request().postDataJSON());
    if (sent.length === 1) return route.fulfill({ json: { status: 'failed', error: {
      code: 'DCC_PATH_REQUIRED', message: 'Found more than one maya: /apps/A, /apps/B. Pass --dcc-path with the one to use.',
    } } });
    await delay;
    return route.fulfill({ json: { status: 'failed', error: { code: 'INSTALL_FAILED', message: 'host_never_started' } } });
  });
  await open(page, 'connectors&dcc=maya');
  const card = page.locator('.pd-list li[aria-current]');
  await card.getByRole('button', { name: 'Install', exact: true }).click();
  await card.getByRole('button', { name: '/apps/B' }).click();
  await expect(card.getByRole('status')).toContainText('Installing Maya');
  const nav = page.locator('.pd-sidebar');
  await nav.getByRole('button', { name: 'Agents', exact: true }).click();
  await nav.getByRole('button', { name: 'Connectors', exact: true }).click();
  const maya = page.locator('.pd-list li').filter({ hasText: 'Maya' });
  await expect(maya.getByRole('status')).toContainText('Installing Maya');
  finish();
  await expect(maya.getByRole('status')).toContainText('Open Maya once');
  await expect(maya.locator('pre')).toBeHidden();
  await maya.locator('summary').click();
  await expect(maya.locator('pre')).toContainText('host_never_started');
  await expect(maya.getByRole('button', { name: 'Copy' })).toBeVisible();
  expect(sent).toEqual([{ dcc_type: 'maya' }, { dcc_type: 'maya', dcc_path: '/apps/B' }]);
});

test('a connector install can request a path while Developer Logs is open', async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem('meshy-dcc-ui-developer', '1'));
  await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: { instances: [] } }));
  let finish!: () => void;
  const delay = new Promise<void>(resolve => { finish = resolve; });
  await page.route('**/admin/api/connectors/install', async route => {
    await delay;
    await route.fulfill({ json: { status: 'failed', error: { code: 'DCC_PATH_REQUIRED', message: 'maya was not found' } } });
  });
  await open(page, 'connectors&dcc=maya');
  const maya = page.locator('.pd-list li').filter({ hasText: 'Maya' });
  await maya.getByRole('button', { name: 'Install', exact: true }).click();
  await expect(maya.getByRole('status')).toContainText('Installing Maya');
  const nav = page.locator('.pd-sidebar');
  await nav.getByRole('button', { name: 'Developer' }).click();
  await nav.getByRole('button', { name: 'Logs', exact: true }).click();
  await expect(page).toHaveURL(/panel=logs/);
  const response = page.waitForResponse('**/admin/api/connectors/install');
  finish();
  await response;
  await nav.getByRole('button', { name: 'Connectors', exact: true }).click();
  await expect(maya.getByRole('textbox')).toBeVisible();
  await expect(maya.getByRole('status')).toContainText('Maya was not found');
});

test('a partial connector report with an error does not claim success', async ({ page }) => {
  await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: { instances: [] } }));
  await page.route('**/admin/api/connectors/install', route => route.fulfill({ json: {
    status: 'partial', error: { code: 'ROLLBACK_FAILED', message: 'Could not restore files' },
  } }));
  await open(page, 'connectors&dcc=maya');
  const maya = page.locator('.pd-list li[aria-current]');
  await maya.getByRole('button', { name: 'Install', exact: true }).click();
  await expect(maya.getByRole('status')).toContainText('Installation failed');
  await maya.locator('summary').click();
  await expect(maya.locator('pre')).toContainText('Could not restore files');
});

test('the same connector can be installed on a supported machine', async ({ page }) => {
  await page.route('**/admin/api/connectors', route => route.fulfill({ json: { dcc_types: [
    { dcc_type: '3dsmax', adapters: [{ catalog_install_available: true, supported_platforms: ['windows-x86_64'] }] },
  ] } }));
  await setPlatform(page, 'Win32');
  await page.route('**/admin/api/connectors/install', route => route.fulfill({ json: {
    status: 'failed', error: { code: 'DCC_PATH_REQUIRED', message: '3dsmax was not found' },
  } }));
  await open(page, 'connectors&dcc=3dsmax');
  const card = page.locator('.pd-list li[aria-current]');
  await expect(card).not.toContainText('Open 3ds Max at least once');
  await card.getByRole('button', { name: 'Install' }).click();
  await expect(card).toContainText('Open 3ds Max at least once');
  await expect(card.getByRole('textbox')).toHaveAttribute('placeholder', /C:\\Program Files/);
});

test('a system with no compatible connectors gets one page notice and no available count', async ({ page }) => {
  await page.route('**/admin/api/connectors', route => route.fulfill({ json: { dcc_types:
    ['3dsmax', 'maya'].map(dcc_type => ({ dcc_type, adapters: [{
      catalog_install_available: false, unavailable_kind: 'unsupported_platform', version: '1.0.0',
    }] })),
  } }));
  await open(page, 'connectors');
  await expect(page.getByText(/No connectors are available for this system/)).toHaveCount(1);
  await expect(page.locator('.pd-chips')).toHaveCount(0);
  await page.locator('.pd-sidebar').getByRole('button', { name: 'Overview', exact: true }).click();
  const tile = page.locator('.pd-stat').filter({ hasText: 'Connectors' });
  await expect(tile).toContainText('installed');
  await expect(tile).not.toContainText('more available');
});

const LIBRARY_ITEMS = ['Crate', 'Lighthouse', 'Workbench', 'Cedar'].map((name, i) =>
  ({ id: `task-${i}`, name, status: 'SUCCEEDED', model_urls: { glb: 'https://assets.meshy.ai/models/1/crate.glb' } }));

function importTarget(dcc: string, id: string, name: string, extra: Record<string, unknown> = {}) {
  return {
    instance_id: `${id}-0000-4000-8000-000000000001`, instance_short: id, dcc_type: dcc, display_name: name,
    status: 'available', import_supported: true, unsupported_reason: null, upgrade_command: null,
    import_contract: {
      formats: ['glb'], accepts_animation: true, max_file_size_mb: 1024,
      supports_project_open_options: dcc === 'substance3d_painter',
    },
    ...extra,
  };
}

const FILTERS = ['all', 'untextured', 'textured', 'animation'];
const LIBRARY = {
  models: LIBRARY_ITEMS.map((item, i) => ({ ...item, group: ['textured', 'untextured', 'textured', 'animation'][i] })),
  images: [{ id: 'picture-0', name: 'Harbor sketch', status: 'SUCCEEDED', group: 'picture' }],
};

/// The library as Meshy's `list_tasks` definition has it: a value outside an
/// enum is refused, and pictures take no filter.
function answerLibrary(route: Route) {
  const query = new URL(route.request().url()).searchParams;
  const kind = query.get('kind') || 'models';
  const filter = query.get('filter') || 'all';
  const refuse = (property: string, value: string, allowed: string[]) => route.fulfill({ status: 400, json: {
    ok: false, error: 'cloud_mcp_error', message: `validating /properties/${property}: enum: ${value} does not equal any of: [${allowed.join(' ')}]`,
  } });
  if (kind !== 'models' && kind !== 'images') return refuse('kind', kind, ['models', 'images']);
  if (!FILTERS.includes(filter)) return refuse('filter', filter, FILTERS);
  if (kind === 'images' && filter !== 'all') return refuse('filter', filter, ['all']);
  const tasks = LIBRARY[kind].filter(({ group }) => filter === 'all' || filter === group);
  const [page, size] = [Number(query.get('page') ?? 1), Number(query.get('page_size') ?? 10)];
  return route.fulfill({ json: { ok: true, data: { tasks: tasks.slice((page - 1) * size, page * size), total: tasks.length, page, page_size: size } } });
}

async function mockLibrary(page: Page, options: { signedIn?: boolean; targets?: unknown[]; library?: (route: Route) => unknown } = {}) {
  await page.route('**/admin/api/cloud/auth/status', route => route.fulfill({ json: options.signedIn === false
    ? { ok: true, signed_in: false, source: 'none', expired: false, has_refresh_token: false }
    : { ok: true, signed_in: true, source: 'o_auth_store', region: 'global', expired: false, has_refresh_token: true, generation: 1 } }));
  await page.route('**/admin/api/cloud/library?**', options.library ?? answerLibrary);
  await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: {
    protocol_version: 2, instances: options.targets ?? [importTarget('unity', '1a2b3c4d', 'Unity')], installed_dccs: [], install_commands: [],
  } }));
}

/// Visible controls in `scope`, by position: their rows, and any that overlap,
/// break their text over two lines or leave the page.
async function controlLayout(page: Page, scope: string) {
  return page.locator(scope).first().evaluate((root) => {
    const boxes = [...root.querySelectorAll('button, input')].map((el) => ({ el, box: el.getBoundingClientRect() }));
    const problems: string[] = [];
    for (const [i, { el, box }] of boxes.entries()) {
      const name = el.textContent || el.getAttribute('aria-label') || el.tagName;
      if (box.left < 0 || box.right > document.documentElement.clientWidth) problems.push(`outside: ${name}`);
      if (box.height > 32) problems.push(`tall: ${name}`);
      if (el.tagName === 'BUTTON') {
        const range = document.createRange();
        range.selectNodeContents(el.getAttribute('role') === 'combobox' ? el.firstElementChild! : el);
        if (new Set([...range.getClientRects()].map((r) => Math.round(r.bottom))).size > 1) problems.push(`wrapped: ${name}`);
      }
      for (const other of boxes.slice(i + 1)) {
        const b = other.box;
        if (box.left < b.right - 0.5 && b.left < box.right - 0.5 && box.top < b.bottom - 0.5 && b.top < box.bottom - 0.5) problems.push(`overlap: ${name}`);
      }
    }
    if (document.documentElement.scrollWidth > document.documentElement.clientWidth) problems.push('page scrolls sideways');
    const rows = [...new Set(boxes.map(({ box }) => Math.round(box.top + box.height / 2)))].sort((a, b) => a - b);
    return { rows, problems };
  });
}

const firstCardTop = (page: Page) => page.locator('.pd-library-card').first().evaluate((el) => el.getBoundingClientRect().top + window.scrollY);

const LONG_TARGETS = [
  importTarget('substance3d_painter', '9f8e7d6c', 'Moonlit harbor lighthouse keeper cottage final final v12'),
  importTarget('unity', '1a2b3c4d', 'Unity'),
  importTarget('blender', '5e6f7a8b', 'Blender', { import_supported: false, unsupported_reason: 'adapter_upgrade_required', upgrade_command: 'x' }),
];

test.describe('the library toolbar', () => {
  test('keeps the account in the title row and every control on one plain row at 1280px', async ({ page }) => {
    await mockLibrary(page);
    await open(page, 'library');
    await expect(page.getByText('Crate')).toBeVisible();
    const heading = await page.getByRole('heading', { level: 1 }).boundingBox();
    const signOut = await page.getByRole('button', { name: 'Sign out' }).boundingBox();
    expect(signOut!.y).toBeLessThan(heading!.y + heading!.height);
    expect(signOut!.x + signOut!.width).toBeCloseTo(1248, 0);
    await expect(page.locator('.pd-page')).toContainText('Signed in');
    await expect(page.locator('.pd-page')).toContainText('Global');
    await expect(page.locator('.pd-page')).not.toContainText(/OAuth|mcp\.meshy|GLOBAL|[Tt]oken/);
    const toolbar = page.locator('.pd-library-toolbar');
    await expect(toolbar).toHaveCSS('background-color', 'rgba(0, 0, 0, 0)');
    const layout = await controlLayout(page, '.pd-library-toolbar');
    expect(layout.problems).toEqual([]);
    expect(layout.rows).toHaveLength(1);
    const heights = await toolbar.locator('.pd-segmented, input, .pd-select, .pd-btn').evaluateAll((els) => els.map((el) => el.getBoundingClientRect().height));
    expect(heights).toEqual([32, 32, 32, 32]);
    expect(await firstCardTop(page)).toBeLessThanOrEqual(160);
  });

  test('stacks into four rows on a phone with the first model near the top', async ({ page }) => {
    await mockLibrary(page);
    await open(page, 'library');
    await page.setViewportSize({ width: 390, height: 844 });
    await expect(page.getByText('Crate')).toBeVisible();
    const box = async (name: string, role: 'button' | 'combobox') => (await page.getByRole(role, { name }).boundingBox())!;
    const middle = (b: { y: number; height: number }) => Math.round(b.y + b.height / 2);
    const [images, refresh, filter, target] = [
      await box('Images', 'button'), await box('Refresh', 'button'), await box('Filter', 'combobox'), await box('Target DCC', 'combobox'),
    ];
    expect(middle(images)).toBe(middle(refresh));
    expect(middle(filter)).toBeGreaterThan(middle(refresh));
    expect(middle(target)).toBeGreaterThan(middle(filter));
    expect(filter.x).toBeCloseTo(16, 0);
    for (const b of [refresh, filter, target]) expect(b.x + b.width).toBeCloseTo(374, 0);
    expect((await controlLayout(page, '.pd-library-toolbar')).problems).toEqual([]);
    const withFilter = await firstCardTop(page);
    expect(withFilter).toBeLessThanOrEqual(300);
    // Pictures have no filter, and its row goes with it.
    await page.getByRole('button', { name: 'Images' }).click();
    await expect(page.getByText('Harbor sketch')).toBeVisible();
    expect(await firstCardTop(page)).toBeCloseTo(withFilter - filter.height - 8, 0);
  });

  test('filters models the way Meshy does and offers no filter for images', async ({ page }) => {
    const asked: Array<string | null> = [];
    await mockLibrary(page, { library: (route) => {
      asked.push(new URL(route.request().url()).searchParams.get('filter'));
      return answerLibrary(route);
    } });
    await open(page, 'library');
    const names = page.locator('.pd-library-card-title');
    const filter = page.getByRole('combobox', { name: 'Filter' });
    await expect(names).toHaveText(['Crate', 'Lighthouse', 'Workbench', 'Cedar']);
    await expect(page.getByRole('searchbox')).toHaveCount(0);
    await filter.click();
    const offered = page.getByRole('listbox').getByRole('option');
    await expect(offered).toHaveText(['All', 'Untextured', 'Textured', 'Animation']);
    expect(await offered.evaluateAll((els) => els.map((el) => el.getAttribute('data-value')))).toEqual(FILTERS);
    await page.keyboard.press('Escape');
    for (const [label, expected] of [
      ['Untextured', ['Lighthouse']], ['Textured', ['Crate', 'Workbench']], ['Animation', ['Cedar']],
      ['All', ['Crate', 'Lighthouse', 'Workbench', 'Cedar']],
    ] as const) {
      await choose(filter, { label });
      await expect(names).toHaveText([...expected]);
      await expect(page.locator('.pd-error')).toHaveCount(0);
    }
    await choose(filter, { label: 'Animation' });
    await expect(names).toHaveText(['Cedar']);
    await page.getByRole('button', { name: 'Images' }).click();
    await expect(names).toHaveText(['Harbor sketch']);
    await expect(filter).toHaveCount(0);
    await page.getByRole('button', { name: 'Models' }).click();
    await expect(filter).toHaveAttribute('value', 'animation');
    await expect(names).toHaveText(['Cedar']);
    expect(new Set(asked)).toEqual(new Set([null, 'untextured', 'textured', 'animation']));
  });

  test('a new filter starts at page one, and a failed one keeps the list', async ({ page }) => {
    const many = Array.from({ length: 21 }, (_, i) => ({ id: `many-${i}`, name: `Model ${i + 1}`, status: 'SUCCEEDED', formats: ['glb'] }));
    let failing = false;
    await mockLibrary(page, { library: (route) => {
      const query = new URL(route.request().url()).searchParams;
      if (failing) return route.fulfill({ status: 502, json: { ok: false, error: 'cloud_unavailable', message: 'x' } });
      if (query.get('kind') === 'images' || query.get('filter')) return answerLibrary(route);
      const start = (Number(query.get('page')) - 1) * 20;
      return route.fulfill({ json: { ok: true, data: { tasks: many.slice(start, start + 20), total: 21 } } });
    } });
    await open(page, 'library');
    const names = page.locator('.pd-library-card-title');
    const filter = page.getByRole('combobox', { name: 'Filter' });
    await expect(names).toHaveCount(20);
    await page.getByRole('button', { name: 'Next' }).click();
    await expect(names).toHaveText(['Model 21']);
    await choose(filter, { label: 'Textured' });
    await expect(names).toHaveText(['Crate', 'Workbench']);
    await expect(page.getByText('Page 1', { exact: true })).toBeVisible();

    failing = true;
    await choose(filter, { label: 'Untextured' });
    await expect(page.locator('.pd-error')).toContainText('Meshy had a problem.');
    await expect(page.locator('.pd-error')).toContainText('Still showing the previous list.');
    await expect(names).toHaveText(['Crate', 'Workbench']);
    // Models never stand in for images that did not load.
    await page.getByRole('button', { name: 'Images' }).click();
    await expect(page.locator('.pd-error')).toContainText('Meshy had a problem.');
    await expect(page.locator('.pd-error')).not.toContainText('previous list');
    await expect(names).toHaveCount(0);

    failing = false;
    await page.getByRole('button', { name: 'Models' }).click();
    await page.getByRole('button', { name: 'Refresh' }).click();
    await expect(names).toHaveText(['Lighthouse']);
    await expect(page.locator('.pd-error')).toHaveCount(0);
  });

  test('signing out drops the list, so the next account never sees it', async ({ page }) => {
    // Sign-ins count from one again after a sign-out, so both share a generation.
    let signedIn = true;
    let signIns = 1;
    let answer: 'list' | 'wait' | 'fail' = 'list';
    let release = () => {};
    await mockLibrary(page, { library: async (route) => {
      if (answer === 'list') return answerLibrary(route);
      if (answer === 'wait') await new Promise<void>((resolve) => { release = resolve; });
      return route.fulfill({ status: 502, json: { ok: false, error: 'cloud_unavailable', message: 'x' } });
    } });
    await page.route('**/admin/api/cloud/auth/status', route => route.fulfill({ json: signedIn
      ? { ok: true, signed_in: true, source: 'o_auth_store', region: 'global', expired: false, has_refresh_token: true, generation: 1, session: `session-${signIns}` }
      : { ok: true, signed_in: false, source: 'none', expired: false, has_refresh_token: false } }));
    await page.route('**/admin/api/cloud/auth/logout', (route) => {
      signedIn = false;
      return route.fulfill({ json: { ok: true, signed_in: false } });
    });
    await page.route('**/admin/api/cloud/auth/login', (route) => {
      signedIn = true;
      signIns += 1;
      return route.fulfill({ status: 202, json: { ok: true, status: 'awaiting_browser', authorize_url: 'about:blank', region: 'global' } });
    });
    await page.addInitScript(() => { window.open = () => null; });
    await open(page, 'library');
    const cards = page.locator('.pd-library-card');
    await expect(cards).toHaveCount(4);
    await page.getByRole('button', { name: 'Sign out' }).click();
    const signIn = page.getByRole('button', { name: 'Sign in with Meshy' });
    await expect(signIn).toBeVisible();
    answer = 'wait';
    await signIn.click();
    await expect(page.getByRole('button', { name: 'Sign out' })).toBeVisible();
    await expect(page.locator('.pd-library-toolbar')).toBeVisible();
    expect(await cards.count()).toBe(0);
    release();
    await expect(page.locator('.pd-error')).toContainText('Meshy had a problem.');
    await expect(cards).toHaveCount(0);
  });

  /// A gateway whose account changes outside the page. Every sign-in has
  /// generation 1; `session` tells them apart, and a request for another
  /// session is refused as the gateway does.
  async function mockAccounts(page: Page) {
    const state = {
      account: 'a',
      source: 'o_auth_store',
      fails: '' as string,
      held: null as null | { filter: string; release: Promise<void> },
      sent: [] as Array<Record<string, unknown>>,
    };
    const accountOf = (session: unknown) => (session && session !== `session-${state.account}` ? null : state.account);
    const changed = { status: 409, json: { ok: false, error: 'account_changed', message: 'x' } };
    await mockLibrary(page, { library: async (route) => {
      const query = new URL(route.request().url()).searchParams;
      const filter = query.get('filter') ?? 'all';
      const owner = accountOf(query.get('session'));
      if (!owner) return route.fulfill(changed);
      if (state.held?.filter === filter) await state.held.release;
      if (state.fails === owner) return route.fulfill({ status: 502, json: { ok: false, error: 'cloud_unavailable', message: 'x' } });
      return route.fulfill({ json: { ok: true, data: { tasks: [{ id: `${owner}-${filter}`, name: `Model of ${owner} ${filter}`, formats: ['glb'] }] } } });
    } });
    await page.route('**/admin/api/cloud/auth/status', route => route.fulfill({ json: {
      ok: true, signed_in: true, source: state.source, region: 'global', expired: false, has_refresh_token: true,
      generation: state.source === 'env_api_key' ? null : 1, session: `session-${state.account}`,
    } }));
    await page.route('**/admin/api/cloud/library/resolve-download', (route) => {
      const body = route.request().postDataJSON();
      state.sent.push(body);
      return accountOf(body.session)
        ? route.fulfill({ json: { ok: true, url: 'https://assets.meshy.ai/models/1/a.glb', format: 'glb', task_id: body.task_id } })
        : route.fulfill(changed);
    });
    return state;
  }

  test('an account switched in a terminal or another tab never mixes two lists', async ({ page }) => {
    const gateway = await mockAccounts(page);
    await open(page, 'library');
    const names = page.locator('.pd-library-card-title');
    const filter = page.getByRole('combobox', { name: 'Filter' });
    await expect(names).toHaveText(['Model of a all']);
    await choose(filter, 'textured');
    await expect(names).toHaveText(['Model of a textured']);
    let release = () => {};
    gateway.held = { filter: 'untextured', release: new Promise<void>((resolve) => { release = resolve; }) };
    await choose(filter, 'untextured');

    // The next account's first list fails: nothing of the last one stands in.
    gateway.account = 'b';
    gateway.fails = 'b';
    await choose(filter, 'animation');
    await expect(page.locator('.pd-error')).toContainText('Meshy had a problem.');
    await expect(page.locator('.pd-error')).not.toContainText('previous list');
    await expect(names).toHaveCount(0);
    // The last account's answer that was still on its way changes nothing.
    gateway.fails = '';
    gateway.held = null;
    release();
    await choose(filter, 'all');
    await expect(names).toHaveText(['Model of b all']);
    await choose(filter, 'untextured');
    await expect(names).toHaveText(['Model of b untextured']);

    // Left alone, the page notices by itself.
    gateway.account = 'c';
    await expect(names).toHaveText(['Model of c untextured'], { timeout: 8_000 });
  });

  test('a send goes out only for the account whose list it is', async ({ page }) => {
    const gateway = await mockAccounts(page);
    const imports: unknown[] = [];
    await page.route('**/admin/api/imports/import', (route) => { imports.push(1); return route.abort(); });
    await open(page, 'library');
    const card = page.locator('.pd-library-card');
    await expect(card).toContainText('Model of a all');
    gateway.account = 'b';
    await card.getByRole('button', { name: /Send to/ }).click();
    await expect(card).toContainText('Model of b all');
    expect(gateway.sent).toEqual([expect.objectContaining({ task_id: 'a-all', session: 'session-a' })]);
    expect(imports).toEqual([]);
  });

  test('signing out onto an API key drops the list of the sign-in', async ({ page }) => {
    const gateway = await mockAccounts(page);
    await page.route('**/admin/api/cloud/auth/logout', (route) => {
      gateway.account = 'key';
      gateway.source = 'env_api_key';
      return route.fulfill({ json: { ok: true, signed_in: false } });
    });
    await open(page, 'library');
    const names = page.locator('.pd-library-card-title');
    await expect(names).toHaveText(['Model of a all']);
    await page.getByRole('button', { name: 'Sign out' }).click();
    await expect(names).toHaveText(['Model of key all']);
    gateway.account = 'b';
    gateway.source = 'o_auth_store';
    gateway.fails = 'b';
    await expect(page.locator('.pd-error')).toContainText('Meshy had a problem.', { timeout: 8_000 });
    await expect(names).toHaveCount(0);
    gateway.fails = '';
    await page.getByRole('button', { name: 'Refresh' }).click();
    await expect(names).toHaveText(['Model of b all']);
  });

  for (const locale of SUPPORTED_LOCALES) {
    test(`says what to do when Meshy fails, never what the server said, in ${locale}`, async ({ page }) => {
      const text = JSON.parse(await readFile(path.join(import.meta.dirname, `../src/locales/${locale}/product.json`), 'utf8'));
      const canary = 'HTTP status 500 from http://127.0.0.1/mcp: TRACE_CANARY panic at tasks.go:42';
      let code = '';
      await mockLibrary(page, { library: (route) => code
        ? route.fulfill({ status: 502, json: { ok: false, error: code, message: canary } }) : answerLibrary(route) });
      let sendCode = 'download_refused';
      await page.route('**/admin/api/cloud/library/resolve-download', route =>
        route.fulfill({ status: 502, json: { ok: false, error: sendCode, message: canary } }));
      await open(page, 'library', { locale });
      const card = page.locator('.pd-library-card').first();
      for (const [sent, key] of [
        ['download_refused', 'download'], ['task_not_found', 'notFound'], ['not_signed_in', 'signIn'], ['anything_else', 'unavailable'],
      ]) {
        sendCode = sent;
        await card.locator('.pd-library-card-foot button').click();
        await expect(card.locator('.pd-error')).toHaveText(text[`cloud.error.${key}`]);
      }
      const error = page.locator('.pd-library > .pd-card .pd-error');
      const refresh = page.locator('.pd-library-toolbar > .pd-btn').last();
      for (const [sent, key] of [
        ['cloud_unreachable', 'unreachable'], ['cloud_unavailable', 'unavailable'], ['cloud_request_refused', 'update'],
        ['cloud_rate_limited', 'rateLimited'], ['api_key_permissions', 'permissions'], ['account_blocked', 'blocked'],
        ['sign_in_unreadable', 'signIn'], ['cloud_mcp_error', 'unavailable'],
      ]) {
        code = sent;
        await refresh.click();
        await expect(error).toContainText(text[`cloud.error.${key}`]);
        await expect(page.locator('body')).not.toContainText(/CANARY|tasks\.go|127\.0\.0\.1/);
      }
    });
  }

  for (const locale of SUPPORTED_LOCALES) {
    test(`fits long names and every state in ${locale}`, async ({ page }) => {
      let mode: 'items' | 'empty' | 'failed' | 'loading' = 'items';
      let targets: unknown[] = LONG_TARGETS;
      await mockLibrary(page, { library: (route) => {
        if (mode === 'loading') return undefined;
        return mode === 'failed' ? route.fulfill({ status: 502, json: { error: 'upstream', message: 'Meshy did not answer.' } })
          : route.fulfill({ json: { ok: true, data: { items: mode === 'items' ? LIBRARY_ITEMS : [] } } });
      } });
      await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: { instances: targets, installed_dccs: [] } }));
      for (const state of ['items', 'empty', 'failed', 'loading', 'no-target'] as const) {
        mode = state === 'no-target' ? 'items' : state;
        targets = state === 'no-target' ? [] : LONG_TARGETS;
        await open(page, 'library', { locale });
        await expect(page.locator('.pd-library-toolbar')).toBeVisible();
        await expect(page.locator('.pd-library-toolbar').getByRole('combobox')).toHaveCount(targets.length ? 3 : 1);
        if (state === 'items') await expect(page.locator('.pd-library-card')).toHaveCount(4);
        if (state === 'failed') await expect(page.locator('.pd-error')).toBeVisible();
        for (const width of [1280, 1024, 800, 600, 390, 320]) {
          await page.setViewportSize({ width, height: 900 });
          for (const scope of ['.pd-library-toolbar', '.pd-library-head']) {
            const layout = await controlLayout(page, scope);
            expect(layout.problems, `${state} ${width} ${scope}`).toEqual([]);
            if (width === 1280) expect(layout.rows, `${state} ${scope}`).toHaveLength(1);
          }
        }
      }
    });

    test(`signs in from one row in ${locale}`, async ({ page }) => {
      await page.addInitScript(() => { window.open = () => null; });
      await mockLibrary(page, { signedIn: false });
      let answer: 'fail' | 'start' = 'fail';
      await page.route('**/admin/api/cloud/auth/login', route => answer === 'fail'
        ? route.fulfill({ status: 502, json: { error: 'upstream', message: 'Meshy did not answer.' } })
        : route.fulfill({ status: 202, json: { ok: true, status: 'awaiting_browser', authorize_url: 'https://www.meshy.ai/oauth/authorize?x=1', region: 'global' } }));
      await open(page, 'library', { locale });
      const row = page.locator('.pd-library-signin');
      const signIn = row.locator('.pd-btn.primary');
      await expect(signIn).toBeVisible();
      await expect(row).not.toContainText('OAuth');
      const text = (await row.locator('p').boundingBox())!;
      const [region, button] = [(await row.getByRole('combobox').boundingBox())!, (await signIn.boundingBox())!];
      expect([region.height, button.height]).toEqual([32, 32]);
      expect(region.y).toBe(button.y);
      expect(Math.abs(text.y + text.height / 2 - (button.y + 16))).toBeLessThan(2);
      expect(text.height).toBeLessThan(24);
      expect(button.x + button.width).toBeCloseTo(1248, 0);
      await signIn.click();
      await expect(page.getByRole('alert')).toContainText('Meshy did not answer.');
      answer = 'start';
      await signIn.click();
      await expect(page.locator('.pd-banner a')).toBeVisible();
      for (const width of [1280, 390, 320]) {
        await page.setViewportSize({ width, height: 900 });
        expect((await controlLayout(page, '.pd-library-signin')).problems, `${width}`).toEqual([]);
      }
    });
  }
});

test('connector installs wait while Core does not answer and resume by themselves', async ({ page }) => {
  await page.route('**/admin/api/imports/targets', route => route.fulfill({ json: { instances: [] } }));
  let down = false;
  let installs = 0;
  await page.route('**/admin/api/health', route => down ? route.abort() : route.fallback());
  await page.route('**/admin/api/connectors', route => down ? route.abort() : route.fulfill({ json: {
    catalog: { latest_checked: true },
    installed: [{ dcc_type: 'godot', project: '/Games/Island', adapter_version: '0.1.0', installed_at: 1 }],
    dcc_types: ['blender', 'unity', 'godot'].map(dcc_type => ({ dcc_type, adapters: [
      { version: '0.2.0', catalog_install_available: true, per_project: dcc_type !== 'blender' },
    ] })),
  } }));
  await page.route('**/admin/api/connectors/install', route => { installs++; return route.abort(); });
  await page.route('**/admin/api/connectors/unity/projects', route => route.fulfill({ json: {
    projects: [{ path: '/Games/Sky', name: 'Sky', last_modified_unix: 1, source: 'unity_hub', installed: false }],
  } }));
  await open(page, 'connectors');
  const row = (name: string) => page.locator('.pd-connector').filter({ has: page.getByRole('heading', { name, exact: true }) });
  await row('Unity').getByRole('button', { name: 'Choose project' }).click();
  const actions = [
    row('Blender').getByRole('button', { name: 'Install' }),
    row('Unity').getByRole('button', { name: /Sky/ }),
    row('Godot').getByRole('button', { name: /Update/ }),
    row('Godot').getByRole('button', { name: 'Add to another project' }),
  ];
  for (const action of actions) await expect(action).toBeEnabled();
  const notice = page.getByRole('alert').filter({ hasText: 'meshy-dcc ui' });
  await expect(notice).toHaveCount(0);

  down = true;
  await expect(notice).toBeVisible({ timeout: 15_000 });
  await expect(notice).toContainText('Meshy DCC Core');
  for (const action of actions) await expect(action).toBeDisabled();
  await expect(row('Unity').getByRole('button', { name: 'Cancel' })).toBeEnabled();
  // A text button sits past the column edge, so it stays plain when it waits.
  await expect(actions[3]).toHaveCSS('background-color', 'rgba(0, 0, 0, 0)');
  expect((await notice.boundingBox())!.y).toBeLessThan((await page.locator('.pd-connector').first().boundingBox())!.y);
  // A failed list read says nothing the notice does not, and clears with it.
  await page.getByRole('button', { name: 'Check for updates' }).click();
  await expect(page.getByRole('button', { name: 'Check for updates' })).toBeEnabled({ timeout: 10_000 });
  await expect(page.getByRole('alert')).toHaveCount(1);

  down = false;
  await expect(notice).toHaveCount(0, { timeout: 15_000 });
  await expect(page.getByRole('alert')).toHaveCount(0);
  for (const action of actions) await expect(action).toBeEnabled();
  expect(installs).toBe(0);
});

/// Every dropdown on the user-facing pages, by the page state that shows it,
/// with the message that names it.
const DROPDOWN_PAGES = [
  {
    name: 'library',
    show: async (page: Page, locale: string) => {
      await mockLibrary(page, { targets: LONG_TARGETS });
      await open(page, 'library', { locale });
    },
    names: ['product.library.filter', 'product.library.targetDcc', 'product.pendingImport.conflictPolicyLabel'],
  },
  {
    name: 'library sign-in',
    show: async (page: Page, locale: string) => {
      await mockLibrary(page, { signedIn: false });
      await open(page, 'library', { locale });
    },
    names: ['product.cloud.region'],
  },
  {
    name: 'settings',
    show: async (page: Page, locale: string) => {
      await mockLibrary(page, { signedIn: false });
      await open(page, 'settings', { locale });
    },
    names: ['product.settings.language', 'product.settings.appearance', 'product.cloud.region'],
  },
  {
    name: 'waiting import',
    show: async (page: Page, locale: string) => {
      await mockLinkImport(page, {
        dcc: 'substance3d_painter',
        instances: ['a1a1a1a1-0000-4000-8000-00000000000a', 'b2b2b2b2-0000-4000-8000-00000000000b'],
      });
      await open(page, 'home', { locale });
    },
    names: ['product.pendingImport.instanceLabel', 'product.pendingImport.conflictPolicyLabel'],
  },
];

test.describe('dropdowns', () => {
  for (const locale of SUPPORTED_LOCALES) {
    for (const { name, show, names } of DROPDOWN_PAGES) {
      test(`${name}: every arrow sits level inside its box, clear of the text, in ${locale}`, async ({ page }) => {
        const text = JSON.parse(await readFile(path.join(import.meta.dirname, `../src/locales/${locale}/product.json`), 'utf8'));
        await show(page, locale);
        const main = page.locator('.pd-stage');
        for (const key of names) await expect(main.getByRole('combobox', { name: text[key.slice('product.'.length)] })).toBeVisible();
        await expect(main.getByRole('combobox')).toHaveCount(names.length);
        for (const width of [1280, 390]) {
          await page.setViewportSize({ width, height: 900 });
          const problems = await main.getByRole('combobox').evaluateAll((boxes) => boxes.flatMap((el) => {
            const [label, arrow] = [el.querySelector('span'), el.querySelector('svg')];
            const name = el.textContent;
            if (!label || !arrow) return [`${name}: no arrow of its own`];
            const [box, words, icon] = [el, label, arrow].map((part) => part.getBoundingClientRect());
            const style = getComputedStyle(el);
            const right = box.right - parseFloat(style.borderRightWidth) - icon.right;
            const left = words.left - box.left - parseFloat(style.borderLeftWidth);
            const drift = Math.abs(icon.top + icon.height / 2 - (box.top + box.height / 2));
            return [
              right < 9.95 || right > 12.05 ? `${name}: arrow ${right}px from the edge` : '',
              drift > 0.5 ? `${name}: arrow ${drift}px off centre` : '',
              icon.left - words.right < 7.95 ? `${name}: arrow ${icon.left - words.right}px from the text` : '',
              Math.abs(left - 12) > 0.05 ? `${name}: text ${left}px from the edge` : '',
              Math.abs(icon.width - 16) > 0.05 || Math.abs(box.height - 32) > 0.05 ? `${name}: ${icon.width}px arrow, ${box.height}px box` : '',
              box.left < 0 || box.right > document.documentElement.clientWidth ? `${name}: outside the page` : '',
            ].filter(Boolean);
          }));
          expect(problems, `${width}`).toEqual([]);
        }
      });
    }
  }

  test('work from the keyboard and hand the focus back', async ({ page }) => {
    const asked: Array<string | null> = [];
    await mockLibrary(page, { targets: LONG_TARGETS, library: (route) => {
      asked.push(new URL(route.request().url()).searchParams.get('filter'));
      return answerLibrary(route);
    } });
    await open(page, 'library');
    const names = page.locator('.pd-library-card-title');
    const filter = page.getByRole('combobox', { name: 'Filter' });
    const option = (name: string) => page.getByRole('option', { name, exact: true });
    const { keyboard } = page;
    await expect(names).toHaveCount(4);
    await page.getByRole('button', { name: 'Images' }).focus();
    await keyboard.press('Tab');
    await expect(filter).toBeFocused();
    await expect(filter).not.toHaveCSS('outline-style', 'none');

    for (const key of ['Enter', 'Space', 'ArrowDown', 'ArrowUp']) {
      await keyboard.press(key);
      await expect(page.getByRole('listbox', { name: 'Filter' })).toBeVisible();
      await expect(option('All')).toBeFocused();
      await expect(option('All')).toHaveAttribute('aria-selected', 'true');
      await keyboard.press('ArrowDown');
      await expect(option('Untextured')).toBeFocused();
      await expect(option('Untextured')).not.toHaveCSS('background-color', 'rgba(0, 0, 0, 0)');
      await keyboard.press('Escape');
      await expect(page.getByRole('listbox')).toHaveCount(0);
      await expect(filter).toBeFocused();
      await expect(filter).toHaveAttribute('value', 'all');
    }
    expect(new Set(asked)).toEqual(new Set([null]));

    await keyboard.press('Enter');
    await expect(option('All')).toBeFocused();
    await keyboard.press('a');
    await keyboard.press('n');
    await expect(option('Animation')).toBeFocused();
    await keyboard.press('Enter');
    await expect(filter).toBeFocused();
    await expect(names).toHaveText(['Cedar']);
    await keyboard.press('Space');
    await expect(option('Animation')).toBeFocused();
    await keyboard.press('ArrowUp');
    await expect(option('Textured')).toBeFocused();
    await keyboard.press('Space');
    await expect(filter).toBeFocused();
    await expect(names).toHaveText(['Crate', 'Workbench']);
    // Closed, a first letter picks at once, as in a system list.
    await keyboard.press('u');
    await expect(names).toHaveText(['Lighthouse']);

    // Something that cannot be chosen is passed over.
    await keyboard.press('Tab');
    await expect(page.getByRole('combobox', { name: 'Target DCC' })).toBeFocused();
    await keyboard.press('Enter');
    await expect(page.getByRole('option', { name: /^Substance/ })).toBeFocused();
    await keyboard.press('End');
    await expect(page.getByRole('option', { name: /^Unity/ })).toBeFocused();
    await expect(page.getByRole('option', { name: /^Blender/ })).toHaveAttribute('aria-disabled', 'true');
  });

  test('open a menu that fits its choices, the window and a long list', async ({ page }) => {
    const many = Array.from({ length: 20 }, (_, i) => importTarget('unity', `1a2b3c${i + 10}`, `Unity project ${i + 1}`));
    await mockLibrary(page, { targets: [LONG_TARGETS[0], ...many] });
    await open(page, 'library');
    const menu = page.getByRole('listbox');
    const filter = page.getByRole('combobox', { name: 'Filter' });
    const target = page.getByRole('combobox', { name: 'Target DCC' });
    await expect(page.locator('.pd-library-card')).toHaveCount(4);
    for (const width of [1280, 390]) {
      await page.setViewportSize({ width, height: 700 });
      for (const select of [filter, target]) {
        const box = (await select.boundingBox())!;
        await select.click();
        const list = (await menu.boundingBox())!;
        expect(list.width).toBeGreaterThanOrEqual(box.width - 0.5);
        expect(list.x).toBeGreaterThanOrEqual(0);
        expect(list.x + list.width).toBeLessThanOrEqual(width);
        expect(list.y).toBeCloseTo(box.y + box.height + 4, 0);
        expect(list.height).toBeLessThanOrEqual(328);
        expect((await menu.getByRole('option').last().boundingBox())!.height).toBe(32);
        await page.keyboard.press('End');
        await expect(menu.getByRole('option').last()).toBeInViewport({ ratio: 1 });
        await page.keyboard.press('Escape');
      }
    }
    // With no room below, it opens upwards.
    await page.setViewportSize({ width: 390, height: 360 });
    await filter.evaluate((el) => window.scrollBy(0, el.getBoundingClientRect().bottom - 340));
    const box = (await filter.boundingBox())!;
    await filter.click();
    const list = (await menu.boundingBox())!;
    expect(list.y + list.height).toBeCloseTo(box.y - 4, 0);
  });

  // Windows and some Linux desktops keep a scroll bar that takes up room.
  test('opening one moves nothing else, beside a scroll bar that takes up room', async ({ playwright, baseURL }) => {
    const browser = await playwright.chromium.launch({ ignoreDefaultArgs: ['--hide-scrollbars'] });
    try {
      const page = await browser.newPage({ baseURL });
      await mockLibrary(page, { signedIn: false });
      await open(page, 'settings');
      await page.addStyleTag({ content: '::-webkit-scrollbar { width: 15px; }' });
      const region = page.getByRole('combobox', { name: 'Meshy region' });
      for (const width of [1280, 500]) {
        await page.setViewportSize({ width, height: 420 });
        await region.scrollIntoViewIfNeeded();
        // The page scrolls at phone widths, the part beside the sidebar at others.
        const scrolled = await page.evaluate(() => [document.documentElement, document.querySelector('.pd-stage')!]
          .reduce((sum, el) => { el.scrollTop += 60; return sum + el.scrollTop; }, 0));
        expect(scrolled).toBeGreaterThan(0);
        const places = () => page.locator('.pd-sidebar, .pd-row').evaluateAll((els) => els.map((el) => {
          const { x, y, width } = el.getBoundingClientRect();
          return [x, y, width];
        }));
        if (width === 500) expect(await page.evaluate(() => innerWidth - document.documentElement.clientWidth)).toBe(15);
        const before = await places();
        await region.click();
        await expect(page.getByRole('listbox')).toBeVisible();
        expect(await places(), `${width}`).toEqual(before);
        await page.keyboard.press('Escape');
      }
    } finally {
      await browser.close();
    }
  });

  for (const panel of ['library', 'settings']) {
    test(`the region on ${panel} is fixed while a sign-in is requested, and free again after`, async ({ page }) => {
      const opened: string[] = [];
      await page.exposeFunction('noteOpened', (url: string) => { opened.push(url); });
      await page.addInitScript(() => {
        window.open = (url) => { void (window as unknown as { noteOpened: (url: string) => void }).noteOpened(String(url)); return null; };
      });
      await mockLibrary(page, { signedIn: false });
      const asked: string[] = [];
      let answer = (_ok: boolean) => {};
      await page.route('**/admin/api/cloud/auth/login', async (route) => {
        const { region } = route.request().postDataJSON();
        asked.push(region);
        const ok = await new Promise<boolean>((resolve) => { answer = resolve; });
        return ok
          ? route.fulfill({ status: 202, json: { ok: true, status: 'awaiting_browser', authorize_url: `https://example.com/authorize?region=${region}`, region } })
          : route.fulfill({ status: 500, json: { ok: false, error: 'oauth_start_failed', message: 'could not start the Meshy sign-in' } });
      });
      await open(page, panel);
      const region = page.getByRole('combobox', { name: 'Meshy region' });
      const signIn = page.locator('.pd-stage').getByRole('button', { name: 'Sign in with Meshy' });

      const request = async (count: number, value: string) => {
        await signIn.click();
        await expect.poll(() => asked.length).toBe(count);
        await expect(region).toBeDisabled();
        await expect(region).toHaveAttribute('value', value);
      };
      await choose(region, 'cn');
      await request(1, 'cn');
      answer(false);
      await expect(page.getByText('could not start the Meshy sign-in')).toBeVisible();
      await expect(region).toBeEnabled();
      await choose(region, 'global');
      await request(2, 'global');
      answer(true);

      // The browser is open on the wrong site: pick the other and start over.
      const link = page.locator('.pd-stage a[href^="https://example.com/authorize"]');
      await expect(link).toHaveAttribute('href', /region=global$/);
      await expect(region).toBeEnabled();
      await choose(region, 'cn');
      await request(3, 'cn');
      answer(true);
      await expect(link).toHaveAttribute('href', /region=cn$/);
      await expect(region).toBeEnabled();
      expect(asked).toEqual(['cn', 'global', 'cn']);
      expect(opened.map((url) => url.split('=').pop())).toEqual(['global', 'cn']);
    });
  }

  test('a waiting import names its whole target, also while the choice is locked', async ({ page }) => {
    const ids = ['a1a1a1a1', 'b2b2b2b2'];
    const jobs = await mockLinkImport(page, {
      dcc: 'substance3d_painter', instances: ids.map((id) => `${id}-0000-4000-8000-000000000001`),
    });
    const name = 'Moonlit harbor lighthouse keeper cottage final final v12';
    await page.route('**/admin/api/imports/targets', (route) => route.fulfill({ json: {
      protocol_version: 2, instances: ids.map((id) => importTarget('substance3d_painter', id, name)), installed_dccs: [], install_commands: [],
    } }));
    await page.route('**/admin/api/imports/import', (route) => {
      const { request_id } = route.request().postDataJSON();
      jobs.set(request_id, 'job-1');
      return route.fulfill({ status: 202, json: { job_id: 'job-1', request_id, status: 'running', stage: 'downloading' } });
    });
    await page.route('**/admin/api/imports/jobs/job-1', (route) => route.fulfill({ json: {
      job_id: 'job-1', request_id: 'attempt-1', status: 'needs_action', stage: 'awaiting_resolution', duration_ms: 5,
      instance_id: `${ids[1]}-0000-4000-8000-000000000001`, code: 'project_open', message: 'A saved project is open.',
      details: { allowed_policies: ['close_and_new', 'import_resource'] },
    } }));
    await open(page, 'home');
    const target = page.getByRole('combobox', { name: 'Target instance' });
    await choose(target, { label: `${name} (${ids[1]})` });
    await page.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(page.getByRole('button', { name: 'Close & New Project' })).toBeVisible();
    await expect(target).toBeDisabled();
    await expect(target).toHaveText(`${name} (${ids[1]})`);
    for (const width of [1280, 390, 320]) {
      await page.setViewportSize({ width, height: 900 });
      const cut = await target.locator('span').first().evaluate((el) => [el.scrollWidth - el.clientWidth, el.scrollHeight - el.clientHeight]);
      expect(cut, `${width}`).toEqual([0, 0]);
      expect((await controlLayout(page, '.pd-pending-controls')).problems.filter((p) => !/^(tall|wrapped)/.test(p)), `${width}`).toEqual([]);
      if (width === 1280) expect((await target.boundingBox())!.height).toBe(32);
    }
  });

  test('the filter shows that its list is loading and can still be changed', async ({ page }) => {
    let release = () => {};
    const held = new Promise<void>((resolve) => { release = resolve; });
    await mockLibrary(page, { library: async (route) => {
      if (route.request().url().includes('filter=textured')) await held;
      return answerLibrary(route);
    } });
    await open(page, 'library');
    const filter = page.getByRole('combobox', { name: 'Filter' });
    await expect(page.locator('.pd-library-card')).toHaveCount(4);
    const arrow = (await filter.locator('svg').boundingBox())!;
    await choose(filter, 'textured');
    await expect(filter).toHaveAttribute('aria-busy', 'true');
    const spinner = (await filter.locator('.pd-spinner').boundingBox())!;
    expect(spinner.y + spinner.height / 2).toBeCloseTo(arrow.y + 8, 0);
    await choose(filter, 'animation');
    await expect(page.locator('.pd-library-card-title')).toHaveText(['Cedar']);
    await expect(filter).not.toHaveAttribute('aria-busy');
    await expect(filter.locator('svg')).toBeVisible();
    release();
  });
});
