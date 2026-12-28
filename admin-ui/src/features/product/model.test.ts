import { describe, expect, it } from 'vitest';

import type { InstanceRow } from '../../admin-types';
import { dccName } from './catalog';
import {
  agentEntries,
  connectedInstances,
  connectorViews,
  guessHome,
  importFailureMessage,
  importStageLabel,
  importTargetAvailability,
  importedNotice,
  instanceTone,
  isNewer,
  onePerFolder,
  skillPromptTarget,
  skillSourceCounts,
  startProgress,
  tildePath,
  visibleSkills,
  type AgentsPayload,
  type SkillLibrary,
} from './model';

const row = (patch: Partial<InstanceRow>): InstanceRow => ({
  instance_id: 'a3f1c0de-0000-4000-8000-000000000000',
  display_name: null,
  dcc_type: 'blender',
  status: 'available',
  stale: false,
  pid: 1,
  uptime_secs: 1,
  version: '4.5.1',
  server_version: null,
  adapter_version: '0.1.0',
  instance_type: 'gui',
  cpu_percent: null,
  memory_bytes: null,
  mcp_url: '',
  dispatch_ready: true,
  ...patch,
});

describe('connectorViews', () => {
  const payload = {
    dcc_types: [{ dcc_type: 'blender', adapters: [{ name: 'b', version: '0.1.5', catalog_install_available: true }] }],
    installed: [{ dcc_type: 'blender', adapter_version: '0.1.0', core_version: '0.2.0', installed_at: 1 }],
  };
  const old = { dcc_type: 'blender', adapter_version: '0.1.4', unsupported_reason: 'adapter_upgrade_required' };

  it('uses disk evidence even without a receipt and ignores a deleted extension', () => {
    expect(connectorViews({ ...payload, installed: [], disk_versions: { blender: '0.1.3' } })[0])
      .toMatchObject({ state: 'installed', installedVersion: '0.1.3', updateAvailable: true });
    expect(connectorViews({ ...payload, disk_versions: { blender: null } })[0])
      .toMatchObject({ state: 'available', updateAvailable: false });
  });

  it('shows a live upgrade refusal, then asks for restart once the disk is current', () => {
    expect(connectorViews(payload, [old])[0])
      .toMatchObject({ installedVersion: '0.1.4', upgradeRequired: true, updateAvailable: true });
    expect(connectorViews({ ...payload, disk_versions: { blender: '0.1.5' } }, [old])[0])
      .toMatchObject({ installedVersion: '0.1.5', restartRequired: true, updateAvailable: false });
  });

  it('only suggests restarting a host whose own profile is current', () => {
    const profiles = { ...payload, disk_versions: { blender: { '4.5': '0.1.4', '5.0': '0.1.5' } } };
    expect(connectorViews(profiles, [{ ...old, host_version: '4.5.1' }])[0])
      .toMatchObject({ installedVersion: '0.1.4', updateAvailable: true, restartRequired: false });
    expect(connectorViews(profiles, [{ ...old, host_version: '5.0.1' }])[0])
      .toMatchObject({ installedVersion: '0.1.5', updateAvailable: false, restartRequired: true });
    expect(connectorViews(profiles, [old])[0].updateAvailable).toBe(true);
    expect(connectorViews(profiles, [{ ...old, version: '5.0.1' }, { ...old, version: '4.5.1' }])[0].updateAvailable).toBe(true);
    expect(connectorViews(profiles)[0].installedVersion).toBe('0.1.5');
  });

  it('uses a verified global package to prompt for restart without applying that to other projects', () => {
    const maya = {
      dcc_types: [{ dcc_type: 'maya', adapters: [{ name: 'm', version: '0.1.5', catalog_install_available: true }] }],
      installed: [{ ...payload.installed[0], dcc_type: 'maya', adapter_version: '0.1.5', package_dir: '/package' }],
    };
    const running = [{ ...old, dcc_type: 'maya', registered_at_unix: 1 }];
    expect(connectorViews(maya, running)[0])
      .toMatchObject({ installedVersion: '0.1.5', restartRequired: true, updateAvailable: false });
    expect(connectorViews(maya, [{ ...running[0], registered_at_unix: 2 }])[0])
      .toMatchObject({ installedVersion: '0.1.4', restartRequired: false, updateAvailable: true });
    expect(connectorViews({ ...maya, installed: [{ ...maya.installed[0], project: '/other' }] }, running)[0])
      .toMatchObject({ restartRequired: false, updateAvailable: true });
  });

  it('still offers the current release when the old host reports no version', () => {
    const unversioned = { ...old, adapter_version: null };
    const view = connectorViews({ ...payload, installed: [], disk_versions: { blender: '0.1.4' } }, [unversioned])[0];
    expect(view).toMatchObject({ installedVersion: '0.1.4', running: true, upgradeRequired: true, updateAvailable: true });
    const deleted = connectorViews({ ...payload, disk_versions: { blender: null } }, [unversioned])[0];
    expect(deleted).toMatchObject({ state: 'available', upgradeRequired: true, updateAvailable: false });
  });

  it('matches live names across separator aliases without offering a downgrade', () => {
    const view = connectorViews({
      dcc_types: [{ dcc_type: 'material-maker', adapters: [{ name: 'm', version: '0.1.4', catalog_install_available: true }] }],
    }, [{ dcc_type: 'material_maker', adapter_version: '0.1.5' }])[0];
    expect(view).toMatchObject({ installedVersion: '0.1.5', running: true, updateAvailable: false });
  });

  it('offers one global update for old projects and prefers the resulting global receipt', () => {
    const project = { ...payload.installed[0], project: '/project' };
    const global = { ...payload.installed[0], adapter_version: '0.1.5' };
    const before = connectorViews({ ...payload, installed: [project] })[0];
    expect(before.perProject).toBe(false);
    expect(before.updates).toEqual([{ version: '0.1.0' }]);
    for (const installed of [[project, global], [global, project]]) {
      expect(connectorViews({ ...payload, installed })[0])
        .toMatchObject({ installedVersion: '0.1.5', updateAvailable: false });
    }
  });

  it('does not hide an outdated project behind a newer install in another project', () => {
    const view = connectorViews({
      dcc_types: [{ dcc_type: 'unity', adapters: [{ name: 'u', version: '0.1.5', catalog_install_available: true, per_project: true }] }],
      installed: ['0.1.4', '0.1.5'].map((adapter_version, index) => ({
        ...payload.installed[0], dcc_type: 'unity', project: '/project-' + index, adapter_version,
      })),
    })[0];
    expect(view.updateAvailable).toBe(true);
    expect(view.updates).toEqual([{ version: '0.1.4', project: '/project-0' }]);
  });

  it('orders installed, available, then coming soon, and spots updates', () => {
    const views = connectorViews({
      dcc_types: [
        { dcc_type: 'maya', adapters: [{ name: 'm', catalog_install_available: false, experimental: true }] },
        { dcc_type: 'unity', adapters: [{ name: 'u', version: '0.2.0', catalog_install_available: true, per_project: true }] },
        { dcc_type: 'blender', adapters: [{ name: 'b', version: '0.1.0', catalog_install_available: true }] },
      ],
      installed: [{ dcc_type: 'unity', adapter_version: '0.1.0', core_version: '0.2.0', installed_at: 1, project: '/p' }],
    });
    expect(views.map((v) => [v.dccType, v.state])).toEqual([
      ['unity', 'installed'],
      ['blender', 'available'],
      ['maya', 'soon'],
    ]);
    expect(views[0].updateAvailable).toBe(true);
    expect(views[0].perProject).toBe(true);
    expect(views[1].updateAvailable).toBe(false);
    expect(views.map((v) => v.experimental)).toEqual([false, false, true]);
  });
});

