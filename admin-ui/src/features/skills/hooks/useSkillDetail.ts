import { useCallback, useRef, useState } from 'react';
import {
  normalizeSkillDetailPayload,
  type SkillDetailPayload,
  type SkillInstanceRef,
  type SkillRow,
} from '../../../admin-types';
import { apiJson } from '../../../admin-ui-core';

export type UseSkillDetailArgs = {
  onUpdated: (name: string) => void;
  onError: (error: unknown) => void;
};

/// The instance a detail request goes to: the requested one when the row
/// reports it, otherwise the first instance with the skill loaded.
function detailInstance(skill: SkillRow, instanceId?: string): SkillInstanceRef | undefined {
  const instances = skill.instance_details;
  return instances.find((instance) => instance.id === instanceId)
    ?? instances.find((instance) => instance.loaded)
    ?? instances[0];
}

/// Slide-out detail pane state for a single selected skill.
///
/// Exposes the currently-selected row, the instance being inspected, the
/// fetched detail payload, and the busy flag the pane uses to show its
/// loading state. Each request names one instance from the row, so
/// instances that do not offer the skill are never asked. Selection
/// clears reset everything so the pane can render its empty state
/// without leaking the previous skill's content.
export function useSkillDetail({ onUpdated, onError }: UseSkillDetailArgs) {
  const [selected, setSelected] = useState<SkillRow | null>(null);
  const [instanceId, setInstanceId] = useState<string | null>(null);
  const [detail, setDetail] = useState<SkillDetailPayload | null>(null);
  const [busy, setBusy] = useState(false);
  const requestVersion = useRef(0);

  const open = useCallback(
    async (skill: SkillRow, requestedInstanceId?: string) => {
      const version = ++requestVersion.current;
      const instance = detailInstance(skill, requestedInstanceId);
      setSelected(skill);
      setInstanceId(instance?.id ?? null);
      setDetail(null);
      if (skill.load_state === 'catalog_only') {
        setBusy(false);
        return;
      }
      setBusy(true);
      try {
        const params = new URLSearchParams({ name: skill.name });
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
    setInstanceId(null);
    setDetail(null);
    setBusy(false);
  }, []);

  const reload = useCallback(() => {
    if (selected) void open(selected, instanceId ?? undefined);
  }, [instanceId, open, selected]);

  const selectInstance = useCallback(
    (id: string) => {
      if (selected && id !== instanceId) void open(selected, id);
    },
    [instanceId, open, selected],
  );

  return { selected, instanceId, detail, busy, open, close, reload, selectInstance };
}
