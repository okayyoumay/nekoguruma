import { expect, test, type Page } from '@playwright/test';

import { openJob, signedIn, stateOf } from './jobs.ts';
import { watchProblems } from './problems.ts';

// The job and the answers below are faked in the browser: the real server does not give them on
// demand. The log of a real job is opened in the work records' second-session test.
const JOB = '01900000-0000-7000-8000-000000000021';
const JOB_URL = `**/api/v1/jobs/${JOB}`;

const stored = { generation: 1, requestState: 'accepted', sizeBytes: 10, sha256: '0'.repeat(64) };

/** A cancelled job whose list of logs is what `logs` then says. */
async function fakeEndedJob(page: Page, logs: () => object[]): Promise<void> {
  await page.route(JOB_URL, (route) =>
    route.fulfill({ json: { jobId: JOB, kind: 'acquire', state: 'cancelled' } }),
  );
  await page.route(`${JOB_URL}/comm-logs`, (route) =>
    route.fulfill({ json: { commLogs: logs() } }),
  );
}

async function openFakeJob(page: Page): Promise<void> {
  await signedIn(page);
  await openJob(page, JOB);
  await expect(stateOf(page)).toHaveText('cancelled');
}

const requestButton = (page: Page) =>
  page.getByRole('button', { name: 'Request communication log' });
const lineTable = (page: Page) => page.getByRole('table', { name: 'Log of generation 1' });

const exchange = (seq: number, service: string) =>
  JSON.stringify({
    seq,
    event: 'exchange',
    request: { service, bytes: { clear: '2701', data: { kind: 'secret', len: 4 } } },
    outcome: { result: 'positive', response: { clear: '6701' } },
    times: { agent: { before_wall_unix_ms: 0, end_wall_unix_ms: 1000 } },
  });

test('a long log shows its first 5,000 lines, with what it holds as text', async ({ page }) => {
  const problems = await watchProblems(page);
  const markup = '<img src=x onerror="document.title=1">';
  const lines = [exchange(1, markup)];
  for (let seq = 2; seq <= 6_000; seq += 1) {
    lines.push(JSON.stringify({ seq, event: 'procedure_log', message: `line ${seq}` }));
  }
  await fakeEndedJob(page, () => [stored]);
  await page.route(`${JOB_URL}/comm-logs/1`, (route) =>
    route.fulfill({ contentType: 'application/x-ndjson', body: `${lines.join('\n')}\n` }),
  );
  await openFakeJob(page);
  // A stored log is not asked for again.
  await expect(requestButton(page)).toHaveCount(0);
  await expect(page.getByRole('link', { name: 'Download' })).toHaveAttribute(
    'href',
    `/api/v1/jobs/${JOB}/comm-logs/1`,
  );

  await page.getByRole('button', { name: 'Open' }).click();

  const table = lineTable(page);
  // The header row, the exchange's request and response, and lines 2 to 5,000.
  await expect(table.getByRole('row')).toHaveCount(1 + 2 + 4_999);
  await expect(page.getByText('Only the first 5,000 lines are shown.')).toBeVisible();
  const request = table.getByRole('row').nth(1);
  await expect(request).toContainText('27 01 + 4 bytes not logged (secret)');
  await expect(request).toContainText('1970-01-01T00:00:00.000Z');
  await expect(request).toContainText(markup);
  await expect(table.locator('img')).toHaveCount(0);
  await expect(table.getByRole('row').nth(2)).toContainText('67 01');
  await expect(table.getByRole('row').last()).toContainText('line 5000');
  expect(problems).toEqual([]);
});

test('a log whose transfer breaks off shows an error and no lines', async ({ page }) => {
  // A body that fails after its first line, as when the server breaks the transfer off.
  await page.addInitScript((line) => {
    const send = window.fetch.bind(window);
    window.fetch = async (input, init) => {
      if (typeof input !== 'string' || !input.endsWith('/comm-logs/1')) return send(input, init);
      let sent = false;
      return new Response(
        new ReadableStream<Uint8Array>({
          pull(controller) {
            if (sent) controller.error(new TypeError('network error'));
            else controller.enqueue(new TextEncoder().encode(`${line}\n`));
            sent = true;
          },
        }),
      );
    };
  }, exchange(1, 'securityAccess'));
  await fakeEndedJob(page, () => [stored]);
  await openFakeJob(page);

  await page.getByRole('button', { name: 'Open' }).click();

  await expect(page.getByText('Opening the log failed: the transfer broke off')).toBeVisible();
  await expect(lineTable(page)).toHaveCount(0);
});

