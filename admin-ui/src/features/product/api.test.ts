import { describe, expect, it } from 'vitest';

import { auditI18nNamespaces } from '../../i18n';
import { cloudSessionUsable, extractLibraryItems, waitForVersion } from './api';

describe('waitForVersion', () => {
  it('keeps polling through a restart until the new version answers', async () => {
    const answers: Array<string | Error> = ['0.2.1', new Error('connection refused'), '0.2.2'];
    let reads = 0;
    const read = async () => {
      const answer = answers[Math.min(reads++, answers.length - 1)];
      if (answer instanceof Error) throw answer;
      return answer;
    };
    await expect(waitForVersion(read, '0.2.2', { timeoutMs: 1_000, intervalMs: 1 })).resolves.toBe(true);
    expect(reads).toBe(3);
  });

  it('gives up when the new version never answers', async () => {
    await expect(waitForVersion(async () => '0.2.1', '0.2.2', { timeoutMs: 20, intervalMs: 5 })).resolves.toBe(false);
  });
});

describe('extractLibraryItems', () => {
  it('normalizes Hosted MCP task payloads into library items', () => {
    const items = extractLibraryItems({
      items: [
        {
          id: 'task-1',
          prompt: 'Sci-fi crate',
          status: 'SUCCEEDED',
          thumbnail_url: 'https://assets.meshy.ai/thumbs/1.png',
          model_urls: {
            glb: 'https://assets.meshy.ai/models/1/crate.glb',
            fbx: 'https://assets.meshy.ai/models/1/crate.fbx',
          },
        },
        {
          task_id: 'task-2',
          name: 'Stone Statue',
          status: 'SUCCEEDED',
        },
      ],
    });
    expect(items).toHaveLength(2);
    expect(items[0]).toMatchObject({
      id: 'task-1',
      name: 'Sci-fi crate',
      status: 'SUCCEEDED',
      thumbnailUrl: 'https://assets.meshy.ai/thumbs/1.png',
      formats: ['glb', 'fbx'],
    });
    expect(items[1]).toMatchObject({
      id: 'task-2',
      name: 'Stone Statue',
      formats: ['glb', 'fbx', 'obj'],
    });
  });

  it('keeps every locale namespace synchronized', () => {
    expect(auditI18nNamespaces()).toEqual([]);
  });
});

describe('cloudSessionUsable', () => {
  it('keeps an expired session that can be renewed', () => {
    expect(cloudSessionUsable({ signed_in: true, expired: true, has_refresh_token: true })).toBe(true);
  });

  it('accepts a live session and an API key', () => {
    expect(cloudSessionUsable({ signed_in: true, expired: false, has_refresh_token: false })).toBe(true);
    expect(cloudSessionUsable({ signed_in: true, source: 'env_api_key', expired: false })).toBe(true);
  });

  it('asks for sign-in when the session is gone or cannot be renewed', () => {
    expect(cloudSessionUsable(undefined)).toBe(false);
    expect(cloudSessionUsable({ signed_in: false, expired: false, has_refresh_token: false })).toBe(false);
    expect(cloudSessionUsable({ signed_in: true, expired: true, has_refresh_token: false })).toBe(false);
  });
});
