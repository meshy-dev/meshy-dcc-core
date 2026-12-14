import { useCallback, useEffect, useMemo, useState } from 'react';
import {
  RiFileCopyLine,
  RiFolderOpenLine,
  RiRefreshLine,
} from '@remixicon/react';
import type {
  ClientPlatform,
  HealthPayload,
  IdeTarget,
  InstanceRow,
  InstanceSummary,
  NavigateOptions,
  Panel,
  SetupUrlMode,
  Translator,
} from '../admin-types';
import {
  backendAccessUrls,
  configPathFileUrl,
  configPathForTarget,
  detectClientPlatform,
  gatewayMcpUrl,
  IDE_TARGETS,
  ideConfigText,
  IdeIcon,
  instanceSetupLabel,
  lanGatewayMcpUrl,
  PanelHeader,
  StatusLine,
} from '../admin-ui-core';
import { Button } from '../components/ui/button';
import {
  Select,
  SelectContent,
  SelectGroup,
  SelectItem,
  SelectTrigger,
  SelectValue,
} from '../components/ui/select';
import { CommandCenterPanel } from '../features/setup';

export type SetupPanelSectionProps = {
  health: HealthPayload | null;
  instanceRows: InstanceRow[];
  instanceSummary: InstanceSummary;
  setupUrlMode: SetupUrlMode;
  onSetupUrlModeChange: (mode: SetupUrlMode) => void;
  directInstanceId: string;
  onDirectInstanceIdChange: (id: string) => void;
  updatedAt: string;
  error?: string;
  copiedNotice: string;
  onCopy: (text: string, label: string) => Promise<boolean>;
  onNotice: (message: string, durationMs?: number) => void;
  onGoToPanel: (panel: Panel, opts?: NavigateOptions) => void;
  onRefresh: () => void;
  t: Translator;
};

