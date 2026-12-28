import { afterEach, describe, expect, it, vi } from 'vitest';

import { API_BASE } from '../../admin-ui-core';
import { auditI18nNamespaces } from '../../i18n';
import {
  allowedResolvePolicies,
  cancelImportJob,
  cloudSessionUsable,
  extractLibraryItems,
  fetchImportJob,
  fetchImportTargets,
  pollImportJobUntilSettled,
  resolveImportJob,
  submitImport,
  waitForVersion,
  waitForImportTarget,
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

  it('waits for formats from the selected instance before resolving a library download', async () => {
    vi.useFakeTimers();
    try {
      const ready = { import_supported: true, import_contract: { formats: ['fbx'] } };
      let reads = 0;
      vi.stubGlobal('fetch', async () => Response.json({ instances: [
        { instance_id: 'other', import_supported: true },
        { instance_id: 'chosen', ...(reads++ ? ready : { import_supported: false, unsupported_reason: null }) },
      ] }));
      const target = waitForImportTarget('chosen');
      await vi.advanceTimersByTimeAsync(1_000);
      await expect(target).resolves.toMatchObject({ instance_id: 'chosen', ...ready });
      await expect(waitForImportTarget('gone')).resolves.toBeUndefined();
      vi.stubGlobal('fetch', async () => Response.json({ instances: [
        { instance_id: 'chosen', import_supported: false, unsupported_reason: null },
      ] }));
      const waiting = waitForImportTarget('chosen');
      await vi.advanceTimersByTimeAsync(10_000);
      await expect(waiting).resolves.toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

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
    await cancelImportJob('job-1');

    expect(calls).toEqual([
      { url: `${API_BASE}/imports/targets`, method: 'GET' },
      { url: `${API_BASE}/imports/import`, method: 'POST' },
      { url: `${API_BASE}/imports/jobs/job-1`, method: 'GET' },
      { url: `${API_BASE}/imports/jobs/job-1/resolve`, method: 'POST' },
      { url: `${API_BASE}/imports/jobs/job-1/cancel`, method: 'POST' },
    ]);
    expect(calls.some(({ url }) => url.includes('/webapp/'))).toBe(false);
  });
  it('cancel a job, or say its import has started', async () => {
    let status = 200;
    vi.stubGlobal('fetch', async () => {
      const job = { job_id: 'job-1', request_id: 'req-1', status: 'error', stage: 'awaiting_account', code: 'cancelled' };
      const body = status === 409 ? { status: 'error', code: 'job_not_cancellable', message: 'started' } : job;
      return new Response(JSON.stringify(body), { status, headers: { 'Content-Type': 'application/json' } });
    });
    await expect(cancelImportJob('job-1')).resolves.toMatchObject({ code: 'cancelled' });
    status = 409;
    await expect(cancelImportJob('job-1')).resolves.toBeNull();
    status = 404;
    await expect(cancelImportJob('job-1')).rejects.toThrow();
  });
  for (const [what, pausedStage] of [
    ['the time Meshy prepares its file', 'preparing'],
    ['its wait for a Meshy account', 'awaiting_account'],
  ]) {
  it(`wait for a job without counting ${what}`, async () => {
    vi.useFakeTimers();
    try {
      const start = Date.now();
      // Ten minutes in the paused stage, then downloading for good.
      vi.stubGlobal('fetch', async () => {
        const stage = Date.now() - start < 600_000 ? pausedStage : 'downloading';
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
  }
  it('wait for a job as long as the gateway may run it', async () => {
    vi.useFakeTimers();
    try {
      const start = Date.now();
      // Close to every limit of the gateway: 170 s starting the app, 290 s
      // downloading with retries, 590 s importing.
      vi.stubGlobal('fetch', async () => {
        const elapsed = Date.now() - start;
        const body =
          elapsed < 1_050_000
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
      await vi.advanceTimersByTimeAsync(1_049_000);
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
      await vi.advanceTimersByTimeAsync(1_109_000);
      expect(settled).toBeUndefined();
      await vi.advanceTimersByTimeAsync(10_000);
      expect(settled).toBeInstanceOf(Error);
      await polled;
    } finally {
      vi.useRealTimers();
    }
  });
  for (const [stuck, why] of [
    ['preparing', /still preparing/],
    ['awaiting_account', /still waiting for a Meshy account/],
  ] as const) {
    it(`stop waiting for a job that never leaves ${stuck}`, async () => {
      // `downloading` for one answer in every `every` (0: never).
      for (const every of [0, 20]) {
        vi.useFakeTimers();
        try {
          let polls = 0;
          vi.stubGlobal('fetch', async () => {
            polls += 1;
            const stage = every > 0 && polls % every === 0 ? 'downloading' : stuck;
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
          expect((settled as Error).message, `every ${every}`).toMatch(why);
          await polled;
        } finally {
          vi.useRealTimers();
          vi.unstubAllGlobals();
        }
      }
    });
  }
  for (const [what, timeline] of [
    // Each stage has its own ten minutes.
    ['six minutes for an account, then six preparing', [[360_000, 'awaiting_account'], [720_000, 'preparing']]],
    // Preparing counts across the job, without the wait for an account.
    [
      'eight minutes preparing, an account, then two preparing',
      [[480_000, 'preparing'], [540_000, 'awaiting_account'], [660_000, 'preparing']],
    ],
    // A wait for an account too short to see between two spells of
    // preparing: the gateway gives them ten minutes together.
    [
      'two spells of preparing around a wait for an account it never saw',
      [[400_000, 'preparing'], [400_500, 'downloading'], [600_000, 'preparing'], [610_000, 'downloading']],
    ],
    // Near every limit of the gateway: 170 s starting the app, 280 s
    // redeeming and downloading in three spells, 110 s importing; six
    // minutes for an account and six preparing on top.
    [
      'six minutes for an account and six preparing near every other limit',
      [
        [170_000, 'launching_host'],
        [270_000, 'downloading'],
        [630_000, 'awaiting_account'],
        [780_000, 'downloading'],
        [1_140_000, 'preparing'],
        [1_170_000, 'downloading'],
        [1_280_000, 'importing'],
      ],
    ],
  ] as const) {
    it(`wait for a job that spends ${what}`, async () => {
      vi.useFakeTimers();
      try {
        const start = Date.now();
        vi.stubGlobal('fetch', async () => {
          const elapsed = Date.now() - start;
          const stage = timeline.find(([until]) => elapsed < until)?.[1];
          const job = stage
            ? { job_id: 'job-1', request_id: 'req-1', status: 'running', stage }
            : { job_id: 'job-1', request_id: 'req-1', status: 'ok', stage: 'completed' };
          return new Response(JSON.stringify(job), { status: 200, headers: { 'Content-Type': 'application/json' } });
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
        await vi.advanceTimersByTimeAsync(timeline[timeline.length - 1][0] + 5_000);
        expect(settled).toMatchObject({ status: 'ok' });
        await polled;
      } finally {
        vi.useRealTimers();
        vi.unstubAllGlobals();
      }
    });
  }
  it('stop waiting for a job that takes turns preparing and waiting for an account', async () => {
    vi.useFakeTimers();
    try {
      const start = Date.now();
      // 500 s preparing, 1 s waiting for an account, and again.
      vi.stubGlobal('fetch', async () => {
        const stage = (Date.now() - start) % 501_000 < 500_000 ? 'preparing' : 'awaiting_account';
        return new Response(JSON.stringify({ job_id: 'job-1', request_id: 'req-1', status: 'running', stage }), {
          status: 200,
          headers: { 'Content-Type': 'application/json' },
        });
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
      // 500 s, then 130 s more after the moment of waiting.
      await vi.advanceTimersByTimeAsync(625_000);
      expect(settled).toBeUndefined();
      await vi.advanceTimersByTimeAsync(15_000);
      expect(settled).toBeInstanceOf(Error);
      expect((settled as Error).message).toMatch(/still preparing/);
      await polled;
    } finally {
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });
  it('stop waiting for an account on what the job has left of its ten minutes', async () => {
    vi.useFakeTimers();
    try {
      const start = Date.now();
      // Four minutes for an account, eight preparing, then waiting again.
      vi.stubGlobal('fetch', async () => {
        const elapsed = Date.now() - start;
        const stage = elapsed < 240_000 ? 'awaiting_account' : elapsed < 720_000 ? 'preparing' : 'awaiting_account';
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
      await vi.advanceTimersByTimeAsync(720_000 + 380_000);
      expect(settled).toBeUndefined();
      await vi.advanceTimersByTimeAsync(20_000);
      expect(settled).toBeInstanceOf(Error);
      expect((settled as Error).message).toMatch(/still waiting for a Meshy account/);
      await polled;
    } finally {
      vi.useRealTimers();
      vi.unstubAllGlobals();
    }
  });
  it('stop polling a job once the page no longer follows it', async () => {
    const running = { job_id: 'job-1', request_id: 'req-1', status: 'running', stage: 'awaiting_account' };
    let fetches = 0;
    let answer: (() => void) | undefined;
    vi.stubGlobal('fetch', async () => {
      fetches += 1;
      // The second poll gets its answer only when the test says so.
      if (fetches === 2) await new Promise<void>((resolve) => (answer = resolve));
      return new Response(JSON.stringify(running), { status: 200, headers: { 'Content-Type': 'application/json' } });
    });
    const seen: string[] = [];

    // Between polls: it stops at once, without another poll.
    const between = new AbortController();
    let polled = pollImportJobUntilSettled('job-1', (job) => seen.push(job.job_id), undefined, between.signal);
    await vi.waitFor(() => expect(seen).toHaveLength(1));
    between.abort();
    await expect(polled).rejects.toThrow();
    expect(fetches).toBe(1);

    // During a poll: its answer is not shown.
    const during = new AbortController();
    polled = pollImportJobUntilSettled('job-1', (job) => seen.push(job.job_id), undefined, during.signal);
    await vi.waitFor(() => expect(answer).toBeDefined());
    during.abort();
    answer!();
    await expect(polled).rejects.toThrow();
    await new Promise((resolve) => setTimeout(resolve, 700));
    expect(fetches).toBe(2);
    expect(seen).toEqual(['job-1']);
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
