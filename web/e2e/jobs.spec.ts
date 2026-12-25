import { expect, test, type Page, type Request } from '@playwright/test';

import { ecuVin } from './ecu.ts';
import { PASSWORD, USERNAME } from './operator.ts';
import { signIn } from './session.ts';

/** The real agent `ngr-e2e-server` connects, and one of its rows that are never online. */
const ONLINE_AGENT = 'E2E Bench Agent';
const OFFLINE_AGENT = 'E2E Workstation';

const stateOf = (page: Page) => page.getByRole('definition').getByRole('status');
const cancelButton = (page: Page) => page.getByRole('button', { name: 'Cancel job' });
const resumeButton = (page: Page) => page.getByRole('button', { name: 'Resume' });
const createButton = (page: Page) => page.getByRole('button', { name: 'Create job' });

async function signedIn(page: Page): Promise<void> {
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);
  await expect(page.getByRole('table', { name: 'Agents' })).toBeVisible();
}

/** Chooses the real agent, its VCI and the stored document in the job form. */
async function fillForm(page: Page): Promise<void> {
  await page.getByLabel('Agent', { exact: true }).selectOption({ label: ONLINE_AGENT });
  await page.getByLabel('VCI', { exact: true }).selectOption('sim-vci');
  // The one stored document; the first option is the prompt to choose.
  await page.getByLabel('IR document').selectOption({ index: 1 });
}

/**
 * Creates a job for an agent that is never online, through the page's own `fetch` (the form does
 * not offer such an agent). The server never sends it, so it stays `received` until someone
 * cancels it. Opens its view.
 */
async function openWaitingJob(page: Page): Promise<string> {
  const jobId = await page.evaluate(async (name) => {
    const agents = (await (await fetch('/api/v1/agents')).json()) as {
      agentId: string;
      displayName: string;
    }[];
    const { documents } = (await (await fetch('/api/v1/documents')).json()) as {
      documents: { digest: string }[];
    };
    const created = await fetch('/api/v1/jobs', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json', 'Idempotency-Key': crypto.randomUUID() },
      body: JSON.stringify({
        kind: 'acquire',
        agentId: agents.find(({ displayName }) => displayName === name)?.agentId,
        vciId: 'sim-vci',
        irDigests: [documents[0]?.digest],
      }),
    });
    return ((await created.json()) as { jobId: string }).jobId;
  }, OFFLINE_AGENT);
  await page.evaluate((jobId) => {
    location.hash = `job=${jobId}`;
  }, jobId);
  await expect(stateOf(page)).toHaveText('received');
  return jobId;
}

/** Counts the reads of jobs the page sends from now on. */
function countJobReads(page: Page): () => number {
  let reads = 0;
  page.on('request', (request: Request) => {
    if (request.method() === 'GET' && /\/api\/v1\/jobs\/[^/]+$/.test(request.url())) reads += 1;
  });
  return () => reads;
}

/**
 * Lets ten seconds of the page's faked clock pass, in steps that each let a read in flight finish
 * first: the next read's timer is set only when an answer has arrived.
 */
async function passTime(page: Page): Promise<void> {
  const roundTrip = () => page.evaluate(async () => (await fetch('/api/v1/me')).status);
  for (let step = 0; step < 4; step += 1) {
    await roundTrip();
    await page.clock.runFor(2_500);
  }
  await roundTrip();
}

