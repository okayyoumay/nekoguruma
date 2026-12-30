import { text } from 'node:stream/consumers';

import { expect, test, type Page, type Request, type Route } from '@playwright/test';

import { ecuVin } from './ecu.ts';
import {
  createThroughPage,
  OFFLINE_AGENT,
  ONLINE_AGENT,
  openJob,
  passTime,
  roundTrip,
  setVisibility,
  signedIn,
  stateOf,
} from './jobs.ts';
import { PASSWORD, WORKER_USERNAME } from './operator.ts';
import { signIn } from './session.ts';

const cancelButton = (page: Page) => page.getByRole('button', { name: 'Cancel job' });
const resumeButton = (page: Page) => page.getByRole('button', { name: 'Resume' });
const createButton = (page: Page) => page.getByRole('button', { name: 'Create job' });

/**
 * Chooses the real agent, its VCI and the stored document of the variant `variant` in the job
 * form.
 */
async function fillForm(page: Page, variant = 'sim'): Promise<void> {
  await page.getByLabel('Agent', { exact: true }).selectOption({ label: ONLINE_AGENT });
  await page.getByLabel('VCI', { exact: true }).selectOption('sim-vci');
  // The option's label starts with the variant name, followed by " (".
  const documents = page.getByLabel('IR document');
  const name = variant.replace(/[.*+?^${}()|[\]\\]/g, '\\$&');
  const option = documents.locator('option', { hasText: new RegExp(`^\\s*${name} \\(`) });
  const digest = await option.getAttribute('value');
  await documents.selectOption(digest);
}

/**
 * Creates a job for an agent that is never online. The server never sends it, so it stays
 * `received` until someone cancels it. Opens its view.
 */
