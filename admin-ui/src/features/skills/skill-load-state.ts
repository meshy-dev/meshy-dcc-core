import type { SkillLoadState } from '../../admin-types';
import type { MessageKey } from '../../i18n';

export const skillStateLabels = {
  loaded: 'skillPaths.state.loaded',
  partial: 'skillPaths.state.partial',
  unloaded: 'skillPaths.state.unloaded',
  catalog_only: 'skillPaths.state.catalogAvailable',
} satisfies Record<SkillLoadState, MessageKey>;
