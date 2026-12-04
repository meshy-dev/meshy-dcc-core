import type { SkillLoadState } from '../../admin-types';
import type { MessageKey } from '../../i18n';

export const skillStateLabels = {
  loaded: 'skillPaths.state.loaded',
  partial: 'skillPaths.state.partial',
  unloaded: 'skillPaths.state.unloaded',
  catalog_only: 'skillPaths.state.catalogAvailable',
} satisfies Record<SkillLoadState, MessageKey>;

/// Badge look per load state: a partially loaded skill is live on some
/// instances, so it must not share the muted look of an unloaded one.
export const skillStateBadges = {
  loaded: { variant: 'default', className: 'badge-ok' },
  partial: { variant: 'outline', className: 'badge-warn' },
  unloaded: { variant: 'secondary', className: 'badge-muted' },
  catalog_only: { variant: 'secondary', className: 'badge-muted' },
} as const satisfies Record<SkillLoadState, { variant: 'default' | 'outline' | 'secondary'; className: string }>;
