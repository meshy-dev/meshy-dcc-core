import { useCallback, useRef, useState } from 'react';
import {
  normalizeSkillDetailPayload,
  type SkillDetailPayload,
  type SkillRow,
} from '../../../admin-types';
import { apiJson } from '../../../admin-ui-core';

export type UseSkillDetailArgs = {
  onUpdated: (name: string) => void;
  onError: (error: unknown) => void;
};

/// Slide-out detail pane state for a single selected skill.
///
/// Exposes the currently-selected row, the fetched detail payload, and
/// the busy flag the pane uses to show its loading state. Selection
/// clears reset both selected + detail so the pane can render its empty
/// state without leaking the previous skill's content.
export function useSkillDetail({ onUpdated, onError }: UseSkillDetailArgs) {
  const [selected, setSelected] = useState<SkillRow | null>(null);
  const [detail, setDetail] = useState<SkillDetailPayload | null>(null);
  const [busy, setBusy] = useState(false);
  const requestVersion = useRef(0);

  const open = useCallback(
    async (skill: SkillRow) => {
      const version = ++requestVersion.current;
      setSelected(skill);
      setDetail(null);
      if (skill.load_state === 'catalog_only') {
        setBusy(false);
        return;
      }
      setBusy(true);
      try {
        const params = new URLSearchParams({ name: skill.name });
        const instance = skill.instance_count === 1 ? skill.instance_details[0] : undefined;
        const dcc = instance?.dcc_type || skill.dcc_type;
        if (dcc) params.set('dcc_type', dcc);
        if (instance?.id) params.set('instance_id', instance.id);
        const payload = await apiJson<SkillDetailPayload>(`/skill-detail?${params.toString()}`);
        if (version !== requestVersion.current) return;
        setDetail(normalizeSkillDetailPayload(payload));
        onUpdated(skill.name);
      } catch (error) {
        if (version !== requestVersion.current) return;
        const message = error instanceof Error ? error.message : String(error);
        setDetail({ skill: null, instances: [], error: message });
        onError(error);
      } finally {
        if (version === requestVersion.current) setBusy(false);
      }
    },
    [onError, onUpdated],
  );

  const close = useCallback(() => {
    requestVersion.current += 1;
    setSelected(null);
    setDetail(null);
    setBusy(false);
  }, []);

  const reload = useCallback(() => {
    if (selected) void open(selected);
  }, [open, selected]);

  return { selected, detail, busy, open, close, reload };
}
