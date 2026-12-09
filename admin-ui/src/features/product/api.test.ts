import { afterEach, describe, expect, it, vi } from 'vitest';

import { API_BASE } from '../../admin-ui-core';
import { auditI18nNamespaces } from '../../i18n';
import {
  allowedResolvePolicies,
  cloudSessionUsable,
  extractLibraryItems,
  fetchImportJob,
  fetchImportTargets,
  pollImportJobUntilSettled,
  resolveImportJob,
  submitImport,
  waitForVersion,
} from './api';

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

describe('imports', () => {
  afterEach(() => vi.unstubAllGlobals());

  it("go through the gateway's own import routes, not the website's", async () => {
    const calls: Array<{ url: string; method: string }> = [];
    vi.stubGlobal('fetch', async (url: string, init?: RequestInit) => {
      calls.push({ url, method: init?.method ?? 'GET' });
      const body = url.endsWith('/targets')
        ? { protocol_version: 2, instances: [], installed_dccs: [], install_commands: [] }
        : { job_id: 'job-1', request_id: 'req-1', status: 'running', stage: 'downloading' };
      return new Response(JSON.stringify(body), {
        status: url.endsWith('/import') || url.endsWith('/resolve') ? 202 : 200,
        headers: { 'Content-Type': 'application/json' },
      });
    });

    await fetchImportTargets();
    await submitImport({ dcc_type: 'blender', url: 'https://assets.meshy.ai/models/1/a.glb', format: 'glb' });
    await fetchImportJob('job-1');
    await resolveImportJob('job-1', 'close_and_new');

    expect(calls).toEqual([
      { url: `${API_BASE}/imports/targets`, method: 'GET' },
      { url: `${API_BASE}/imports/import`, method: 'POST' },
      { url: `${API_BASE}/imports/jobs/job-1`, method: 'GET' },
      { url: `${API_BASE}/imports/jobs/job-1/resolve`, method: 'POST' },
    ]);
    expect(calls.some(({ url }) => url.includes('/webapp/'))).toBe(false);
  });
  it('wait for a job without counting the time Meshy prepares its file', async () => {
    vi.useFakeTimers();
    try {
      const start = Date.now();
      // Ten minutes preparing, then downloading for good.
      vi.stubGlobal('fetch', async () => {
        const stage = Date.now() - start < 600_000 ? 'preparing' : 'downloading';
        return new Response(JSON.stringify({ job_id: 'job-1', request_id: 'req-1', status: 'running', stage }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
      });
      let settled: unknown;
      const polled = pollImportJobUntilSettled('job-1', undefined, 180_000).then(
        (job) => {
          settled = job;
        },
        (err: unknown) => {
          settled = err;
        },
      );
      await vi.advanceTimersByTimeAsync(770_000);
      expect(settled).toBeUndefined();
      await vi.advanceTimersByTimeAsync(20_000);
      expect(settled).toBeInstanceOf(Error);
      await polled;
    } finally {
      vi.useRealTimers();
    }
  });
  it('wait for a job as long as the gateway may run it', async () => {
    vi.useFakeTimers();
    try {
      const start = Date.now();
      // Close to every limit of the gateway: 170 s starting the app, 290 s
      // downloading with retries, 110 s importing.
      vi.stubGlobal('fetch', async () => {
        const elapsed = Date.now() - start;
        const body =
          elapsed < 570_000
            ? {
              job_id: 'job-1', request_id: 'req-1', status: 'running',
              stage: elapsed < 170_000 ? 'launching_host' : elapsed < 460_000 ? 'downloading' : 'importing',
            }
            : { job_id: 'job-1', request_id: 'req-1', status: 'ok', stage: 'completed' };
        return new Response(JSON.stringify(body), { status: 200, headers: { 'Content-Type': 'application/json' } });
      });
      let settled: unknown;
      const polled = pollImportJobUntilSettled('job-1').then(
        (job) => {
          settled = job;
        },
        (err: unknown) => {
          settled = err;
        },
      );
      await vi.advanceTimersByTimeAsync(569_000);
      expect(settled).toBeUndefined();
      await vi.advanceTimersByTimeAsync(5_000);
      expect(settled).toMatchObject({ status: 'ok' });
      await polled;
    } finally {
      vi.useRealTimers();
    }
  });
  it('stop waiting for a job that never ends, a little after the gateway would end it', async () => {
    vi.useFakeTimers();
    try {
      vi.stubGlobal('fetch', async () =>
        new Response(JSON.stringify({ job_id: 'job-1', request_id: 'req-1', status: 'running', stage: 'downloading' }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        }));
      let settled: unknown;
      const polled = pollImportJobUntilSettled('job-1').then(
        (job) => {
          settled = job;
        },
        (err: unknown) => {
          settled = err;
        },
      );
      await vi.advanceTimersByTimeAsync(629_000);
      expect(settled).toBeUndefined();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(settled).toBeInstanceOf(Error);
      await polled;
    } finally {
      vi.useRealTimers();
    }
  });
  it('stop waiting for a job that never stops preparing', async () => {
    // `downloading` for one answer in every `every` (0: never).
    for (const every of [0, 20]) {
      vi.useFakeTimers();
      try {
        let polls = 0;
        vi.stubGlobal('fetch', async () => {
          polls += 1;
          const stage = every > 0 && polls % every === 0 ? 'downloading' : 'preparing';
          return new Response(JSON.stringify({ job_id: 'job-1', request_id: 'req-1', status: 'running', stage }), {
            status: 200,
            headers: { 'Content-Type': 'application/json' },
          });
        });
        let settled: unknown;
        const polled = pollImportJobUntilSettled('job-1', undefined, 180_000).then(
          (job) => {
            settled = job;
          },
          (err: unknown) => {
            settled = err;
          },
        );
        await vi.advanceTimersByTimeAsync(620_000);
        expect(settled, `every ${every}`).toBeUndefined();
        await vi.advanceTimersByTimeAsync(80_000);
        expect(settled, `every ${every}`).toBeInstanceOf(Error);
        expect((settled as Error).message, `every ${every}`).toMatch(/still preparing/);
        await polled;
      } finally {
        vi.useRealTimers();
        vi.unstubAllGlobals();
      }
    }
  });
  it('offer only the ways to continue a waiting job allows', () => {
    const job = (details?: Record<string, unknown>) => ({
      job_id: 'job-1',
      request_id: 'req-1',
      status: 'needs_action' as const,
      stage: 'awaiting_resolution',
      duration_ms: 0,
      details,
    });
    expect(allowedResolvePolicies(job({ dirty: true, allowed_policies: ['import_resource'] }))).toEqual([
      'import_resource',
    ]);
    expect(allowedResolvePolicies(job({ allowed_policies: ['close_and_new', 'import_resource', 'other'] }))).toEqual([
      'close_and_new',
      'import_resource',
    ]);
    expect(allowedResolvePolicies(job())).toEqual(['close_and_new', 'import_resource']);
  });
});
