import { RiCloseLine, RiRefreshLine } from '@remixicon/react';
import { type InterpolationValues, type MessageKey } from '../../i18n';
import { type SkillDetailInstance, type SkillDetailPayload, type SkillRow } from '../../admin-types';
import { SkillMarkdownPreview } from '../../components/SkillMarkdownPreview';
import { Badge } from '../../components/ui/badge';
import { Button } from '../../components/ui/button';
import { skillStateLabels } from './skill-load-state';

type Translator = (key: MessageKey, values?: InterpolationValues) => string;

type ToolSummary = { name: string; summary: string; annotations: string[] };

function recordOrNull(value: unknown): Record<string, unknown> | null {
  return value && typeof value === 'object' && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : null;
}

/// Map a tool's annotation object + thread metadata into human-friendly
/// chips. Mirrors `admin-ui-core.tsx::skillDetailTools` so the split-out
/// Skills panel keeps emitting `read-only` / `idempotent` / `thread:main`
/// instead of the raw `idempotentHint` keys (and never drops affinity).
function readAnnotations(tool: Record<string, unknown>): string[] {
  const annotations = recordOrNull(tool.annotations) ?? recordOrNull(tool.tool_annotations);
  return [
    annotations?.readOnlyHint === true || annotations?.read_only === true ? 'read-only' : '',
    annotations?.destructiveHint === true || annotations?.destructive === true ? 'destructive' : '',
    annotations?.idempotentHint === true || annotations?.idempotent === true ? 'idempotent' : '',
    annotations?.openWorldHint === true || annotations?.open_world === true ? 'open-world' : '',
    tool.thread_affinity != null ? `thread:${String(tool.thread_affinity)}` : '',
    tool.affinity != null ? `affinity:${String(tool.affinity)}` : '',
  ].filter(Boolean);
}

function skillDetailTools(detail: SkillDetailInstance | null | undefined): ToolSummary[] {
  if (!detail || !Array.isArray(detail.tools)) return [];
  return detail.tools
    .filter((tool): tool is Record<string, unknown> => !!tool && typeof tool === 'object')
    .map((tool) => ({
      name: typeof tool.name === 'string' ? tool.name : '',
      summary: typeof tool.summary === 'string' ? tool.summary : '',
      annotations: readAnnotations(tool),
    }))
    .filter((tool) => tool.name);
}

export type SkillDetailPanelProps = {
  skill: SkillRow;
  detail: SkillDetailPayload | null;
  busy: boolean;
  onReload: () => void;
  onClose: () => void;
  t: Translator;
};

/// Slide-out pane summarising the SKILL.md of a single inventory row.
///
/// Moved from `admin-ui-core.tsx` so the Skills feature owns its own
/// detail surface end-to-end. Surface is unchanged from the pre-split
/// version — markdown preview, tool list, instance pills.
export function SkillDetailPanel({
  skill,
  detail,
  busy,
  onReload,
  onClose,
  t,
}: SkillDetailPanelProps) {
  const selected = detail?.skill ?? detail?.instances?.[0] ?? null;
  const tools = skillDetailTools(selected);
  const dccLabel = skill.dcc_types.join(', ') || selected?.dcc_type || selected?.dcc;
  const loadStateLabel = t(skillStateLabels[skill.load_state]);

  return (
    <section className="skill-detail-panel" aria-live="polite">
      <div className="skill-detail-heading">
        <div>
          <h3>{selected?.name ?? skill.name}</h3>
          <div className="skill-detail-meta">
            <Badge variant="outline" className="source-pill">{dccLabel || t('common.status.unknown')}</Badge>
            <Badge variant={skill.loaded ? 'default' : 'secondary'} className={skill.loaded ? 'badge-ok' : 'badge-muted'}>
              {loadStateLabel}
            </Badge>
            {selected?.instance_short ? (
              <span className="mono-path">
                {t('skillPaths.label.instance', { id: selected.instance_short })}
              </span>
            ) : null}
          </div>
        </div>
        <div className="table-actions">
          <Button
            className="skill-detail-action"
            type="button"
            variant="outline"
            size="sm"
            disabled={busy || skill.load_state === 'catalog_only'}
            onClick={onReload}
          >
            <RiRefreshLine data-icon="inline-start" aria-hidden="true" />
            {busy ? t('common.status.loading') : t('action.reload')}
          </Button>
          <Button
            className="skill-detail-action"
            type="button"
            variant="ghost"
            size="sm"
            onClick={onClose}
          >
            <RiCloseLine data-icon="inline-start" aria-hidden="true" />
            {t('action.close')}
          </Button>
        </div>
      </div>
      {selected?.description ? (
        <p className="skill-detail-description">{selected.description}</p>
      ) : null}
      {selected?.skill_md_path ? (
        <div className="mono-path skill-detail-path">{selected.skill_md_path}</div>
      ) : null}
      <div className="skill-detail-summary-grid">
        <span>
          <strong>{t('skillPaths.table.state')}</strong>
          {loadStateLabel}
        </span>
        <span>
          <strong>{t('skillPaths.metric.actions')}</strong>
          {skill.action_count}
        </span>
        <span>
          <strong>{t('skillPaths.table.instances')}</strong>
          {skill.instance_count}
        </span>
        <span>
          <strong>DCC</strong>
          {dccLabel || t('common.status.unknown')}
        </span>
      </div>
      {detail?.error || selected?.error ? (
        <p className="empty skill-detail-error">{detail?.error ?? selected?.error}</p>
      ) : null}
      {selected?.message ? <p className="empty">{selected.message}</p> : null}
      {tools.length > 0 ? (
        <div className="skill-tool-list">
          {tools.map((tool) => (
            <div className="skill-tool-row" key={tool.name}>
              <code title={tool.name}>{tool.name}</code>
              {tool.summary ? <span>{tool.summary}</span> : null}
              {tool.annotations.length > 0 ? (
                <div className="skill-tool-annotations">
                  {tool.annotations.map((label) => (
                    <Badge variant="outline" className="source-pill" key={`${tool.name}-${label}`}>
                      {label}
                    </Badge>
                  ))}
                </div>
              ) : null}
            </div>
          ))}
        </div>
      ) : null}
      {skill.load_state !== 'catalog_only' ? (
        <SkillMarkdownPreview
          markdown={selected?.markdown}
          frontmatterLabel={t('skillPaths.label.frontmatter')}
          noMarkdownLabel={t('skillPaths.detail.noMarkdown')}
          noBodyLabel={t('skillPaths.detail.noBody')}
          copyLabel={t('action.copy')}
          copiedLabel={t('skillPaths.action.copiedCode')}
        />
      ) : null}
      {skill.instance_details.length > 1 ? (
        <div className="skill-detail-instances">
          {skill.instance_details.map((instance) => (
            <Badge
              variant="outline"
              className="source-pill"
              key={instance.id}
            >
              {instance.dcc_type ?? skill.dcc_type}:{instance.prefix}
            </Badge>
          ))}
        </div>
      ) : null}
    </section>
  );
}