async function openWaitingJob(page: Page): Promise<string> {
  const jobId = await createThroughPage(page, OFFLINE_AGENT, 'acquire', 'sim');
  await openJob(page, jobId);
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

test('a configuration write is held with a countdown, and a cancel ends it undelivered', async ({
  page,
}) => {
  // The browser's clock is an hour ahead of the server's: the countdown follows the server's.
  await page.clock.install({ time: Date.now() + 3_600_000 });
  await signedIn(page);
  const jobId = await createThroughPage(page, ONLINE_AGENT, 'writeSettings', 'sim');
  await openJob(page, jobId);
  const delivery = page.getByRole('definition').filter({ hasText: 'Held for' });
  const secondsLeft = async () => Number(/\d+/.exec(await delivery.innerText())?.[0]);
  await expect(delivery).toBeVisible();
  const first = await secondsLeft();
  expect(first).toBeGreaterThan(30);
  expect(first).toBeLessThanOrEqual(61);

  await passTime(page);
  await expect.poll(secondsLeft).toBeLessThanOrEqual(first - 9);
  await expect(stateOf(page)).toHaveText('received');

  await cancelButton(page).click();

  // `cancelled` at once, not `cancelRequested`: the agent, which is online, never had the job.
  await expect(stateOf(page)).toHaveText('cancelled');
  await expect(delivery).toHaveCount(0);
  await expect(cancelButton(page)).toHaveCount(0);
});

/** The states of a job that has ended. */
const ENDED_STATES = [
  'completed',
  'failed',
  'cancelled',
  'expired',
  'preconditionFailed',
  'needsOnSiteRecovery',
];

const approvalHeading = (page: Page) =>
  page.getByRole('heading', { name: 'Waiting for on-site approval' });
const approveButton = (page: Page) => page.getByRole('button', { name: 'Approve' });
const refuseButton = (page: Page) => page.getByRole('button', { name: 'Refuse' });

const actuatorChoice = (page: Page) => page.getByRole('radio', { name: 'Actuator test' });
/** The variant names of the documents the form offers. */
const offeredDocuments = async (page: Page) =>
  (await page.getByLabel('IR document').locator('option').allTextContents())
    .slice(1)
    .map((label) => label.split(' ')[0])
    .sort();

test('an operator without the role actuatorTester is not offered an actuator test', async ({
  page,
}) => {
  await page.goto('/');
  await signIn(page, WORKER_USERNAME, PASSWORD);
  await expect.poll(() => offeredDocuments(page)).toEqual(['sim', 'sim-wait']);
  await expect(actuatorChoice(page)).toHaveCount(0);
  await expect(page.getByRole('group', { name: 'Job kind' })).toHaveCount(0);
});

test('changing the job kind drops the chosen document, and nothing is sent without one', async ({
  page,
}) => {
  let creations = 0;
  page.on('request', (request) => {
    if (request.method() === 'POST' && new URL(request.url()).pathname === '/api/v1/jobs') {
      creations += 1;
    }
  });
  await signedIn(page);
  await fillForm(page);
  const document = page.getByLabel('IR document');
  await expect(document).not.toHaveValue('');

  await actuatorChoice(page).check();
  await expect.poll(() => offeredDocuments(page)).toEqual(['sim-actuator']);
  await expect(document).toHaveValue('');
  await createButton(page).click();
  await roundTrip(page);
  expect(creations).toBe(0);

  await page.getByRole('radio', { name: 'Acquisition' }).check();
  await expect.poll(() => offeredDocuments(page)).toEqual(['sim', 'sim-wait']);
});

test.describe('a job of the real agent', () => {
  /** The job the test created, to be ended should the test leave it running. */
  let jobId: string | undefined;

  // The one real agent runs one job at a time, so a job left waiting would hold up later tests.
  test.afterEach(async ({ page }) => {
    const id = jobId;
    if (id === undefined) return;
    await page.unrouteAll({ behavior: 'ignoreErrors' });
    const open = () =>
      page.evaluate(
        async ({ id, ended }) => {
          const answer = await fetch(`/api/v1/jobs/${id}`);
          const { state } = (await answer.json()) as { state: string };
          return !ended.includes(state);
        },
        { id, ended: ENDED_STATES },
      );
    if (!(await open())) return;
    await page.evaluate(async (id) => {
      await fetch(`/api/v1/jobs/${id}/cancel`, { method: 'POST' });
    }, id);
    await expect.poll(open, { timeout: 30_000 }).toBe(false);
  });

  test('is cancelled from its view, as cancelRequested until the agent reports', async ({
    page,
  }) => {
    // Above the waits below, so that a failure reports which wait it was.
    test.setTimeout(90_000);
    jobId = undefined;
    await signedIn(page);
    await fillForm(page, 'sim-wait');
    // Taken from the server's answer, so that the teardown can end the job even if a later step
    // fails.
    const creation = page.waitForResponse(
      (answer) =>
        answer.request().method() === 'POST' && new URL(answer.url()).pathname === '/api/v1/jobs',
    );
    await createButton(page).click();
    jobId = ((await (await creation).json()) as { jobId: string }).jobId;
    await expect(page).toHaveURL(new RegExp(`#job=${jobId}$`));
    await expect(stateOf(page), 'the agent runs the job').toHaveText('running', {
      timeout: 30_000,
    });

    // Reads are held back, so that the view shows the answer to the cancel however soon the agent
    // reports the job's end.
    const held: Route[] = [];
    let holding = true;
    await page.route(`**/api/v1/jobs/${jobId}`, async (route) => {
      if (holding && route.request().method() === 'GET') held.push(route);
      else await route.continue();
    });
    await cancelButton(page).click();

    await expect(stateOf(page)).toHaveText('cancelRequested');
    await expect(page.getByRole('button', { name: 'Cancel requested' })).toHaveAttribute(
      'aria-disabled',
      'true',
    );
    holding = false;
    for (const route of held) await route.continue();

    await expect(stateOf(page), 'the agent ends the job').toHaveText('cancelled', {
      timeout: 30_000,
    });
    await expect(cancelButton(page)).toHaveCount(0);
    await expect(page.getByRole('button', { name: 'Cancel requested' })).toHaveCount(0);
  });

  test('created as an actuator test in the form is one on the server', async ({ page }) => {
    jobId = undefined;
    await signedIn(page);
    await expect.poll(() => offeredDocuments(page)).toEqual(['sim', 'sim-wait']);
    await actuatorChoice(page).check();
    await expect.poll(() => offeredDocuments(page)).toEqual(['sim-actuator']);

    await fillForm(page, 'sim-actuator');
    const creation = page.waitForResponse(
      (answer) =>
        answer.request().method() === 'POST' && new URL(answer.url()).pathname === '/api/v1/jobs',
    );
    await createButton(page).click();
    jobId = ((await (await creation).json()) as { jobId: string }).jobId;

    const stored = await page.evaluate(
      async (id) => (await (await fetch(`/api/v1/jobs/${id}`)).json()) as unknown,
      jobId,
    );
    expect(stored).toMatchObject({
      kind: 'actuatorTest',
      confirmation: { level: 'onSiteApproval' },
    });
  });

  const DECIDED = [
    { button: approveButton, verb: 'approved', end: 'completed' },
    { button: refuseButton, verb: 'refused', end: 'cancelled' },
  ];

  for (const { button, verb, end } of DECIDED) {
    test(`that waits for on-site approval is ${verb} from its view and ends ${end}`, async ({
      page,
    }) => {
      // Above the waits below, so that a failure reports which wait it was.
      test.setTimeout(90_000);
      jobId = undefined;
      await signedIn(page);
      jobId = await createThroughPage(page, ONLINE_AGENT, 'actuatorTest', 'sim-actuator');
      await openJob(page, jobId);
      await expect(approvalHeading(page)).toBeVisible();

      // The agent's own answer, on the port the server's token answer names. It may come after
      // attempts that found the agent not yet waiting for the job.
      const taken = page.waitForResponse(
        (answer) =>
          answer.request().method() === 'POST' &&
          answer.url().endsWith(`/v1/jobs/${jobId}/on-site-decision`) &&
          answer.status() === 204,
        { timeout: 30_000 },
      );
      await button(page).click();
      expect(new URL((await taken).url()).hostname).toBe('127.0.0.1');

      await expect(stateOf(page), 'the server has the outcome').toHaveText(end, {
        timeout: 30_000,
      });
      await expect(approvalHeading(page)).toHaveCount(0);
      await expect(approveButton(page)).toHaveCount(0);
    });
  }
});

test('a job is read again and again, but not while the page is hidden', async ({ page }) => {
  await page.clock.install();
  await signedIn(page);
  await openWaitingJob(page);
  const reads = countJobReads(page);
  await expect.poll(reads).toBeGreaterThan(1);

  await setVisibility(page, 'hidden');
  await roundTrip(page);
  const before = reads();
  await passTime(page);
  expect(reads()).toBe(before);

  await setVisibility(page, 'visible');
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
  await roundTrip(page);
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
const FAKE_JOB_URL = `**/api/v1/jobs/${FAKE_JOB}`;

interface FakeState {
  state: string;
  failure?: { code: string };
  confirmation?: { level: string };
}

const fakeJob = ({ state, failure, confirmation }: FakeState) => ({
  jobId: FAKE_JOB,
  kind: 'acquire',
  state,
  failure,
  confirmation,
});

/** Answers every read of the fake job with what `current` then says. */
async function fakeReads(page: Page, current: () => FakeState): Promise<void> {
  await page.route(FAKE_JOB_URL, (route) => route.fulfill({ json: fakeJob(current()) }));
  await page.route(`${FAKE_JOB_URL}/comm-logs`, (route) =>
    route.fulfill({ json: { commLogs: [] } }),
  );
}

const openFakeJob = (page: Page) => page.goto(`/#job=${FAKE_JOB}`);

async function fakeCompletedJob(page: Page, result: unknown): Promise<void> {
  await fakeReads(page, () => ({ state: 'completed' }));
  await page.route(`${FAKE_JOB_URL}/result`, (route) => route.fulfill({ json: result }));
  await page.route(
    `${FAKE_JOB_URL}/result`,
    (route) =>
      route.fulfill({
        status: 404,
        json: { title: 'Result not available', code: 'RESULT_NOT_AVAILABLE' },
      }),
    { times: 1 },
  );
  await signedIn(page);
  await openFakeJob(page);
}

test('a job that a later report reopens is read on until it completes', async ({ page }) => {
  let current: FakeState = { state: 'needsOnSiteRecovery' };
  await fakeReads(page, () => current);
  await page.route(`${FAKE_JOB_URL}/result`, (route) =>
    route.fulfill({ json: { stack: [{ I64: 7 }], globals: [], locals: [] } }),
  );
  await signedIn(page);
  await openFakeJob(page);
  await expect(stateOf(page)).toHaveText('needsOnSiteRecovery');
  await expect(cancelButton(page)).toHaveCount(0);

  current = { state: 'running' };
  await expect(stateOf(page)).toHaveText('running');
  current = { state: 'completed' };
  await expect(stateOf(page)).toHaveText('completed');
  await expect(page.getByRole('table', { name: 'Final values' })).toContainText('stack 0');
});

const ENDS: [string, FakeState, boolean][] = [
  ['a completed job', { state: 'completed' }, false],
  ['a cancelled job', { state: 'cancelled' }, false],
  [
    'a job the agent no longer held',
    { state: 'needsOnSiteRecovery', failure: { code: 'notHeldByAgent' } },
    false,
  ],
  ['a job the agent reported as expired', { state: 'expired', failure: { code: 'other' } }, false],
  ['a job expired at its start deadline', { state: 'expired' }, true],
  [
    'a job the agent left needing recovery',
    { state: 'needsOnSiteRecovery', failure: { code: 'other' } },
    true,
  ],
];

for (const [name, end, readOn] of ENDS) {
  test(`${name} is ${readOn ? 'read on' : 'not read again'}`, async ({ page }) => {
    await page.clock.install();
    await fakeReads(page, () => end);
    await page.route(`${FAKE_JOB_URL}/result`, (route) => route.fulfill({ json: {} }));
    await signedIn(page);
    const reads = countJobReads(page);
    await openFakeJob(page);
    await expect(stateOf(page)).toHaveText(end.state);

    await passTime(page);

    if (readOn) expect(reads()).toBeGreaterThan(1);
    else expect(reads()).toBe(1);
  });
}

test('a job view whose session has ended shows the login and reads no more', async ({ page }) => {
  await page.clock.install();
  await fakeReads(page, () => ({ state: 'running' }));
  await signedIn(page);
  const reads = countJobReads(page);
  await openFakeJob(page);
  await expect(stateOf(page)).toHaveText('running');

  await page.route(FAKE_JOB_URL, (route) => route.fulfill({ status: 401 }));
  await page.clock.runFor(2_500);
  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
  await roundTrip(page);
  const stopped = reads();
  await passTime(page);
  expect(reads()).toBe(stopped);
});

test('signing out forgets the job in the address', async ({ page }) => {
  await fakeReads(page, () => ({ state: 'cancelled' }));
  await signedIn(page);
  await openFakeJob(page);
  await expect(stateOf(page)).toHaveText('cancelled');

  await page.getByRole('button', { name: 'Sign out' }).click();

  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
  expect(new URL(page.url()).hash).toBe('');
});

test('a cancel that comes after the job ended says so', async ({ page }) => {
  await fakeReads(page, () => ({ state: 'running' }));
  await page.route(`${FAKE_JOB_URL}/cancel`, (route) =>
    route.fulfill({
      status: 409,
      contentType: 'application/problem+json',
      body: JSON.stringify({ title: 'The job has ended', status: 409, code: 'JOB_FINISHED' }),
    }),
  );
  await signedIn(page);
  await openFakeJob(page);

  await cancelButton(page).click();

  await expect(page.getByRole('alert').filter({ hasText: 'cancel' })).toHaveText(
    'The job has already ended, so it cannot be cancelled.',
  );
});

test('an address that names no job sends no request and says so', async ({ page }) => {
  await signedIn(page);
  const sent: string[] = [];
  page.on('request', (request) => {
    if (request.url().includes('/api/v1/jobs')) sent.push(request.url());
  });

  await page.evaluate(() => {
    location.hash = 'job=../x';
  });

  await expect(page.getByRole('alert').filter({ hasText: 'job' })).toHaveText(
    'This address names no job.',
  );
  await roundTrip(page);
  expect(sent).toEqual([]);
});

test('a page shown again after 15 minutes hidden waits for Resume', async ({ page }) => {
  await page.clock.install();
  await fakeReads(page, () => ({ state: 'running' }));
  await signedIn(page);
  const reads = countJobReads(page);
  await openFakeJob(page);
  await expect(stateOf(page)).toHaveText('running');
  await setVisibility(page, 'hidden');
  await roundTrip(page);
  const before = reads();

  await page.clock.fastForward('16:00');
  await setVisibility(page, 'visible');

  await expect(resumeButton(page)).toBeVisible();
  await passTime(page);
  expect(reads()).toBe(before);
});

test('only the first values are shown, and the download holds the whole result', async ({
  page,
}) => {
  await page.addInitScript(() => {
    document.addEventListener('securitypolicyviolation', (event) => {
      document.documentElement.dataset.violation = event.violatedDirective;
    });
  });
  const result = {
    stack: Array.from({ length: 205 }, (_, index) => ({ I64: index })),
    globals: [],
    locals: [],
  };
  await fakeCompletedJob(page, result);
  const values = page.getByRole('table', { name: 'Final values' });
  await expect(values.getByRole('row')).toHaveCount(201);
  await expect(page.getByText('5 more values; download the result for all.')).toBeVisible();

  const [download] = await Promise.all([
    page.waitForEvent('download'),
    page.getByRole('button', { name: 'Download the result' }).click(),
  ]);

  expect(download.suggestedFilename()).toBe('result.json');
  expect(await text(await download.createReadStream())).toBe(JSON.stringify(result));
  await expect(page.locator('html')).not.toHaveAttribute('data-violation', /.*/);
});

test('a download that fails says why, and one without a session shows the login', async ({
  page,
}) => {
  await fakeCompletedJob(page, {});
  const button = page.getByRole('button', { name: 'Download the result' });
  await expect(button).toBeVisible();

  await page.route(`${FAKE_JOB_URL}/result`, (route) => route.fulfill({ status: 500 }));
  await button.click();
  await expect(page.getByRole('alert').filter({ hasText: 'Downloading' })).toHaveText(
    'Downloading the result failed (HTTP status 500).',
  );

  await page.route(`${FAKE_JOB_URL}/result`, (route) => route.fulfill({ status: 401 }));
  await button.click();
  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
});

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

const resendButton = (page: Page) =>
  page.getByRole('button', { name: 'Send the same request again' });
const creationAlert = (page: Page) => page.locator('ngr-job-form').getByRole('alert').last();

/** A creation as the page sent it. */
interface Sent {
  key: string | undefined;
  body: string | null;
}

/** Answers creations with what `answer` says, or drops the connection where it says nothing. */
async function fakeCreations(
  page: Page,
  answer: (sent: Sent) => { status: number; json: unknown } | undefined,
): Promise<Sent[]> {
  const all: Sent[] = [];
  await page.route('**/api/v1/jobs', async (route) => {
    const request = route.request();
    const sent = { key: request.headers()['idempotency-key'], body: request.postData() };
    all.push(sent);
    const response = answer(sent);
    await (response ? route.fulfill(response) : route.abort());
  });
  return all;
}

test('after a lost answer every request goes under the same key until the job is found', async ({
  page,
}) => {
  let answering = false;
  let first: Sent | undefined;
  const sent = await fakeCreations(page, (request) => {
    first ??= request;
    if (!answering) return undefined;
    return request.body === first.body
      ? { status: 202, json: fakeJob({ state: 'received' }) }
      : { status: 422, json: { title: 'The idempotency key belongs to another request' } };
  });
  await fakeReads(page, () => ({ state: 'received' }));
  await signedIn(page);
  await fillForm(page);
  await expect(resendButton(page)).toHaveCount(0);

  await createButton(page).click();
  await expect(creationAlert(page)).toHaveText(
    'Creating the job failed: the server could not be reached.',
  );
  await expect(page.locator('ngr-job-form')).toContainText('a job may already have been created');
  await page.getByLabel('VIN (optional)').fill(ecuVin());
  await createButton(page).click();
  await expect.poll(() => sent.length).toBe(2);

  answering = true;
  await createButton(page).click();
  await expect(creationAlert(page)).toContainText('Send the same request again to find that job.');
  await resendButton(page).click();

  await expect(page).toHaveURL(new RegExp(`#job=${FAKE_JOB}$`));
  expect(sent.map(({ key }) => key)).toEqual(Array(4).fill(sent[0]?.key));
  expect(sent[3]?.body).toBe(sent[0]?.body);
  expect(sent[1]?.body).not.toBe(sent[0]?.body);
});

test('a definitive refusal of the request sent again frees its key', async ({ page }) => {
  const answers = [
    { status: 503, json: {} },
    { status: 409, json: { title: 'Vehicle locked', code: 'VEHICLE_LOCKED' } },
  ];
  const sent = await fakeCreations(page, () => answers.shift());
  await signedIn(page);
  await fillForm(page);
  await createButton(page).click();
  await resendButton(page).click();

  await expect(creationAlert(page)).toContainText('VEHICLE_LOCKED');
  await expect(resendButton(page)).toHaveCount(0);
  await createButton(page).click();
  await expect.poll(() => sent.length).toBe(3);
  expect(sent[1]?.key).toBe(sent[0]?.key);
  expect(sent[2]?.key).not.toBe(sent[0]?.key);
});

test('an agent that went offline is no longer chosen after a refresh', async ({ page }) => {
  let online = true;
  await page.route('**/api/v1/agents', (route) =>
    route.fulfill({
      json: [
        {
          agentId: FAKE_JOB,
          displayName: ONLINE_AGENT,
          online,
          mode: 'user',
          allowRemote: false,
          preset: 'personal',
        },
      ],
    }),
  );
  await signedIn(page);
  const agent = page.getByLabel('Agent', { exact: true });
  await agent.selectOption({ label: ONLINE_AGENT });

  online = false;
  await page.getByRole('button', { name: 'Refresh' }).click();

  await expect(agent.locator('option', { hasText: 'offline' })).toBeDisabled();
  await expect(agent).toHaveValue('');
});

/** The port the faked token answers give; nothing needs to listen on it. */
const FAKE_PORT = 18098;

interface Sends {
  /** The decision of each token asked of the server, in order. */
  asked: string[];
  /** The token of each request to the agent, in order. */
  sent: string[];
}

/**
 * Shows the view of a job that waits for on-site approval, both the server's token route and the
 * agent's listener faked: the n-th token says its decision and n, and `listener` answers each
 * request to the agent, undefined for none and `'never'` to leave it unanswered.
 */
async function openFakeApproval(
  page: Page,
  current: () => FakeState,
  listener: (token: string) => { status: number; code?: string } | 'never' | undefined,
): Promise<Sends> {
  const sends: Sends = { asked: [], sent: [] };
  await page.route(FAKE_JOB_URL, (route) =>
    route.fulfill({
      json: { ...fakeJob(current()), confirmation: { level: 'onSiteApproval' } },
    }),
  );
  await page.route(`${FAKE_JOB_URL}/on-site-approval-token`, async (route) => {
    const { decision } = route.request().postDataJSON() as { decision: string };
    sends.asked.push(decision);
    await route.fulfill({
      json: {
        token: `${decision}-${sends.asked.length}`,
        expiresAt: '2030-01-01T00:00:00Z',
        approvalPort: FAKE_PORT,
      },
    });
  });
  await page.route(
    `http://127.0.0.1:${FAKE_PORT}/v1/jobs/${FAKE_JOB}/on-site-decision`,
    async (route) => {
      const { token } = route.request().postDataJSON() as { token: string };
      sends.sent.push(token);
      const answer = listener(token);
      if (answer === 'never') return;
      if (answer === undefined) {
        await route.abort('connectionrefused');
        return;
      }
      const headers = { 'Access-Control-Allow-Origin': new URL(page.url()).origin };
      await route.fulfill(
        answer.status === 204
          ? { status: 204, headers }
          : {
              status: answer.status,
              headers,
              contentType: 'application/problem+json',
              body: JSON.stringify({ title: 'Not taken', code: answer.code }),
            },
      );
    },
  );
  await signedIn(page);
  await openFakeJob(page);
  await expect(approvalHeading(page)).toBeVisible();
  return sends;
}

const approvalStatus = (page: Page) => page.locator('ngr-on-site-approval').getByRole('status');
const approvalAlert = (page: Page) => page.locator('ngr-on-site-approval').getByRole('alert');
const EARLIER_MAY_STAND = 'an earlier decision may already stand';

test('a decision is sent again until the agent takes it, with a new token for an expired one', async ({
  page,
}) => {
  const answers = [
    undefined,
    { status: 409, code: 'NOT_WAITING' },
    { status: 403, code: 'TOKEN_EXPIRED' },
    { status: 204 },
  ];
  await page.clock.install();
  const sends = await openFakeApproval(
    page,
    () => ({ state: 'ready' }),
    () => answers.shift(),
  );

  await approveButton(page).click();
  await expect(approvalStatus(page)).toContainText('not accepting it yet');
  await passTime(page);

  await expect(approvalStatus(page)).toHaveText(
    'Approval sent. Waiting for the server to confirm it.',
  );
  expect(sends.asked).toEqual(['approve', 'approve']);
  expect(sends.sent).toEqual(['approve-1', 'approve-1', 'approve-1', 'approve-2']);
  // The job's state is the server's, whatever the agent's listener answered.
  await expect(stateOf(page)).toHaveText('ready');
});

test('a changed choice gets a token of its own, and a job that no longer waits gets none', async ({
  page,
}) => {
  let state = 'received';
  await page.clock.install();
  const sends = await openFakeApproval(
    page,
    () => ({ state }),
    () => undefined,
  );
  await approveButton(page).click();
  await expect.poll(() => sends.sent).toContain('approve-1');

  await refuseButton(page).click();
  await passTime(page);
  expect(sends.asked).toEqual(['approve', 'refuse']);
  expect(sends.sent.at(-1)).toBe('refuse-2');

  state = 'running';
  await passTime(page);
  await expect(approvalHeading(page)).toHaveCount(0);
  const stopped = sends.sent.length;
  await passTime(page);
  expect(sends.sent).toHaveLength(stopped);
});

test('a token the agent refuses is not sent again, and the reason is shown', async ({ page }) => {
  await page.clock.install();
  const sends = await openFakeApproval(
    page,
    () => ({ state: 'ready' }),
    () => ({ status: 403, code: 'TOKEN_REFUSED' }),
  );

  await refuseButton(page).click();

  await expect(page.locator('ngr-on-site-approval').getByRole('alert')).toHaveText(
    'Sending it to the agent failed: Not taken (HTTP status 403, TOKEN_REFUSED).',
  );
  await passTime(page);
  expect(sends.sent).toEqual(['refuse-1']);
});

test('a server that gives no token says why, and nothing goes to the agent', async ({ page }) => {
  const sends = await openFakeApproval(
    page,
    () => ({ state: 'ready' }),
    () => undefined,
  );
  await page.route(`${FAKE_JOB_URL}/on-site-approval-token`, (route) =>
    route.fulfill({
      status: 403,
      contentType: 'application/problem+json',
      body: JSON.stringify({ title: 'Not permitted to approve this job', status: 403 }),
    }),
  );

  await approveButton(page).click();

  await expect(page.locator('ngr-on-site-approval').getByRole('alert')).toHaveText(
    'Asking the server for approval failed: Not permitted to approve this job (HTTP status 403).',
  );
  expect(sends.sent).toEqual([]);
});

test('sending stops after 15 minutes without input until a choice is made again', async ({
  page,
}) => {
  await page.clock.install();
  const sends = await openFakeApproval(
    page,
    () => ({ state: 'ready' }),
    () => undefined,
  );
  await approveButton(page).click();
  await expect.poll(() => sends.sent.length).toBeGreaterThan(0);

  const reads = countJobReads(page);
  await page.clock.fastForward('16:00');
  await expect(approvalStatus(page)).toHaveText(
    'Sending stopped after 15 minutes without input. Choose again.',
  );
  await expect(resumeButton(page)).toBeVisible();
  await roundTrip(page);
  const stopped = sends.sent.length;
  const readBefore = reads();
  await passTime(page);
  expect(sends.sent).toHaveLength(stopped);
  expect(reads()).toBe(readBefore);

  await approveButton(page).click();
  await expect.poll(() => sends.sent.length).toBeGreaterThan(stopped);
  expect(sends.asked).toEqual(['approve', 'approve']);
  // The server's outcome is read again too.
  await expect.poll(reads).toBeGreaterThan(readBefore);
  await expect(resumeButton(page)).toHaveCount(0);
});

test('a new token refused as expired at once ends the attempts and names the clock', async ({
  page,
}) => {
  const first = [undefined];
  await page.clock.install();
  const sends = await openFakeApproval(
    page,
    () => ({ state: 'ready' }),
    () => (first.length > 0 ? first.shift() : { status: 403, code: 'TOKEN_EXPIRED' }),
  );

  await approveButton(page).click();
  await expect.poll(() => sends.sent.length).toBe(1);
  await passTime(page);

  await expect(approvalAlert(page)).toContainText('this device’s clock may be wrong');
  expect(sends.asked).toEqual(['approve', 'approve']);
  expect(sends.sent).toEqual(['approve-1', 'approve-1', 'approve-2']);
});

test('a request the agent leaves unanswered is given up after 10 seconds and sent again', async ({
  page,
}) => {
  await page.clock.install();
  const sends = await openFakeApproval(
    page,
    () => ({ state: 'ready' }),
    () => 'never',
  );
  await approveButton(page).click();
  await expect.poll(() => sends.sent.length).toBe(1);

  await page.clock.runFor(8_000);
  await roundTrip(page);
  expect(sends.sent).toHaveLength(1);
  await page.clock.runFor(2_500);
  await expect(approvalStatus(page)).toContainText('not accepting it yet');
  await page.clock.runFor(2_500);
  await expect.poll(() => sends.sent).toEqual(['approve-1', 'approve-1']);
});

test('a hidden page ends the request on its way and sends nothing until shown', async ({
  page,
}) => {
  let answer: 'never' | { status: number; code: string } = 'never';
  await page.clock.install();
  const sends = await openFakeApproval(
    page,
    () => ({ state: 'ready' }),
    () => answer,
  );
  const ended: string[] = [];
  page.on('requestfailed', (request) => {
    if (request.url().endsWith('/on-site-decision')) ended.push(request.method());
  });
  await approveButton(page).click();
  await expect.poll(() => sends.sent.length).toBe(1);

  await setVisibility(page, 'hidden');
  await expect.poll(() => ended).toEqual(['POST']);
  await passTime(page);
  expect(sends.sent).toHaveLength(1);

  // The agent may have taken what the page stopped waiting for.
  answer = { status: 409, code: 'NOT_WAITING' };
  await setVisibility(page, 'visible');
  await expect.poll(() => sends.sent).toEqual(['approve-1', 'approve-1']);
  await expect(approvalStatus(page)).toContainText(EARLIER_MAY_STAND);
});

const MAY_BE_TAKEN = [
  { first: 'taken', listener: { status: 204 } },
  { first: 'still on its way', listener: 'never' as const },
];

for (const { first, listener } of MAY_BE_TAKEN) {
  test(`a choice changed after one ${first} says that the earlier may stand`, async ({ page }) => {
    const answers = [listener];
    const sends = await openFakeApproval(
      page,
      () => ({ state: 'ready' }),
      () => answers.shift() ?? { status: 409, code: 'NOT_WAITING' },
    );
    await approveButton(page).click();
    await expect.poll(() => sends.sent.length).toBe(1);
    if (first === 'taken') await expect(approvalStatus(page)).toContainText('Approval sent');

    await refuseButton(page).click();

    await expect(approvalStatus(page)).toContainText(EARLIER_MAY_STAND);
    expect(sends.sent[1]).toBe('refuse-2');
  });
}

for (const [status, code] of [
  [503, 'UNAVAILABLE'],
  [500, 'INTERNAL'],
] as const) {
  test(`an agent that answers ${status} ends the attempts, and the reason is shown`, async ({
    page,
  }) => {
    await page.clock.install();
    const sends = await openFakeApproval(
      page,
      () => ({ state: 'ready' }),
      () => ({ status, code }),
    );

    await approveButton(page).click();

    await expect(approvalAlert(page)).toHaveText(
      `Sending it to the agent failed: Not taken (HTTP status ${status}, ${code}).`,
    );
    await passTime(page);
    expect(sends.sent).toEqual(['approve-1']);
  });
}

test('a token answer without a port is a failure, and nothing goes to the agent', async ({
  page,
}) => {
  await page.clock.install();
  const sends = await openFakeApproval(
    page,
    () => ({ state: 'ready' }),
    () => undefined,
  );
  let asked = 0;
  await page.route(`${FAKE_JOB_URL}/on-site-approval-token`, async (route) => {
    asked += 1;
    await route.fulfill({ json: { token: 'approve', expiresAt: '2030-01-01T00:00:00Z' } });
  });

  await approveButton(page).click();

  await expect(approvalAlert(page)).toHaveText(
    'Asking the server for approval failed (HTTP status 200).',
  );
  await passTime(page);
  expect(asked).toBe(1);
  expect(sends.sent).toEqual([]);
});

test('a token the server does not answer for within 10 seconds is a failure', async ({ page }) => {
  await page.clock.install();
  const sends = await openFakeApproval(
    page,
    () => ({ state: 'ready' }),
    () => undefined,
  );
  let asked = 0;
  await page.route(`${FAKE_JOB_URL}/on-site-approval-token`, () => {
    asked += 1;
  });
  await approveButton(page).click();
  await expect.poll(() => asked).toBe(1);

  await page.clock.runFor(10_500);

  await expect(approvalAlert(page)).toHaveText(
    'Asking the server for approval failed: the server could not be reached.',
  );
  await passTime(page);
  expect(asked).toBe(1);
  expect(sends.sent).toEqual([]);
});

const NOT_ASKED: [string, FakeState][] = [
  [
    'a job with a cancel asked for',
    { state: 'cancelRequested', confirmation: { level: 'onSiteApproval' } },
  ],
  ['a job of another level', { state: 'ready', confirmation: { level: 'gracePeriod' } }],
];

for (const [name, fake] of NOT_ASKED) {
  test(`${name} offers no approval`, async ({ page }) => {
    await fakeReads(page, () => fake);
    await signedIn(page);
    await openFakeJob(page);
    await expect(stateOf(page)).toHaveText(fake.state);

    await expect(approvalHeading(page)).toHaveCount(0);
    await expect(approveButton(page)).toHaveCount(0);
    await expect(refuseButton(page)).toHaveCount(0);
  });
}