export function SetupPanelSection({
  health,
  instanceRows,
  instanceSummary,
  setupUrlMode,
  onSetupUrlModeChange,
  directInstanceId,
  onDirectInstanceIdChange,
  updatedAt,
  error,
  copiedNotice,
  onCopy,
  onNotice,
  onGoToPanel,
  onRefresh,
  t,
}: SetupPanelSectionProps) {
  const [clientPlatform] = useState<ClientPlatform>(() => detectClientPlatform());

  const directSetupInstanceRows = useMemo(
    () => instanceRows.filter((instance) => !instance.stale && instance.mcp_url && !instance.mcp_url.includes(':0/')),
    [instanceRows],
  );
  const selectedDirectInstance = useMemo(
    () => directSetupInstanceRows.find((instance) => instance.instance_id === directInstanceId) ?? directSetupInstanceRows[0] ?? null,
    [directInstanceId, directSetupInstanceRows],
  );
  const lanUrl = useMemo(() => lanGatewayMcpUrl(), []);
  const setupMcpUrl = useMemo(() => {
    if (setupUrlMode === 'lan' && lanUrl) {
      return lanUrl;
    }
    if (setupUrlMode === 'direct' && selectedDirectInstance) {
      try {
        return backendAccessUrls(selectedDirectInstance.mcp_url).mcp;
      } catch {
        return selectedDirectInstance.mcp_url;
      }
    }
    return gatewayMcpUrl(health);
  }, [health, lanUrl, selectedDirectInstance, setupUrlMode]);

  useEffect(() => {
    if (!directInstanceId && directSetupInstanceRows.length > 0) {
      onDirectInstanceIdChange(directSetupInstanceRows[0].instance_id);
    }
  }, [directInstanceId, directSetupInstanceRows, onDirectInstanceIdChange]);

  const openConfigLocation = useCallback((target: IdeTarget, configPath: string) => {
    const href = configPathFileUrl(configPath);
    if (href) {
      window.open(href, '_blank', 'noopener,noreferrer');
      onNotice(t('common.notice.openedConfigPath', { label: target.label }), 1800);
      return;
    }
    void onCopy(configPath, `${target.label} config path`);
  }, [onCopy, onNotice, t]);

  return (
    <section className="panel active setup-panel">
      <PanelHeader
        title={t('navigation.panel.setup')}
        meta={setupMcpUrl}
        action={(
          <Button type="button" size="sm" onClick={onRefresh}>
            <RiRefreshLine data-icon="inline-start" aria-hidden="true" />
            {t('action.refresh')}
          </Button>
        )}
      />
      <StatusLine text={copiedNotice || updatedAt} error={error} />
      <CommandCenterPanel
        health={health}
        instanceSummary={instanceSummary}
        mcpUrl={setupMcpUrl}
        onCopy={onCopy}
        onOpenInstances={() => onGoToPanel('instances')}
        onOpenMarketplace={() => onGoToPanel('discover', { discoverTab: 'marketplace' })}
        onOpenSkills={() => onGoToPanel('discover', { discoverTab: 'skills' })}
        t={t}
      />
      <div className="setup-controls">
        <div className="setup-mode-group" role="group" aria-label={t('setup.aria.endpoint')}>
          <button
            className={setupUrlMode === 'local' ? 'setup-mode active' : 'setup-mode'}
            type="button"
            aria-pressed={setupUrlMode === 'local'}
            onClick={() => onSetupUrlModeChange('local')}
          >
            {t('setup.mode.local')}
          </button>
          <button
            className={setupUrlMode === 'lan' ? 'setup-mode active' : 'setup-mode'}
            type="button"
            aria-pressed={setupUrlMode === 'lan'}
            disabled={!lanUrl}
            onClick={() => lanUrl && onSetupUrlModeChange('lan')}
          >
            {t('setup.mode.lan')}
          </button>
          <button
            className={setupUrlMode === 'direct' ? 'setup-mode active' : 'setup-mode'}
            type="button"
            aria-pressed={setupUrlMode === 'direct'}
            disabled={directSetupInstanceRows.length === 0}
            onClick={() => directSetupInstanceRows.length > 0 && onSetupUrlModeChange('direct')}
          >
            {t('setup.mode.direct')}
          </button>
        </div>
        <div className="setup-url-box">
          <span>{t('setup.label.url')}</span>
          <code>{setupMcpUrl}</code>
          <Button
            className="setup-inline-action"
            type="button"
            variant="outline"
            size="sm"
            onClick={() => onCopy(setupMcpUrl, 'MCP URL')}
          >
            <RiFileCopyLine data-icon="inline-start" aria-hidden="true" />
            {t('action.copy')}
          </Button>
        </div>
        {setupUrlMode === 'direct' ? (
          <div className="setup-instance-picker">
            <span id="setup-instance-picker-label">{t('common.table.instance')}</span>
            <Select
              value={selectedDirectInstance?.instance_id ?? ''}
              disabled={directSetupInstanceRows.length === 0}
              onValueChange={onDirectInstanceIdChange}
            >
              <SelectTrigger
                className="admin-select-trigger setup-instance-select-trigger"
                id="setup-instance-picker"
                size="sm"
                aria-labelledby="setup-instance-picker-label"
              >
                <SelectValue />
              </SelectTrigger>
              <SelectContent className="admin-select-content" position="popper" align="start">
                <SelectGroup>
                  {directSetupInstanceRows.map((instance) => (
                    <SelectItem key={instance.instance_id} value={instance.instance_id}>
                      {instanceSetupLabel(instance)}
                    </SelectItem>
                  ))}
                </SelectGroup>
              </SelectContent>
            </Select>
          </div>
        ) : null}
      </div>
      <div className="ide-grid">
        {IDE_TARGETS.map((target) => {
          const config = ideConfigText(target, setupMcpUrl);
          const configPath = configPathForTarget(target, clientPlatform);
          return (
            <article key={target.id} className="ide-card">
              <div className="ide-card-head">
                <IdeIcon target={target} />
                <div>
                  <h3>{target.label}</h3>
                  <p className="mono-path">{configPath}</p>
                </div>
              </div>
              <pre className="ide-config-preview">{config}</pre>
              <div className="ide-card-actions">
                <Button
                  className="ide-card-action"
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => onCopy(config, `${target.label} config`)}
                >
                  <RiFileCopyLine data-icon="inline-start" aria-hidden="true" />
                  {t('common.action.copy')}
                </Button>
                <Button
                  className="ide-card-action"
                  type="button"
                  variant="secondary"
                  size="sm"
                  onClick={() => openConfigLocation(target, configPath)}
                >
                  <RiFolderOpenLine data-icon="inline-start" aria-hidden="true" />
                  {t('common.action.openFile')}
                </Button>
              </div>
            </article>
          );
        })}
      </div>
    </section>
  );
}
