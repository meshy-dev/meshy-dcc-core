import { expect, it } from 'vitest';
import { absolutePath, appCandidates, failureHint, pathPlatform } from './connectorInstall';

it('validates drive, share and root paths for the current system', () => {
  expect(pathPlatform('Win32', '')).toBe('windows');
  expect(pathPlatform('', 'Windows NT')).toBe('windows');
  expect(pathPlatform('MacIntel', 'Windows NT')).toBe('mac');
  expect(pathPlatform('Win32', 'Macintosh')).toBe('windows');
  expect(absolutePath('C:\\Program Files\\App.exe', 'windows')).toBe(true);
  expect(absolutePath('\\\\server\\share\\app', 'windows')).toBe(true);
  expect(absolutePath('C:app', 'windows')).toBe(false);
  expect(absolutePath('/app', 'windows')).toBe(false);
  expect(absolutePath('/app', 'mac')).toBe(true);
  expect(absolutePath('~/app', 'mac')).toBe(false);
});

it('only suggests complete paths from the installer', () => {
  expect(appCandidates('Found more than one app: /apps/A, B, /apps/C. Pass --dcc-path with the one to use.'))
    .toEqual(['/apps/A, B', '/apps/C']);
  expect(appCandidates('app was not found in its usual install locations.')).toEqual([]);
});

it.each([
  ['host_never_started', 'firstStart'],
  ['dcc_version_unknown', 'versionError'],
  ['exit status: 50', 'closeApp'],
  ['invalid_project', 'projectError'],
  ['Install preflight failed: project_file_unreadable', 'projectUnreadable'],
  ['download timed out', 'downloadError'],
  ['other', 'failed'],
])('explains %s', (message, key) => {
  expect(failureHint('INSTALL_FAILED', message)).toBe('product.connectors.' + key);
  expect(failureHint('operation_timeout', message)).toBe('product.connectors.unknown');
});
