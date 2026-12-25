import type { MessageKey } from '../../i18n';

export function pathPlatform(platform = navigator.platform, ua = navigator.userAgent) {
  if (/^Win/i.test(platform)) return 'windows';
  if (/^Mac/i.test(platform)) return 'mac';
  if (/^Linux/i.test(platform)) return 'other';
  if (/Windows/i.test(ua)) return 'windows';
  if (/Macintosh/i.test(ua)) return 'mac';
  return 'other';
}

export function absolutePath(path: string, platform = pathPlatform()) {
  return platform === 'windows'
    ? /^(?:[a-z]:[\\/]|[\\/]{2}[^\\/]+[\\/][^\\/]+)/i.test(path)
    : path.startsWith('/');
}

// The existing installer lists paths in the message, separated by a comma
// and a space. Only offer complete paths, never arbitrary message fragments.
export function appCandidates(message: string) {
  const list = message.match(/Found more than one [^:]+: (.+)\. Pass --dcc-path with the one to use\./)?.[1];
  if (!list) return [];
  const paths = list.split(/, (?=\/|[a-z]:[\\/]|\\\\)/i);
  return paths.length > 1 && paths.every(path => absolutePath(path)) ? paths : [];
}

export function failureHint(code: string | null, details: string): MessageKey {
  if (code === 'install_in_progress') return 'product.connectors.busy';
  if (code === 'operation_timeout' || !code) return 'product.connectors.unknown';
  const reason = code + ' ' + details;
  if (/host_never_started/i.test(reason)) return 'product.connectors.firstStart';
  if (/dcc_version_unknown/i.test(reason)) return 'product.connectors.versionError';
  if (/host_running|file.in.use|sharing violation|exit (status|code):? 50\b|being used by another process|close .* before/i.test(reason))
    return 'product.connectors.closeApp';
  if (/project_file_unreadable/i.test(reason)) return 'product.connectors.projectUnreadable';
  if (/invalid_project|not a (?:valid )?.*project|project.godot|ProjectSettings|\.uproject|project (?:directory|folder) .*not/i.test(reason))
    return 'product.connectors.projectError';
  if (/download|timed out|network|connection refused|install_catalog_unavailable/i.test(reason))
    return 'product.connectors.downloadError';
  return 'product.connectors.failed';
}