describe('instances', () => {
  it('maps registry status to what the user sees', () => {
    expect(instanceTone(row({}))).toBe('ready');
    expect(instanceTone(row({ status: 'busy' }))).toBe('busy');
    expect(instanceTone(row({ status: 'booting' }))).toBe('starting');
    expect(instanceTone(row({ dispatch_ready: false }))).toBe('ready');
    expect(instanceTone(row({ status: 'unreachable' }))).toBe('notResponding');
    expect(connectedInstances([row({}), row({ stale: true }), row({ status: 'shutting_down' })])).toHaveLength(1);
  });
});

describe('agents', () => {
  const payload: AgentsPayload = {
    skill: 'meshy-dcc',
    digest: 'x',
    failed: false,
    targets: [
      { agent: 'claude-code', agents: [{ id: 'claude-code', name: 'Claude Code', detected: true }], path: '/home/u/.claude/skills/meshy-dcc', state: 'current', action: 'none' },
      {
        agent: 'codex',
        agents: [{ id: 'codex', name: 'Codex', detected: true }, { id: 'cline', name: 'Cline', detected: false }],
        path: '/home/u/.agents/skills/meshy-dcc',
        state: 'missing',
        action: 'install',
      },
    ],
  };

  it('lists every agent with its shared folder', () => {
    const entries = agentEntries(payload);
    expect(entries.map((e) => [e.id, e.on, e.detected])).toEqual([
      ['claude-code', true, true],
      ['codex', false, true],
      ['cline', false, false],
    ]);
    expect(entries[1].sharedWith).toEqual(['Cline']);
    expect(onePerFolder(entries).map((e) => e.id)).toEqual(['claude-code', 'codex']);
    const home = guessHome(entries);
    expect(home).toBe('/home/u');
    expect(tildePath(entries[1].path, home)).toBe('~/.agents/skills');
  });

  it('counts the three get-started steps', () => {
    const progress = startProgress({ connectors: [], agents: agentEntries(payload), successfulCalls: 0 });
    expect(progress).toEqual({ connectors: false, agents: true, call: false, done: false });
  });
});

