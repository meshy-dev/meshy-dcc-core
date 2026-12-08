/// The user-facing pages of `meshy-dcc ui`, against the dev-server mocks.
/// Set PRODUCT_SHOTS=<dir> to also save a screenshot of every page and locale.

import path from 'node:path';

import { expect, test, type Page } from '@playwright/test';

import { SUPPORTED_LOCALES } from '../src/i18n';

const SHOTS = process.env.PRODUCT_SHOTS;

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

/// One `meshy-dcc://import` link waiting for confirmation, the instances that
/// can import it (one Blender unless the link names a host and instance IDs),
/// and the confirmation the gateway answers for the link. Like
/// the gateway, the mock keeps the request ID of the link's current attempt
/// and names the job that request ID started. The returned map (request ID
/// to job ID) is for the test's import route to fill.
async function mockLinkImport(
  page: Page,
  link: { url: string; format?: string; dcc?: string; instances?: string[] },
  confirms: Array<Record<string, unknown>> = [],
): Promise<Map<string, string>> {
  const jobs = new Map<string, string>();
  const dcc = link.dcc ?? 'blender';
  const item = {
    id: 'link-item', request_id: 'link-req', dcc_type: dcc, name: 'Hero', url: link.url,
    format: link.format ?? null, source_host: 'assets.meshy.ai', created_at_unix: 1, expires_at_unix: 4_000_000_000,
    status: 'pending',
  };
  await page.route('**/admin/api/pending-imports', (route) => route.fulfill({ json: { ok: true, items: [item] } }));
  await page.route('**/admin/api/pending-imports/link-item/dismiss', (route) =>
    route.fulfill({ json: { ok: true, item: { ...item, status: 'dismissed' } } }));
  let attempts = 1;
  let requestId = 'link-req';
  await page.route('**/admin/api/pending-imports/link-item/confirm', (route) => {
    const body = route.request().postDataJSON() ?? {};
    confirms.push(body);
    if (body.new_attempt) {
      attempts += 1;
      requestId = `link-req-${attempts}`;
    }
    return route.fulfill({
      json: {
        ok: true,
        id: 'link-item',
        import_request: {
          request_id: requestId, dcc_type: dcc, url: link.url, format: body.format ?? link.format ?? 'glb',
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

test.describe('meshy-dcc ui', () => {
  test('the sidebar has the three pages, open apps and the links out', async ({ page }) => {
    await open(page, 'home');
    const nav = page.locator('.pd-sidebar');
    await expect(nav.getByText('DCC Core', { exact: true })).toBeVisible();
    await expect(nav.getByRole('button', { name: /Running · Local/ })).toBeVisible();
    for (const label of ['Overview', 'Connectors', 'Skills', 'Agents', 'Settings']) {
      await expect(nav.getByRole('button', { name: label, exact: true })).toBeVisible();
    }
    await expect(nav.getByRole('link', { name: /Docs/ })).toHaveAttribute('href', 'https://docs.meshy.ai/en/webapp/plugins/meshy-dcc/introduction');
    await expect(nav.getByRole('link', { name: /Official Website/ })).toHaveAttribute('href', 'https://www.meshy.ai');
    // Developer pages stay hidden until Settings turns them on.
    await expect(nav.getByRole('button', { name: 'Developer' })).toHaveCount(0);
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

  test('connectors are grouped and a per-project connector asks for the folder', async ({ page }) => {
    await open(page, 'connectors');
    const list = page.locator('.pd-list');
    await expect(list.locator('li').filter({ hasText: 'Blender' })).toContainText('Installed');
    await expect(list.locator('li').filter({ hasText: 'Unity' })).toContainText('In 1 project');
    await expect(page.locator('.pd-chips')).toContainText('Roblox Studio');
    await expect(list.locator('li').filter({ hasText: 'Maya' })).toContainText('Experimental');
    await shot(page, 'connectors-en');

    const godot = list.locator('li').filter({ hasText: 'Godot' });
    await godot.getByRole('button', { name: 'Add to a project' }).click();
    await godot.getByPlaceholder('Full path of the project folder').fill('/Users/demo/Projects/Platformer');
    await godot.getByRole('button', { name: 'Install', exact: true }).click();
    await expect(godot.getByRole('status')).toContainText('Godot connector 0.1.0 installed');

    await page.getByRole('button', { name: /^Coming soon/ }).click();
    await expect(list).toHaveCount(0);
    await page.getByPlaceholder('Search connectors').fill('houdini');
    await expect(page.locator('.pd-chips li')).toHaveText(['Houdini']);
  });

  test('an app the CLI cannot find asks for its location', async ({ page }) => {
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
    await expect(card).toContainText('2 loaded · 6 available');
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
    await expect(page.locator('.pd-agent-grid li').filter({ hasText: 'GitHub Copilot' })).toBeVisible();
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

    await page.getByRole('button', { name: '← Settings' }).click();
    await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();

    // Settings in the sidebar leaves the report view too.
    await page.getByRole('button', { name: /Report a problem/ }).click();
    await page.locator('.pd-sidebar').getByRole('button', { name: 'Settings', exact: true }).click();
    await expect(page.getByRole('heading', { name: 'Settings', level: 1 })).toBeVisible();
  });

  test('a link import that was cancelled is sent again as a new import', async ({ page }) => {
    const submitted: string[] = [];
    const resolved: string[] = [];
    const jobs = await mockLinkImport(page, { format: 'glb', url: 'https://assets.meshy.ai/models/1/hero.glb' });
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
          ? { job_id: 'job-1', request_id: 'link-req', status: 'error', stage: 'awaiting_resolution', code: 'cancelled', duration_ms: 5 }
          : {
            job_id: 'job-1', request_id: 'link-req', status: 'needs_action', stage: 'awaiting_resolution', duration_ms: 5,
            code: 'project_open', message: 'A project is open.', details: { dirty: true, allowed_policies: ['import_resource'] },
          },
      }));
    await page.route('**/admin/api/imports/jobs/job-1/resolve', (route) => {
      resolved.push(route.request().postDataJSON().conflict_policy);
      return route.fulfill({
        json: { job_id: 'job-1', request_id: 'link-req', status: 'error', stage: 'awaiting_resolution', code: 'cancelled', duration_ms: 5 },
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
    expect(submitted).toHaveLength(2);
    expect(submitted[0]).toBe('link-req');
    expect(submitted[1]).not.toBe('link-req');
  });

  for (const [route, code] of [['the first job', 'outcome_unknown'], ['a resolved project conflict', 'readback_empty']] as const) {
    test(`a link import that may have reached the scene is sent again only on request (${route})`, async ({ page }) => {
      const submitted: string[] = [];
      let resolved = false;
      const jobs = await mockLinkImport(page, { format: 'glb', url: 'https://assets.meshy.ai/models/1/hero.glb' });
      await page.route('**/admin/api/imports/import', (route) => {
        const body = route.request().postDataJSON();
        submitted.push(body.request_id);
        const jobId = body.request_id === 'link-req' ? 'job-1' : 'job-new';
        jobs.set(body.request_id, jobId);
        return route.fulfill({
          status: 202,
          json: { job_id: jobId, request_id: body.request_id, status: 'running', stage: 'downloading' },
        });
      });
      const ended = {
        job_id: 'job-1', request_id: 'link-req', status: 'error', stage: 'importing', duration_ms: 5,
        code, message: 'Blender did not answer in time.',
      };
      const waiting = {
        job_id: 'job-1', request_id: 'link-req', status: 'needs_action', stage: 'awaiting_resolution', duration_ms: 5,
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
          json: { job_id: 'job-1', request_id: 'link-req', status: 'running', stage: 'importing' },
        });
      });

      await open(page, 'home');
      const card = page.getByRole('region', { name: 'Confirm Send To Import' });
      await card.getByRole('button', { name: 'Confirm & Import' }).click();
      if (code === 'readback_empty') {
        await card.locator('.pd-pending-alert').getByRole('button', { name: 'Import as Resource' }).click();
      }
      await expect(card.getByText('Blender did not answer in time.')).toBeVisible();
      await expect(card.getByText('Check the scene before importing it again.', { exact: false })).toBeVisible();

      // Confirming again would only find that job; an explicit retry is a
      // new import.
      await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeDisabled();
      await card.getByRole('button', { name: 'Not in Blender? Import again' }).click();
      await expect(card.getByText('Imported “Hero” into Blender')).toBeVisible();
      expect(submitted).toHaveLength(2);
      expect(submitted[0]).toBe('link-req');
      expect(submitted[1]).not.toBe('link-req');
    });
  }

  test('a reloaded page follows the job its retry started, whatever the page shows now', async ({ page }) => {
    const confirms: Array<Record<string, unknown>> = [];
    const submitted: Array<{ requestId: string; format: string }> = [];
    let reloaded = false;
    let fbxPolls = 0;
    const jobs = await mockLinkImport(page, { url: 'https://assets.meshy.ai/models/1/hero.zip' }, confirms);
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      // Like the gateway: a request ID names one request.
      if (submitted.some((s) => s.requestId === body.request_id && s.format !== body.format)) {
        return route.fulfill({
          status: 409,
          json: {
            status: 'error', code: 'request_id_conflict', retryable: false,
            message: 'this request_id was already used for a different import',
          },
        });
      }
      submitted.push({ requestId: body.request_id, format: body.format });
      const jobId = `job-${body.format}`;
      jobs.set(body.request_id, jobId);
      return route.fulfill({
        status: 202,
        json: { job_id: jobId, request_id: body.request_id, status: 'running', stage: 'downloading' },
      });
    });
    await page.route('**/admin/api/imports/jobs/job-glb', (route) =>
      route.fulfill({
        json: {
          job_id: 'job-glb', request_id: 'link-req', status: 'error', stage: 'downloading', duration_ms: 5,
          code: 'asset_format_mismatch', message: 'The .zip holds no GLB model.',
        },
      }));
    await page.route('**/admin/api/imports/jobs/job-fbx', (route) => {
      fbxPolls += 1;
      return route.fulfill({
        json: reloaded
          ? {
            job_id: 'job-fbx', request_id: 'link-req-2', status: 'ok', stage: 'completed', duration_ms: 5,
            readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [] },
          }
          : { job_id: 'job-fbx', request_id: 'link-req-2', status: 'running', stage: 'importing', duration_ms: 5 },
      });
    });

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    const format = card.getByLabel('Model format in the .zip');
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('The .zip holds no GLB model.')).toBeVisible();
    await format.selectOption('fbx');
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect.poll(() => fbxPolls).toBeGreaterThan(0);

    await page.reload();
    reloaded = true;
    await expect(format).toHaveValue('glb');
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('Imported “Hero” into Blender')).toBeVisible();
    expect(submitted).toEqual([
      { requestId: 'link-req', format: 'glb' },
      { requestId: 'link-req-2', format: 'fbx' },
    ]);
    expect(confirms.at(-1)?.new_attempt).toBeUndefined();
  });

  test('a reloaded page decides a waiting job in its own instance, whatever the page selects', async ({ page }) => {
    const painterA = 'a1a1a1a1-0000-4000-8000-00000000000a';
    const painterB = 'b2b2b2b2-0000-4000-8000-00000000000b';
    const resolved: string[] = [];
    const jobs = await mockLinkImport(page, {
      format: 'glb', url: 'https://assets.meshy.ai/models/1/hero.glb', dcc: 'substance3d_painter',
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
          job_id: 'job-1', request_id: 'link-req', status: 'needs_action', stage: 'awaiting_resolution',
          duration_ms: 5, instance_id: painterA, code: 'project_open', message: 'A saved project is open.',
          details: { allowed_policies: ['close_and_new', 'import_resource'] },
        },
      }));
    await page.route('**/admin/api/imports/jobs/job-1/resolve', (route) => {
      resolved.push(route.request().postDataJSON().conflict_policy);
      return route.fulfill({
        status: 202,
        json: { job_id: 'job-1', request_id: 'link-req', status: 'running', stage: 'importing' },
      });
    });

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    const target = card.getByLabel('Target instance');
    await target.selectOption(painterA);
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('A saved project is open.')).toBeVisible();

    await page.reload();
    await target.selectOption(painterB);
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('A saved project is open.')).toBeVisible();
    await expect(target).toHaveValue(painterA);
    await expect(target).toBeDisabled();
    await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeDisabled();
    await card.locator('.pd-pending-alert').getByRole('button', { name: 'Close & New Project' }).click();
    await expect.poll(() => resolved).toEqual(['close_and_new']);
    expect(submitted).toEqual([painterA]);
  });

  test('a reopened link whose request ID an earlier import used is sent again only on request', async ({ page }) => {
    // An earlier card of this link sent GLB under its request ID.
    const submitted = [{ requestId: 'link-req', format: 'glb' }];
    const jobs = await mockLinkImport(page, { url: 'https://assets.meshy.ai/models/1/hero.zip' });
    await page.route('**/admin/api/imports/import', (route) => {
      const body = route.request().postDataJSON();
      // Like the gateway: a request ID names one request.
      if (submitted.some((s) => s.requestId === body.request_id && s.format !== body.format)) {
        return route.fulfill({
          status: 409,
          json: {
            status: 'error', code: 'request_id_conflict', retryable: false,
            message: 'this request_id was already used for a different import',
          },
        });
      }
      submitted.push({ requestId: body.request_id, format: body.format });
      jobs.set(body.request_id, 'job-new');
      return route.fulfill({
        status: 202,
        json: { job_id: 'job-new', request_id: body.request_id, status: 'running', stage: 'downloading' },
      });
    });
    await page.route('**/admin/api/imports/jobs/job-new', (route) =>
      route.fulfill({
        json: {
          job_id: 'job-new', request_id: 'link-req-2', status: 'ok', stage: 'completed', duration_ms: 5,
          readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [] },
        },
      }));

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    await card.getByLabel('Model format in the .zip').selectOption('fbx');
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('this request_id was already used for a different import')).toBeVisible();
    await expect(card.getByText('Check the scene before importing it again.', { exact: false })).toBeVisible();
    await expect(card.getByRole('button', { name: 'Confirm & Import' })).toBeDisabled();

    await card.getByRole('button', { name: 'Not in Blender? Import again' }).click();
    await expect(card.getByText('Imported “Hero” into Blender')).toBeVisible();
    expect(submitted).toEqual([
      { requestId: 'link-req', format: 'glb' },
      { requestId: 'link-req-2', format: 'fbx' },
    ]);
  });

  test('a .zip link without a model format asks for one', async ({ page }) => {
    const confirms: Array<Record<string, unknown>> = [];
    await mockLinkImport(page, { url: 'https://assets.meshy.ai/models/1/hero.zip' }, confirms);
    await page.route('**/admin/api/imports/import', (route) =>
      route.fulfill({
        status: 202,
        json: { job_id: 'job-z', request_id: 'link-req', status: 'running', stage: 'downloading' },
      }));
    await page.route('**/admin/api/imports/jobs/job-z', (route) =>
      route.fulfill({
        json: {
          job_id: 'job-z', request_id: 'link-req', status: 'ok', stage: 'completed', duration_ms: 5,
          readback: { imported_nodes: ['Hero'], imported_count: 1, warnings: [] },
        },
      }));

    await open(page, 'home');
    const card = page.getByRole('region', { name: 'Confirm Send To Import' });
    const format = card.getByLabel('Model format in the .zip');
    await expect(format).toHaveValue('glb');
    await format.selectOption('fbx');
    await card.getByRole('button', { name: 'Confirm & Import' }).click();
    await expect(card.getByText('Imported “Hero” into Blender')).toBeVisible();
    expect(confirms[0]?.format).toBe('fbx');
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

  for (const locale of SUPPORTED_LOCALES) {
    test(`every page renders in ${locale}`, async ({ page }) => {
      await open(page, 'home', { locale });
      await expect(page.locator('html')).not.toContainText('product.');
      await shot(page, `overview-${locale}`);
      for (const panel of ['connectors', 'skills', 'agents', 'settings']) {
        await page.goto(`/admin/?panel=${panel}`);
        await expect(page.locator('.pd-page')).toBeVisible();
        await expect(page.locator('.pd-page')).not.toContainText('product.');
        if (locale !== 'en') await shot(page, `${panel}-${locale}`);
      }
    });
  }
});