test('a job created in the form completes, and its result shows the VIN', async ({ page }) => {
  // Above the two waits below, 30 s each, so that a job that hangs fails with its wait's message.
  test.setTimeout(90_000);
  await signedIn(page);
  await expect(
    page.getByLabel('Agent', { exact: true }).locator('option', { hasText: OFFLINE_AGENT }),
  ).toBeDisabled();
  await fillForm(page);
  await createButton(page).click();

  await expect(page.getByRole('heading', { name: 'Job' })).toBeFocused();
  await expect(page).toHaveURL(/#job=[0-9a-f-]{36}$/);
  await expect(stateOf(page), 'the job completes').toHaveText('completed', { timeout: 30_000 });
  await expect(cancelButton(page)).toHaveCount(0);

  // The first request of the procedure reads the VIN (DID 0xF190), answered 0x62 F1 90 and the VIN.
  const values = page.getByRole('table', { name: 'Final values' });
  await expect(values, "the job's result is shown").toContainText(ecuVin(), { timeout: 30_000 });
  await expect(values).toContainText('62 F1 90');
  await expect(page.locator('details')).not.toHaveAttribute('open', /.*/);

  // The address alone finds the job again.
  await page.reload();
  await expect(values).toContainText(ecuVin());
  await page.getByRole('link', { name: 'Back to agents and new job' }).click();
  await expect(page.getByRole('table', { name: 'Agents' })).toBeVisible();
});

test('a job that no agent has taken is cancelled from its view', async ({ page }) => {
  await signedIn(page);
  await openWaitingJob(page);

  await cancelButton(page).click();

  await expect(stateOf(page)).toHaveText('cancelled');
  await expect(cancelButton(page)).toHaveCount(0);
});

test('a job is read again and again, but not while the page is hidden', async ({ page }) => {
  await page.clock.install();
  await signedIn(page);
  await openWaitingJob(page);
  const reads = countJobReads(page);
  await expect.poll(reads).toBeGreaterThan(1);

  const setVisibility = (state: 'hidden' | 'visible') =>
    page.evaluate((state) => {
      Object.defineProperty(document, 'visibilityState', { value: state, configurable: true });
      document.dispatchEvent(new Event('visibilitychange'));
    }, state);
  await setVisibility('hidden');
  const before = reads();
  await passTime(page);
  expect(reads()).toBe(before);

  await setVisibility('visible');
  await expect.poll(reads).toBeGreaterThan(before);
});

test('reading stops after 15 minutes without input until Resume is pressed', async ({ page }) => {
  await page.clock.install();
  await signedIn(page);
  await openWaitingJob(page);
  const reads = countJobReads(page);

  await page.clock.fastForward('14:00');
  await expect.poll(reads).toBeGreaterThan(1);
  await expect(resumeButton(page)).toHaveCount(0);

  await page.clock.fastForward('02:00');
  await expect(resumeButton(page)).toBeVisible();
  const stopped = reads();
  await passTime(page);
  // Input alone does not start it again.
  await page.getByRole('heading', { name: 'Job' }).click();
  await passTime(page);
  expect(reads()).toBe(stopped);

  await resumeButton(page).click();
  await expect.poll(reads).toBeGreaterThan(stopped);
  await expect(resumeButton(page)).toHaveCount(0);
});

// The answers below are faked in the browser: the real server does not give them on demand.
const FAKE_JOB = '01900000-0000-7000-8000-000000000001';

async function fakeCompletedJob(page: Page, result: unknown): Promise<void> {
  await page.route(`**/api/v1/jobs/${FAKE_JOB}`, (route) =>
    route.fulfill({ json: { jobId: FAKE_JOB, kind: 'acquire', state: 'completed' } }),
  );
  await page.route(`**/api/v1/jobs/${FAKE_JOB}/result`, (route) =>
    route.fulfill({ json: result }),
  );
  await page.route(
    `**/api/v1/jobs/${FAKE_JOB}/result`,
    (route) =>
      route.fulfill({
        status: 404,
        json: { title: 'Result not available', code: 'RESULT_NOT_AVAILABLE' },
      }),
    { times: 1 },
  );
  await signedIn(page);
  await page.goto(`/#job=${FAKE_JOB}`);
}

test('a result of another shape is asked for until it is there and shown as JSON only', async ({
  page,
}) => {
  await fakeCompletedJob(page, { report: '<img src=x onerror=alert(1)>' });

  await page.getByText('Result as JSON').click();
  await expect(page.locator('pre')).toHaveText('{"report":"<img src=x onerror=alert(1)>"}');
  await expect(page.getByRole('table', { name: 'Final values' })).toHaveCount(0);
  await expect(page.locator('ngr-job-view img')).toHaveCount(0);
});

test('a number too large to show exactly leaves the result to its JSON', async ({ page }) => {
  await fakeCompletedJob(page, { stack: [{ I64: 2 ** 60 }], locals: [], globals: [] });

  await expect(page.getByText('Result as JSON')).toBeVisible();
  await expect(page.getByRole('table', { name: 'Final values' })).toHaveCount(0);
});

test('a refused creation says why', async ({ page }) => {
  await page.route('**/api/v1/jobs', (route) =>
    route.fulfill({
      status: 409,
      contentType: 'application/problem+json',
      body: JSON.stringify({ title: 'Vehicle locked', status: 409, code: 'VEHICLE_LOCKED' }),
    }),
  );
  await signedIn(page);
  await fillForm(page);
  await createButton(page).click();

  await expect(page.locator('ngr-job-form').getByRole('alert').last()).toHaveText(
    'Creating the job failed: Vehicle locked (HTTP status 409, VEHICLE_LOCKED).',
  );
});

test('a creation whose answer was lost is sent again under the same key', async ({ page }) => {
  const keys: (string | undefined)[] = [];
  await page.route('**/api/v1/jobs', async (route) => {
    keys.push(route.request().headers()['idempotency-key']);
    await route.abort();
  });
  await signedIn(page);
  await fillForm(page);
  const message = page.locator('ngr-job-form').getByRole('alert').last();
  for (const sent of [1, 2]) {
    await createButton(page).click();
    await expect.poll(() => keys.length).toBe(sent);
    await expect(message).toHaveText('Creating the job failed: the server could not be reached.');
  }
  await page.getByLabel('VIN (optional)').fill(ecuVin());
  await createButton(page).click();
  await expect.poll(() => keys.length).toBe(3);

  expect(keys[1]).toBe(keys[0]);
  expect(keys[2]).not.toBe(keys[0]);
});