describe('isNewer', () => {
  it('compares dotted versions', () => {
    expect(isNewer('0.10.0', '0.9.1')).toBe(true);
    expect(isNewer('0.2.0', '0.2.0')).toBe(false);
    expect(isNewer('0.2.0', undefined)).toBe(false);
  });
});

describe('skills', () => {
  const library: SkillLibrary = {
    instances: [{ instance_id: 'b0af-1', dcc_type: 'blender', skill_count: 3, loaded: ['blender-scene'], error: null }],
    skills: [
      { dcc_type: 'blender', name: 'blender-scene', description: 'Scene objects', stage: 'scene', tool_count: 4, source: 'builtin', loaded_on: ['b0af-1'] },
      { dcc_type: 'blender', name: 'my-report', description: 'Count objects', stage: 'scene', tool_count: 1, source: 'mine', loaded_on: [] },
      { dcc_type: 'blender', name: 'blender-camera', description: 'Cameras', stage: 'scene', tool_count: 4, source: 'builtin', loaded_on: [] },
    ],
    folders: [{ path: '~/.meshy-dcc/blender/skills', dcc_type: 'blender', custom_id: null, exists: true, skills: [] }],
  };

  it('counts sources and lists the user\'s skills first', () => {
    expect(skillSourceCounts(library)).toEqual({ all: 3, builtin: 2, mine: 1, marketplace: 0 });
    expect(visibleSkills(library, 'all', '').map((s) => s.name)).toEqual(['my-report', 'blender-camera', 'blender-scene']);
    expect(visibleSkills(library, 'builtin', 'camera').map((s) => s.name)).toEqual(['blender-camera']);
    expect(visibleSkills(library, 'all', 'count').map((s) => s.name)).toEqual(['my-report']);
  });

  it('writes the prompt for an open app and its default folder', () => {
    expect(skillPromptTarget(library)).toEqual({ dccType: 'blender', folder: '~/.meshy-dcc/blender/skills' });
    expect(skillPromptTarget(undefined)).toEqual({ dccType: 'blender', folder: '~/.meshy-dcc/blender/skills' });
  });
});