test('a negative response shows its NRC, and a long text is cut', async ({ page }) => {
  const negative = JSON.stringify({
    seq: 1,
    event: 'exchange',
    request: { service: 'x'.repeat(1_500), bytes: { clear: '2701' } },
    outcome: {
      result: 'negative',
      response: { clear: '7F2735' },
      nrc: '0x35',
      nrc_name: 'invalidKey',
    },
  });
  await fakeEndedJob(page, () => [stored]);
  await page.route(`${JOB_URL}/comm-logs/1`, (route) => route.fulfill({ body: `${negative}\n` }));
  await openFakeJob(page);

  await page.getByRole('button', { name: 'Open' }).click();

  const rows = lineTable(page).getByRole('row');
  await expect(rows.nth(1).getByRole('cell').last()).toHaveText(
    `${'x'.repeat(1_000)}… (truncated)`,
  );
  await expect(rows.nth(2)).toContainText('negative · invalidKey · 0x35');
});

test('a log with an over-long line is not shown, and says why', async ({ page }) => {
  await fakeEndedJob(page, () => [stored]);
  await page.route(`${JOB_URL}/comm-logs/1`, (route) =>
    route.fulfill({ body: `${'x'.repeat(1_000_001)}\n` }),
  );
  await openFakeJob(page);

  await page.getByRole('button', { name: 'Open' }).click();

  await expect(page.getByText('one of its lines is too long to show')).toBeVisible();
  await expect(lineTable(page)).toHaveCount(0);
});

test('Refresh reads a settled list again', async ({ page }) => {
  let logs: object[] = [];
  await fakeEndedJob(page, () => logs);
  await openFakeJob(page);
  await expect(page.getByText('No log has been requested.')).toBeVisible();

  logs = [stored];
  await page.getByRole('button', { name: 'Refresh logs' }).click();

  await expect(page.getByRole('cell', { name: 'Stored' })).toBeVisible();
});

const SCOPE = {
  jobs: [
    {
      jobId: JOB,
      generation: 1,
      agentId: JOB,
      vin: 'TESTVIN0000000001',
      created: '2026-12-01T00:00:00Z',
      ended: '2026-12-01T00:01:00Z',
      log: { state: 'none' },
      requestable: true,
    },
  ],
  scopeDigest: 'a'.repeat(64),
};

test('a request is sent for the scope shown, and its state followed until stored', async ({
  page,
}) => {
  let logs: object[] = [];
  await fakeEndedJob(page, () => logs);
  await page.route(`**/api/v1/comm-log-uploads/scope?jobId=${JOB}`, (route) =>
    route.fulfill({ json: SCOPE }),
  );
  const sent: unknown[] = [];
  await page.route('**/api/v1/comm-log-uploads', (route) => {
    sent.push(route.request().postDataJSON());
    logs = [{ generation: 1, requestState: 'requested' }];
    return route.fulfill({ status: 202, json: { jobs: [] } });
  });
  await openFakeJob(page);
  await expect(page.getByText('No log has been requested.')).toBeVisible();

  await requestButton(page).click();
  await expect(page.getByText('VIN TESTVIN0000000001')).toBeVisible();
  // The scope is shown before anything is sent.
  expect(sent).toEqual([]);
  await page.getByRole('button', { name: 'Send the request' }).click();

  await expect(page.getByRole('cell', { name: 'Requested; waiting for the agent' })).toBeVisible();
  expect(sent).toEqual([{ jobIds: [JOB], scopeDigest: SCOPE.scopeDigest }]);
  await expect(requestButton(page)).toHaveCount(0);
  logs = [stored];
  await expect(page.getByRole('cell', { name: 'Stored' })).toBeVisible();
});

test('an operator who did not create the job is told who may request its log', async ({ page }) => {
  await fakeEndedJob(page, () => [{ generation: 1, requestState: 'refused' }]);
  await page.route(`**/api/v1/comm-log-uploads/scope?jobId=${JOB}`, (route) =>
    route.fulfill({ status: 404, json: { title: 'No such job', status: 404 } }),
  );
  await openFakeJob(page);
  await expect(page.getByRole('cell', { name: 'Refused by the agent' })).toBeVisible();

  await requestButton(page).click();

  await expect(
    page.getByText('Only the operator who created the job can request its log.'),
  ).toBeVisible();
});

test('an operator without the role worker is offered no request', async ({ page }) => {
  for (const path of ['**/api/v1/me', '**/api/v1/login']) {
    await page.route(path, async (route) => {
      const answer = await route.fetch();
      const operator = (await answer.json()) as Record<string, unknown>;
      await route.fulfill(
        answer.ok()
          ? { response: answer, json: { ...operator, roles: ['viewer'] } }
          : { response: answer },
      );
    });
  }
  await fakeEndedJob(page, () => []);
  await openFakeJob(page);
  await expect(page.getByText('No log has been requested.')).toBeVisible();
  await expect(requestButton(page)).toHaveCount(0);
});