describe('importStageLabel', () => {
  it('words Meshy preparing the file and the wait for an account, and shows other stages as they are', () => {
    const t = (key: string) => `<${key}>`;
    expect(importStageLabel('launching_host', t)).toBe('<product.instance.starting>');
    expect(importStageLabel('preparing', t)).toBe('<product.pendingImport.stage.meshyPreparing>');
    expect(importStageLabel('awaiting_account', t)).toBe('<product.pendingImport.stage.awaitingAccount>');
    expect(importStageLabel('downloading', t)).toBe('downloading');
    expect(importStageLabel('importing', t)).toBe('importing');
  });

  it('allows a send during startup but keeps older connectors disabled', () => {
    const target = { import_supported: false, unsupported_reason: null, upgrade_command: null };
    expect(importTargetAvailability(target)).toEqual({ disabled: false, note: 'product.library.targetStarting' });
    expect(importTargetAvailability({ ...target, unsupported_reason: 'adapter_upgrade_required', upgrade_command: 'update' }))
      .toEqual({ disabled: true, note: 'product.library.targetNeedsUpdate' });
  });

  it('explains when to restart the app or update its connector, and passes on other failures', () => {
    const t = (key: string, values?: Record<string, string>) => `<${key} ${values?.app ?? ''}>`;
    expect(importFailureMessage({ code: 'launch_timeout', retryable: true, message: 'raw' }, 'Maya', t))
      .toBe('<product.pendingImport.stillStarting Maya>');
    expect(importFailureMessage({ code: 'host_restart_required', message: 'raw' }, dccName('3dsmax'), t))
      .toBe('<product.pendingImport.restartRequired 3ds Max>');
    expect(importFailureMessage({ code: 'multiple_animations_not_supported', message: 'raw' }, 'Maya', t))
      .toBe('<product.pendingImport.multipleAnimations Maya>');
    expect(importFailureMessage({ code: 'import_failed', message: 'raw' }, 'Maya', t)).toBe('raw');
    expect(importFailureMessage({ code: 'import_failed' }, 'Maya', t)).toBe('<product.pendingImport.failed >');
  });
});

describe('what an import that went through says', () => {
  const t = (key: string, values?: Record<string, string | number>) => `<${key} ${Object.values(values ?? {}).join(' ')}>`;
  const missing = { code: 'missing_animations', message: 'raw: secret dance' };
  type Readback = NonNullable<Parameters<typeof importedNotice>[0]['readback']>;
  const notice = (said?: Partial<Readback>) =>
    importedNotice({ readback: said && { imported_nodes: [], imported_count: 0, warnings: [], ...said } }, 'Maya', 'Done', t);

  it('gives the counts when animations are missing and both are known', () => {
    expect(notice({ warnings: [missing], imported_animation_count: 1, expected_animation_count: 8 }))
      .toEqual({ tone: 'warn', message: '<product.pendingImport.missingAnimations Maya 1 8>' });
    expect(notice({ warnings: [missing], imported_animation_count: 0, expected_animation_count: 1 }))
      .toEqual({ tone: 'warn', message: '<product.pendingImport.missingAnimations Maya 0 1>' });
  });

  it('gives no counts when one is unknown or they do not say that any is missing', () => {
    for (const counts of [
      {},
      { imported_animation_count: 1 },
      { expected_animation_count: 8 },
      { imported_animation_count: 8, expected_animation_count: 8 },
    ]) {
      expect(notice({ warnings: [missing], ...counts }))
        .toEqual({ tone: 'warn', message: '<product.pendingImport.someAnimationsMissing Maya>' });
    }
  });

  it('is the plain success without that warning, whatever the counts say', () => {
    const plain = { tone: 'ok', message: 'Done' };
    expect(notice(undefined)).toEqual(plain);
    expect(notice({ warnings: [], imported_animation_count: 1, expected_animation_count: 8 })).toEqual(plain);
    expect(notice({ warnings: [{ code: 'from_a_newer_connector', message: 'raw' }] })).toEqual(plain);
  });
});

it('keeps the display position of a connector that needs a Core update', () => {
  const views = connectorViews({ dcc_types: [
    { dcc_type: 'houdini', adapters: [{ name: 'h', catalog_install_available: true }] },
    { dcc_type: 'unreal', adapters: [{ name: 'u', catalog_install_available: false, unavailable_kind: 'core_upgrade_required' }] },
  ] });
  expect(views.map(v => [v.dccType, v.state])).toEqual([['unreal', 'blocked'], ['houdini', 'available']]);
});

it('keeps published but blocked connectors out of coming soon and accepts older responses', () => {
  const states = ['unsupported_platform', 'core_upgrade_required', 'revoked', 'planned', undefined] as const;
  const views = connectorViews({ dcc_types: states.map((unavailable_kind, index) => ({
    dcc_type: String(index), adapters: [{ name: 'a', catalog_install_available: false, unavailable_kind }],
  })) });
  expect(views.filter(v => v.state === 'soon').map(v => v.dccType)).toEqual(['3', '4']);
  expect(views.every(v => !v.installable)).toBe(true);
});
