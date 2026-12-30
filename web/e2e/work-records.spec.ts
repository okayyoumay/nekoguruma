import { readFile } from 'node:fs/promises';

import { expect, test, type Locator, type Page, type Route } from '@playwright/test';

import { newRecordId } from '../src/api.ts';
import {
  createThroughPage,
  ONLINE_AGENT,
  openJob,
  passTime,
  roundTrip,
  setVisibility,
  signedIn,
  stateOf,
} from './jobs.ts';
import { watchProblems } from './problems.ts';

/** Sends a request with a JSON body through the page's own `fetch`, and answers the reply. */
const call = (page: Page, method: string, path: string, body?: unknown) =>
  page.evaluate(
    async ({ method, path, body }) => {
      const answer = await fetch(path, {
        method,
        headers: { 'Content-Type': 'application/json' },
        ...(body === undefined ? {} : { body: JSON.stringify(body) }),
      });
      return { status: answer.status, json: (await answer.json()) as Record<string, unknown> };
    },
    { method, path, body },
  );

const TEMPLATE = {
  schemaVersion: 1,
  id: 'e2e.work-record',
  items: [
    {
      id: 'batteryVoltage',
      type: 'number',
      required: true,
      criteria: { min: 0, max: 20, pass: { min: 12 } },
    },
    { id: 'dtcCleared', type: 'boolean', required: true },
    { id: 'verdict', type: 'choice', choices: [{ value: 'ok' }, { value: 'ng' }] },
    { id: 'note', type: 'text' },
    { id: 'photo', type: 'attachment' },
  ],
};

const templateChoice = (page: Page) => page.getByLabel('Record template');
const createButton = (page: Page) => page.getByRole('button', { name: 'Create work record' });

/**
 * Stores `TEMPLATE`, which the UI does not do, creates a job of the real agent and, once it has a
 * dataset, makes a work record of it in the job's view. Answers the IDs of the job and the record.
 */
async function completedJobWithRecord(page: Page): Promise<{ jobId: string; recordId: string }> {
  const stored = await call(page, 'POST', '/api/v1/record-templates', TEMPLATE);
  expect([200, 201]).toContain(stored.status);
  const jobId = await createThroughPage(page, ONLINE_AGENT, 'acquire', 'sim');
  await openJob(page, jobId);
  await expect(stateOf(page), 'the job completes').toHaveText('completed', { timeout: 30_000 });
  // The dataset is made after the job has ended, so the records are read until it is there.
  await expect(async () => {
    await page.getByRole('button', { name: /^(Show|Reload) work records$/ }).click();
    await expect(templateChoice(page)).toBeVisible({ timeout: 2_000 });
  }).toPass({ timeout: 30_000 });
  await templateChoice(page).selectOption({
    label: `${TEMPLATE.id}, version ${String(stored.json.version)}`,
  });
  const created = page.waitForResponse(
    (response) => response.request().method() === 'POST' && response.url().endsWith('/records'),
  );
  await createButton(page).click();
  const answer = await created;
  expect(answer.status()).toBe(201);
  await expect(page.getByRole('status').filter({ hasText: 'Work record created.' })).toBeVisible();
  const { recordId } = (await answer.json()) as { recordId: string };
  return { jobId, recordId };
}

const itemOf = (page: Page, id: string) =>
  page.locator('ngr-record-item').filter({ has: page.getByRole('heading', { name: id }) });
const stored = (item: Locator) => item.locator('.stored');
const showButton = (page: Page) => page.getByRole('button', { name: 'Show work records' });

async function save(item: Locator, reason: string): Promise<void> {
  await item.getByLabel('Reason').fill(reason);
  await item.getByRole('button', { name: 'Save' }).click();
}

test("a completed job's work record is shown and edited with a reason", async ({ page }) => {
  // Above the waits of `completedJobWithRecord`, so that a failure reports which wait it was.
  test.setTimeout(90_000);
  await signedIn(page);
  const { recordId } = await completedJobWithRecord(page);
  await expect(page.getByRole('heading', { name: `${TEMPLATE.id}, version 1` })).toBeVisible();
  await expect(page.getByText('The dataset has no work record.')).toHaveCount(0);

  const voltage = itemOf(page, 'batteryVoltage');
  const completeness = page.locator('ngr-work-records .completeness');
  await expect(completeness).toHaveText(
    'Incomplete. Required items without a value: batteryVoltage, dtcCleared.',
  );
  await expect(voltage.getByRole('heading')).toHaveText('batteryVoltage (required)');
  await expect(voltage.locator('.verdict')).toHaveText('None');
  await expect(stored(voltage)).toHaveText('Not set');
  await expect(itemOf(page, 'photo')).toContainText('not edited by hand');
  await expect(itemOf(page, 'photo').getByRole('button')).toHaveCount(0);

  // Without a reason, or with one of spaces only, nothing is sent.
  const writes: string[] = [];
  page.on('request', (request) => {
    if (request.method() === 'PUT') writes.push(request.url());
  });
  await voltage.getByLabel('New value').fill('11');
  await expect(voltage.locator('.hint')).toHaveText('Verdict of what is typed: NG');
  await voltage.getByLabel('New value').fill('12.6');
  await expect(voltage.locator('.hint')).toHaveText('Verdict of what is typed: OK');
  await voltage.getByRole('button', { name: 'Save' }).click();
  await save(voltage, '   ');
  await expect(voltage.getByLabel('Reason')).toBeFocused();
  expect(writes).toEqual([]);

  await save(voltage, 'Measured at the terminals');
  await expect(voltage.getByRole('status')).toHaveText('Saved.');
  await expect(stored(voltage)).toHaveText('12.6');
  await expect(voltage.getByLabel('Reason')).toHaveValue('');
  await expect(voltage.locator('.verdict')).toHaveText('OK');
  await expect(voltage.locator('.hint')).toHaveText('');

  // A value that fails the pass is stored, and the record says which item failed.
  await voltage.getByLabel('New value').fill('11.5');
  await save(voltage, 'Below the pass');
  await expect(voltage.locator('.verdict')).toHaveText('NG');
  await expect(page.locator('ngr-work-records .failed')).toHaveText(
    'Items with the verdict NG: batteryVoltage.',
  );
  await voltage.getByLabel('New value').fill('12.6');
  await save(voltage, 'Measured again');
  await expect(voltage.locator('.verdict')).toHaveText('OK');
  await expect(page.locator('ngr-work-records .failed')).toHaveCount(0);

  await voltage.getByLabel('New value').fill('25');
  await save(voltage, 'A value out of range');
  await expect(voltage.getByRole('alert')).toHaveText(
    'The item does not take this value. (INVALID_ITEM_VALUE)',
  );
  await expect(voltage.getByLabel('New value')).toHaveAttribute('aria-invalid', 'true');
  await expect(stored(voltage)).toHaveText('12.6');

  for (const [id, choose, expected] of [
    ['dtcCleared', 'Yes', 'Yes'],
    ['verdict', 'ng', 'ng'],
  ] as const) {
    const item = itemOf(page, id);
    await item.getByLabel('New value').selectOption({ label: choose });
    await save(item, 'Checked');
    await expect(stored(item)).toHaveText(expected);
  }
  await expect(completeness).toHaveText('Complete: every required item has a value.');

  await page.reload();
  await showButton(page).click();
  await expect(stored(itemOf(page, 'batteryVoltage'))).toHaveText('12.6');
  await expect(itemOf(page, 'batteryVoltage').getByLabel('New value')).toHaveValue('12.6');
  await expect(itemOf(page, 'verdict').getByLabel('New value')).toHaveValue('1');

  const history = await call(page, 'GET', `/api/v1/records/${recordId}/history`);
  expect(history.json.history).toContainEqual(
    expect.objectContaining({
      itemId: 'batteryVoltage',
      newValue: 12.6,
      reason: 'Measured at the terminals',
    }),
  );
});

test('a write against a value someone else changed is refused, then sent again', async ({
  page,
}) => {
  test.setTimeout(90_000);
  await signedIn(page);
  const { recordId } = await completedJobWithRecord(page);
  const note = itemOf(page, 'note');
  await note.getByLabel('New value').fill('mine');
  const other = await call(page, 'PUT', `/api/v1/records/${recordId}/items/note`, {
    baseVersion: 0,
    value: 'theirs',
  });
  expect(other.status).toBe(200);

  await save(note, 'First attempt');

  await expect(note.getByRole('alert')).toContainText('STALE_ITEM_VERSION');
  await expect(stored(note)).toHaveText('theirs');
  await expect(note.getByLabel('New value')).toHaveValue('mine');

  await note.getByRole('button', { name: 'Save' }).click();

  await expect(note.getByRole('status')).toHaveText('Saved.');
  await expect(stored(note)).toHaveText('mine');
});

test('the header follows a save and a refused one without the change feed', async ({ page }) => {
  test.setTimeout(90_000);
  await signedIn(page);
  const { recordId } = await completedJobWithRecord(page);
  const voltage = itemOf(page, 'batteryVoltage');
  const completeness = page.locator('ngr-work-records .completeness');
  const failed = page.locator('ngr-work-records .failed');
  // From here the feed names no change, so that only the items' own writes can move the header.
  await page.route('**/api/v1/changes*', (route) => {
    const after = new URL(route.request().url()).searchParams.get('after');
    return route.fulfill({ json: { changes: [], nextCursor: after ?? 'head' } });
  });

  await voltage.getByLabel('New value').fill('12.6');
  await save(voltage, 'Measured');

  await expect(completeness).toHaveText(
    'Incomplete. Required items without a value: dtcCleared.',
  );

  const other = await call(page, 'PUT', `/api/v1/records/${recordId}/items/batteryVoltage`, {
    baseVersion: 1,
    value: 11,
    reason: 'Another session',
  });
  expect(other.status).toBe(200);
  await expect(failed).toHaveCount(0);
  await voltage.getByLabel('New value').fill('13');
  await save(voltage, 'Against the old value');

  await expect(voltage.getByRole('alert')).toContainText('STALE_ITEM_VERSION');
  await expect(failed).toHaveText('Items with the verdict NG: batteryVoltage.');
});

// The answers below are faked in the browser: the real server does not give them on demand.
const FAKE_JOB = '01900000-0000-7000-8000-000000000001';
const FAKE_DATASET = '01900000-0000-7000-8000-000000000002';
const FAKE_RECORD = '01900000-0000-7000-8000-000000000003';

const fakeItem = (itemId: string, value: unknown, version: number, origin = 'manual') => ({
  itemId,
  value,
  version,
  verdict: null,
  origin,
});

/** What the server says of a record with nothing required and nothing failed. */
const JUDGED = { complete: true, missingRequired: [], failed: [] };

const problem = (status: number, title: string, code?: string) => ({
  status,
  contentType: 'application/problem+json',
  body: JSON.stringify({ title, status, ...(code === undefined ? {} : { code }) }),
});

/** Answers the reads of a completed job with the members `job` beside its ID. */
async function fakeCompletedJob(page: Page, job: Record<string, unknown>): Promise<void> {
  const path = `**/api/v1/jobs/${FAKE_JOB}`;
  await page.route(path, (route) =>
    route.fulfill({ json: { jobId: FAKE_JOB, kind: 'acquire', state: 'completed', ...job } }),
  );
  await page.route(`${path}/result`, (route) => route.fulfill({ json: {} }));
  await page.route(`${path}/comm-logs`, (route) => route.fulfill({ json: { commLogs: [] } }));
}

/** Answers the read of the stored templates with `templates`. */
const fakeTemplates = (page: Page, templates: object[]) =>
  page.route('**/api/v1/record-templates', (route) => route.fulfill({ json: { templates } }));

/** Signs in and opens the view of the fake job. */
async function openFakeJob(page: Page): Promise<void> {
  await signedIn(page);
  await openJob(page, FAKE_JOB);
  await expect(stateOf(page)).toHaveText('completed');
}

/** A completed job with one work record of the template items `definitions`, holding `items`. */
async function fakeRecord(page: Page, definitions: object[], items: object[] = []) {
  const summary = { recordId: FAKE_RECORD, templateId: 'fake', templateVersion: 1 };
  await fakeCompletedJob(page, { datasetId: FAKE_DATASET });
  await fakeTemplates(page, [{ id: 'fake', version: 1 }]);
  await page.route(`**/api/v1/datasets/${FAKE_DATASET}/records`, (route) =>
    route.fulfill({ json: { records: [summary] } }),
  );
  await page.route(`**/api/v1/records/${FAKE_RECORD}`, (route) =>
    route.fulfill({ json: { ...summary, ...JUDGED, items } }),
  );
  await page.route('**/api/v1/record-templates/fake/versions/1', (route) =>
    route.fulfill({ json: { id: 'fake', items: definitions } }),
  );
}

async function openFakeRecord(page: Page): Promise<void> {
  await openFakeJob(page);
  await showButton(page).click();
  await expect(page.getByRole('heading', { name: 'fake, version 1' })).toBeVisible();
}

/** Answers every write of the item `id` with `answer`. */
const fakeWrites = (page: Page, id: string, answer: Parameters<Route['fulfill']>[0]) =>
  page.route(`**/api/v1/records/${FAKE_RECORD}/items/${id}`, (route) => route.fulfill(answer));

const NOTE = { id: 'note', type: 'text' };
const COUNT = { id: 'count', type: 'number' };

test('a view with work records loads with no CSP violation and no console error', async ({
  page,
}) => {
  const problems = await watchProblems(page);
  await fakeRecord(
    page,
    TEMPLATE.items,
    [fakeItem('batteryVoltage', 12.6, 1), fakeItem('note', 'fine', 1)],
  );

  await openFakeRecord(page);

  await expect(itemOf(page, 'photo')).toContainText('not edited by hand');
  expect(problems).toEqual([]);
});

test('a choice and a boolean show the verdict of what is selected', async ({ page }) => {
  await fakeRecord(page, [
    {
      id: 'result',
      type: 'choice',
      choices: [{ value: 'ok' }, { value: 'ng' }],
      criteria: { pass: { equals: 'ok' } },
    },
    { id: 'cleared', type: 'boolean', criteria: { pass: { equals: false } } },
  ]);
  await openFakeRecord(page);

  for (const [id, passing, failing] of [
    ['result', 'ok', 'ng'],
    ['cleared', 'No', 'Yes'],
  ] as const) {
    const item = itemOf(page, id);
    const value = item.getByLabel('New value');
    const hint = item.locator('.hint');
    await value.selectOption({ label: passing });
    await expect(hint).toHaveText('Verdict of what is typed: OK');
    await value.selectOption({ label: failing });
    await expect(hint).toHaveText('Verdict of what is typed: NG');
    await value.selectOption({ label: 'Not set' });
    await expect(hint).toHaveText('');
  }
});

for (const [name, job, message] of [
  [
    'whose dataset was removed',
    { datasetRemovedAt: '2026-12-01T00:00:00Z' },
    'The dataset and its work records were removed when their retention ended.',
  ],
  ['whose result made no dataset', { datasetError: 'malformed' }, 'The job has no dataset (malformed).'],
  ['that has no dataset yet', {}, 'The job has no dataset yet.'],
] as const) {
  test(`a job ${name} says so instead of work records`, async ({ page }) => {
    await fakeCompletedJob(page, job);
    await openFakeJob(page);

    await showButton(page).click();

    await expect(page.locator('ngr-work-records').getByRole('status')).toHaveText(message);
    await expect(page.getByRole('button', { name: 'Reload work records' })).toBeVisible();
  });
}

test('a job of a kind with no dataset has no work records section', async ({ page }) => {
  await fakeCompletedJob(page, { kind: 'identify' });

  await openFakeJob(page);

  await expect(page.getByRole('heading', { name: 'Result' })).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Work records' })).toHaveCount(0);
  await expect(showButton(page)).toHaveCount(0);
});

test('a dataset that is gone by the time its records are listed says so', async ({ page }) => {
  await fakeCompletedJob(page, { datasetId: FAKE_DATASET });
  await page.route(`**/api/v1/datasets/${FAKE_DATASET}/records`, (route) =>
    route.fulfill(problem(404, 'No such job')),
  );
  await openFakeJob(page);

  await showButton(page).click();

  await expect(page.locator('ngr-work-records').getByRole('alert')).toHaveText(
    'The dataset is no longer there. Reload the work records.',
  );
});

const recordsPath = `**/api/v1/datasets/${FAKE_DATASET}/records`;
const createForm = (page: Page) => page.getByRole('form', { name: 'New work record' });
const headingOf = (page: Page, template: string) =>
  page.getByRole('heading', { name: `${template}, version 1` });

/** A completed job whose dataset has no record yet, with `templates` to create one of. */
async function fakeDatasetWithoutRecord(page: Page, templates = ['fake']): Promise<void> {
  await fakeCompletedJob(page, { datasetId: FAKE_DATASET });
  await fakeTemplates(
    page,
    templates.map((id) => ({ id, version: 1 })),
  );
  for (const id of templates) {
    await page.route(`**/api/v1/record-templates/${id}/versions/1`, (route) =>
      route.fulfill({ json: { id, items: [NOTE] } }),
    );
  }
}

/** Answers the list of records with none, and every creation through `created`. */
const fakeCreations = (page: Page, created: (route: Route) => unknown) =>
  page.route(recordsPath, async (route) => {
    if (route.request().method() === 'GET') await route.fulfill({ json: { records: [] } });
    else await created(route);
  });

/** Answers a creation as the server does, with the record it asked for. */
const fulfilCreation = (route: Route, status = 201) =>
  route.fulfill({
    status,
    json: { ...(route.request().postDataJSON() as object), ...JUDGED, items: [] },
  });

async function create(page: Page, template = 'fake'): Promise<void> {
  await templateChoice(page).selectOption({ label: `${template}, version 1` });
  await createButton(page).click();
}

/** Opens the fake job's records and sends the create form for the template `fake`. */
async function createFakeRecord(page: Page): Promise<void> {
  await openFakeJob(page);
  await showButton(page).click();
  await create(page);
}

test('each template gets a record ID of its own, sent again after a lost answer', async ({
  page,
}) => {
  await fakeDatasetWithoutRecord(page, ['first', 'second']);
  const sent: { recordId: string; templateId: string }[] = [];
  await fakeCreations(page, (route) => {
    sent.push(route.request().postDataJSON() as { recordId: string; templateId: string });
    if (sent.length === 2) return route.abort();
    return fulfilCreation(route, sent.length === 3 ? 200 : 201);
  });
  await openFakeJob(page);
  await showButton(page).click();
  await create(page, 'first');
  await expect(headingOf(page, 'first')).toBeVisible();
  await create(page, 'second');
  await expect(createForm(page).getByRole('alert')).toHaveText(
    'Creating the work record failed: the server could not be reached.',
  );

  await createButton(page).click();

  await expect(headingOf(page, 'second')).toHaveCount(1);
  await expect(createForm(page).getByRole('status')).toHaveText('Work record created.');
  await expect(createForm(page)).toContainText('Every stored template has a work record.');
  expect(sent.map(({ templateId }) => templateId)).toEqual(['first', 'second', 'second']);
  expect(sent[1]?.recordId).not.toBe(sent[0]?.recordId);
  expect(sent[2]).toEqual(sent[1]);
});

test('a record another session made is read and added, and its template not offered', async ({
  page,
}) => {
  await fakeDatasetWithoutRecord(page, ['first', 'second', 'third']);
  const summaries = ['first', 'second'].map((templateId, index) => ({
    recordId: `01900000-0000-7000-8000-00000000001${index}`,
    templateId,
    templateVersion: 1,
  }));
  let made = false;
  await page.route(recordsPath, (route) => {
    if (route.request().method() === 'GET') {
      return route.fulfill({ json: { records: made ? summaries : summaries.slice(0, 1) } });
    }
    made = true;
    return route.fulfill(problem(409, 'The record exists', 'RECORD_EXISTS'));
  });
  for (const summary of summaries) {
    await page.route(`**/api/v1/records/${summary.recordId}`, (route) =>
      route.fulfill({ json: { ...summary, ...JUDGED, items: [] } }),
    );
  }
  await openFakeJob(page);
  await showButton(page).click();
  const typed = itemOf(page, 'note').first().getByLabel('New value');
  await typed.fill('not saved yet');

  await create(page, 'second');

  await expect(createForm(page).getByRole('alert')).toHaveText(
    'The dataset already has a work record of this template version. It is now shown. ' +
      '(RECORD_EXISTS)',
  );
  await expect(headingOf(page, 'first')).toHaveCount(1);
  await expect(headingOf(page, 'second')).toHaveCount(1);
  await expect(typed).toHaveValue('not saved yet');
  await expect(templateChoice(page).getByRole('option')).toHaveText([
    'Choose a template',
    'third, version 1',
  ]);
});

test('a second submit while a creation is under way sends nothing', async ({ page }) => {
  await fakeDatasetWithoutRecord(page);
  const held: Route[] = [];
  await fakeCreations(page, (route) => void held.push(route));
  await createFakeRecord(page);
  await expect.poll(() => held.length).toBe(1);
  await expect(createButton(page)).toHaveAttribute('aria-disabled', 'true');
  const reload = page.getByRole('button', { name: 'Reload work records' });
  await expect(reload).toHaveAttribute('aria-disabled', 'true');

  // Playwright takes `aria-disabled` for disabled, which the page does not.
  await createButton(page).click({ force: true });
  await fulfilCreation(held[0]!);

  await expect(createForm(page).getByRole('status')).toHaveText('Work record created.');
  expect(held).toHaveLength(1);
});

test('a record created whose template cannot be read is said to be created', async ({ page }) => {
  await fakeDatasetWithoutRecord(page);
  await fakeCreations(page, (route) => fulfilCreation(route));
  let reads = 0;
  await page.route('**/api/v1/record-templates/fake/versions/1', (route) => {
    reads += 1;
    return reads === 1
      ? route.fulfill(problem(503, 'Busy'))
      : route.fulfill({ json: { id: 'fake', items: [NOTE] } });
  });

  await createFakeRecord(page);

  await expect(createForm(page).getByRole('alert')).toHaveText(
    'The work record was created, but reading its template failed: Busy (HTTP status 503).',
  );
  await createButton(page).click();
  await expect(headingOf(page, 'fake')).toHaveCount(1);
  await expect(createForm(page).getByRole('alert')).toHaveText('');
});

test('a creation that throws says so and can be tried again', async ({ page }) => {
  await fakeDatasetWithoutRecord(page);
  await fakeCreations(page, (route) => fulfilCreation(route));
  await openFakeJob(page);
  await showButton(page).click();
  await templateChoice(page).selectOption({ label: 'fake, version 1' });
  await page.evaluate(() => {
    crypto.randomUUID = () => {
      throw new Error('no random numbers');
    };
  });

  await createButton(page).click();

  await expect(createForm(page).getByRole('alert')).toHaveText(
    'Creating the work record failed: no random numbers',
  );
  await expect(createForm(page).getByRole('status')).toHaveText('');
  await expect(createButton(page)).toHaveAttribute('aria-disabled', 'false');
});

for (const [name, answer, message] of [
  [
    'a dataset that is gone',
    problem(404, 'No such job'),
    'The dataset is no longer there. Reload the work records.',
  ],
  [
    'a caller who may not write',
    problem(403, 'Not permitted'),
    'Creating the work record failed: Not permitted (HTTP status 403).',
  ],
] as const) {
  test(`a refused creation says why: ${name}`, async ({ page }) => {
    await fakeDatasetWithoutRecord(page);
    await fakeCreations(page, (route) => route.fulfill(answer));

    await createFakeRecord(page);

    await expect(createForm(page).getByRole('alert')).toHaveText(message);
    await expect(headingOf(page, 'fake')).toHaveCount(0);
  });
}

/** Signs the operator in as the server does, but with the roles `roles` in the answers. */
async function fakeRoles(page: Page, roles: string[]): Promise<void> {
  for (const path of ['**/api/v1/me', '**/api/v1/login']) {
    await page.route(path, async (route) => {
      const answer = await route.fetch();
      const operator = (await answer.json()) as Record<string, unknown>;
      // Before sign-in `me` is refused, which stays as it is.
      await route.fulfill(
        answer.ok() ? { response: answer, json: { ...operator, roles } } : { response: answer },
      );
    });
  }
}

for (const [who, roles, offered] of [
  ['the worker role alone', ['worker'], 1],
  ['every role the UI knows but worker', ['viewer', 'admin', 'actuatorTester'], 0],
] as const) {
  test(`an operator with ${who} is offered ${offered} creation forms`, async ({ page }) => {
    await fakeRoles(page, [...roles]);
    await fakeDatasetWithoutRecord(page);
    await fakeCreations(page, (route) => fulfilCreation(route));
    await openFakeJob(page);

    await showButton(page).click();

    await expect(page.locator('ngr-work-records').getByRole('status').first()).toHaveText(
      'The dataset has no work record.',
    );
    await expect(createForm(page)).toHaveCount(offered);
  });
}

test('an item filled from the vehicle is shown and has no form', async ({ page }) => {
  await fakeRecord(
    page,
    [{ id: 'declared', type: 'text', autoFill: { source: 'vehicleMeta' } }, COUNT],
    [fakeItem('count', 3, 1, 'autoFilled')],
  );

  await openFakeRecord(page);

  for (const id of ['declared', 'count']) {
    await expect(itemOf(page, id)).toContainText('not edited by hand');
    await expect(itemOf(page, id).getByRole('button')).toHaveCount(0);
  }
  await expect(stored(itemOf(page, 'count'))).toHaveText('3');
});

for (const [name, answer, message] of [
  [
    'a 403, in the words of its title',
    problem(403, 'Origin required'),
    'Saving failed: Origin required (HTTP status 403).',
  ],
  [
    'a record that is gone',
    problem(404, 'No such job'),
    'The record is no longer there. Reload the work records.',
  ],
  [
    'a template item that is not there',
    problem(404, 'No such item', 'NO_SUCH_ITEM'),
    "The record's template has no such item. (NO_SUCH_ITEM)",
  ],
] as const) {
  test(`a refused write says why: ${name}`, async ({ page }) => {
    await fakeRecord(page, [NOTE]);
    await fakeWrites(page, 'note', answer);
    await openFakeRecord(page);
    const note = itemOf(page, 'note');
    await note.getByLabel('New value').fill('mine');

    await save(note, 'Checked');

    await expect(note.getByRole('alert')).toHaveText(message);
    await expect(note.getByLabel('New value')).toHaveValue('mine');
  });
}

test('a missing reason is linked to the reason until it is changed', async ({ page }) => {
  await fakeRecord(page, [COUNT], [fakeItem('count', 3, 1)]);
  await fakeWrites(page, 'count', problem(422, 'A reason is required', 'REASON_REQUIRED'));
  await openFakeRecord(page);
  const count = itemOf(page, 'count');
  const reason = count.getByLabel('Reason');
  await count.getByLabel('New value').fill('4');

  await save(count, 'x');

  await expect(reason).toHaveAccessibleDescription(
    'Changing this number needs a reason. (REASON_REQUIRED)',
  );
  await expect(reason).toHaveAttribute('aria-invalid', 'true');
  await reason.fill('Counted again');
  await expect(reason).toHaveAttribute('aria-invalid', 'false');
  await expect(reason).not.toHaveAttribute('aria-describedby', /.*/);
  await expect(count.getByRole('alert')).toHaveText('');
});

test('a number is refused only when it cannot be sent as written', async ({ page }) => {
  await fakeRecord(page, [COUNT]);
  const sent: unknown[] = [];
  await page.route(`**/api/v1/records/${FAKE_RECORD}/items/count`, (route) => {
    const { value } = route.request().postDataJSON() as { value: number };
    sent.push(value);
    return route.fulfill({ json: fakeItem('count', value, sent.length) });
  });
  await openFakeRecord(page);
  const count = itemOf(page, 'count');
  const input = count.getByLabel('New value');
  const alert = count.getByRole('alert');
  const refusal = 'This number cannot be sent exactly as written.';

  for (const text of ['9007199254740993', '1e-400', '0.10000000000000000001']) {
    await input.fill(text);
    await save(count, 'Measured');
    await expect(alert).toHaveText(refusal);
    await expect(input).toHaveAccessibleDescription(refusal);
  }
  // The same refusal again is put into the alert again, for it to be announced again.
  await alert.evaluate((element) => {
    const seen = element as HTMLElement;
    new MutationObserver(() => {
      if (seen.textContent !== '') seen.dataset.announced = 'again';
    }).observe(seen, { childList: true, characterData: true, subtree: true });
  });
  await save(count, 'Measured');
  await expect(alert).toHaveAttribute('data-announced', 'again');
  expect(sent).toEqual([]);

  await input.fill('0');
  await expect(input).toHaveAttribute('aria-invalid', 'false');
  await expect(alert).toHaveText('');

  for (const text of ['1e20', '-12.50', '0.1', '0e5']) {
    await input.fill(text);
    await save(count, 'Measured');
    await expect(count.getByRole('status')).toHaveText('Saved.');
    await expect(stored(count)).toHaveText(String(Number(text)));
  }
  expect(sent).toEqual([1e20, -12.5, 0.1, 0]);
});

test('a stored number the browser cannot hold is shown as written and never sent rounded', async ({
  page,
}) => {
  await fakeRecord(page, [COUNT, { id: 'other', type: 'number' }]);
  const summary = { recordId: FAKE_RECORD, templateId: 'fake', templateVersion: 1 };
  // Written as text: JSON.stringify would already round the first number.
  const items =
    '[{"itemId":"count","value":9007199254740993,"version":1,"origin":"manual"},' +
    '{"itemId":"other","value":0.50,"version":1,"origin":"manual"}]';
  await page.route(`**/api/v1/records/${FAKE_RECORD}`, (route) =>
    route.fulfill({
      contentType: 'application/json',
      body: `${JSON.stringify({ ...summary, ...JUDGED }).slice(0, -1)},"items":${items}}`,
    }),
  );
  const sent: unknown[] = [];
  await page.route(`**/api/v1/records/${FAKE_RECORD}/items/count`, (route) => {
    sent.push(route.request().postDataJSON());
    return route.fulfill({ json: fakeItem('count', 1, 2) });
  });
  await openFakeRecord(page);
  const count = itemOf(page, 'count');
  const input = count.getByLabel('New value');

  await expect(stored(count)).toHaveText('9007199254740993');
  await expect(input).toHaveValue('9007199254740993');
  await expect(stored(itemOf(page, 'other'))).toHaveText('0.5');

  await save(count, 'Checked');
  await expect(count.getByRole('status')).toHaveText('The value has not been changed.');
  await input.fill('9007199254740993');
  await save(count, 'Checked');
  await expect(count.getByRole('alert')).toHaveText(
    'This number cannot be sent exactly as written.',
  );
  expect(sent).toEqual([]);
});

test('an emptied number is sent as null', async ({ page }) => {
  await fakeRecord(page, [COUNT], [fakeItem('count', 3, 1)]);
  let written: unknown;
  await page.route(`**/api/v1/records/${FAKE_RECORD}/items/count`, (route) => {
    written = route.request().postDataJSON();
    return route.fulfill({ json: fakeItem('count', null, 2) });
  });
  await openFakeRecord(page);
  const count = itemOf(page, 'count');
  await expect(count.getByLabel('New value')).toHaveValue('3');

  await count.getByLabel('New value').fill('');
  await save(count, 'Entered by mistake');

  await expect(stored(count)).toHaveText('Not set');
  expect(written).toEqual({ baseVersion: 1, value: null, reason: 'Entered by mistake' });
});

test('what is typed while a write is under way is kept', async ({ page }) => {
  await fakeRecord(page, [NOTE]);
  const held: Route[] = [];
  await page.route(`**/api/v1/records/${FAKE_RECORD}/items/note`, (route) => {
    held.push(route);
  });
  await openFakeRecord(page);
  const note = itemOf(page, 'note');
  await note.getByLabel('New value').fill('first');
  await save(note, 'One');
  await expect.poll(() => held.length).toBe(1);

  await note.getByLabel('New value').fill('second');
  await note.getByLabel('Reason').fill('Two');
  await held[0]?.fulfill({ json: fakeItem('note', 'first', 1) });

  await expect(note.getByRole('status')).toHaveText('Saved.');
  await expect(stored(note)).toHaveText('first');
  await expect(note.getByLabel('New value')).toHaveValue('second');
  await expect(note.getByLabel('Reason')).toHaveValue('Two');
  await note.getByRole('button', { name: 'Save' }).click();
  await expect.poll(() => held.length).toBe(2);
  expect(held[1]?.request().postDataJSON()).toEqual({
    baseVersion: 1,
    value: 'second',
    reason: 'Two',
  });
  await held[1]?.fulfill({ json: fakeItem('note', 'second', 2) });
});

test('a second session sees what the first one changes, without reloading', async ({
  page,
  browser,
}) => {
  // The log is asked for at the end, and the server tells the agent every 10 seconds.
  test.setTimeout(150_000);
  await signedIn(page);
  const { jobId, recordId } = await completedJobWithRecord(page);
  const context = await browser.newContext();
  try {
    const second = await context.newPage();
    const problems = await watchProblems(second);
    await signedIn(second);
    await openJob(second, jobId);
    await showButton(second).click();
    const note = itemOf(second, 'note');
    const voltage = itemOf(second, 'batteryVoltage');
    await expect(stored(note)).toHaveText('Not set');
    await voltage.getByLabel('New value').fill('11.5');
    await voltage.getByLabel('Reason').fill('Typed, not saved');

    const firstNote = itemOf(page, 'note');
    await firstNote.getByLabel('New value').fill('from the first session');
    await save(firstNote, 'Noted');
    await expect(firstNote.getByRole('status')).toHaveText('Saved.');

    await expect(stored(note)).toHaveText('from the first session');
    await expect(note.getByLabel('New value')).toHaveValue('from the first session');
    await expect(voltage.getByLabel('New value')).toHaveValue('11.5');
    await expect(voltage.getByLabel('Reason')).toHaveValue('Typed, not saved');

    const written = await call(page, 'PUT', `/api/v1/records/${recordId}/items/batteryVoltage`, {
      baseVersion: 0,
      value: 12.6,
    });
    expect(written.status).toBe(200);

    await expect(stored(voltage)).toHaveText('12.6');
    await expect(voltage.getByLabel('New value')).toHaveValue('11.5');
    await expect(voltage.getByRole('status')).toHaveText(
      'The stored value has changed since you started editing. What you typed is kept.',
    );
    // What was typed against the older value does not replace the newer one unasked.
    await voltage.getByRole('button', { name: 'Save' }).click();
    await expect(voltage.getByRole('alert')).toContainText('STALE_ITEM_VERSION');
    await voltage.getByRole('button', { name: 'Save' }).click();
    await expect(voltage.getByRole('status')).toHaveText('Saved.');
    await expect(stored(voltage)).toHaveText('11.5');

    const template = { ...TEMPLATE, id: 'e2e.work-record.followed' };
    const storedTemplate = await call(page, 'POST', '/api/v1/record-templates', template);
    expect([200, 201]).toContain(storedTemplate.status);
    const job = await call(page, 'GET', `/api/v1/jobs/${jobId}`);
    const created = await call(page, 'POST', `/api/v1/datasets/${String(job.json.datasetId)}/records`, {
      recordId: newRecordId(),
      templateId: template.id,
      templateVersion: storedTemplate.json.version,
    });
    expect(created.status).toBe(201);

    await expect(
      second.getByRole('heading', {
        name: `${template.id}, version ${String(storedTemplate.json.version)}`,
      }),
    ).toBeVisible();
    // The job's communication log is asked for, after its scope was shown, and opened.
    await second.getByRole('button', { name: 'Request communication log' }).click();
    await second.getByRole('button', { name: 'Send the request' }).click();
    await second.getByRole('button', { name: 'Open' }).click({ timeout: 40_000 });
    const lines = second.getByRole('table', { name: 'Log of generation 1' });
    // The procedure reads the VIN first (DID 0xF190), which the ECU answers.
    await expect(lines.getByRole('row').filter({ hasText: 'Request' }).first()).toContainText(
      '22 F1 90',
    );
    await expect(lines.getByRole('row').filter({ hasText: 'Response' }).first()).toContainText(
      '62 F1 90',
    );
    const download = second.waitForEvent('download');
    await second.getByRole('link', { name: 'Download' }).click();
    const file = await download;
    expect(file.suggestedFilename()).toBe(`${jobId}.g1.commlog.jsonl`);
    const saved = (await readFile(await file.path(), 'utf8')).trimEnd().split('\n');
    expect(JSON.parse(saved[0] ?? '')).toMatchObject({ event: 'header' });

    // The refused save above is the one error, which Chromium logs.
    expect(problems.filter((problem) => !problem.includes('409 (Conflict)'))).toEqual([]);
  } finally {
    await context.close();
  }
});

/**
 * Answers the change feed: a read without a cursor with the head `head`, one with a cursor with
 * the next queued answer, or with no change when none is queued. `sent` lists the cursors asked
 * with, null for none.
 */
async function fakeFeed(page: Page) {
  const sent: (string | null)[] = [];
  const queued: Parameters<Route['fulfill']>[0][] = [];
  await page.route('**/api/v1/changes**', (route) => {
    const cursor = new URL(route.request().url()).searchParams.get('cursor');
    sent.push(cursor);
    const answer = cursor === null ? undefined : queued.shift();
    return route.fulfill(answer ?? { json: { changes: [], nextCursor: cursor ?? 'head' } });
  });
  return { sent, queued };
}

/** A page of the feed with one change of the fake dataset. */
const changed = (nextCursor: string, change: object) => ({
  json: { changes: [{ datasetId: FAKE_DATASET, ...change }], nextCursor },
});

const noteWritten = (nextCursor: string) =>
  changed(nextCursor, {
    kind: 'workRecordItemWritten',
    recordId: FAKE_RECORD,
    itemId: 'note',
    itemVersion: 2,
  });

/** The fake record with a note, read through `read`, which can be replaced. */
async function fakeFollowedRecord(page: Page) {
  await fakeRecord(page, [NOTE]);
  const summary = { recordId: FAKE_RECORD, templateId: 'fake', templateVersion: 1 };
  const record = (value: string, version: number) => ({
    json: { ...summary, ...JUDGED, items: [fakeItem('note', value, version)] },
  });
  const served = { record: record('old', 1), reads: 0 };
  await page.route(`**/api/v1/records/${FAKE_RECORD}`, (route) => {
    served.reads += 1;
    return route.fulfill(served.record);
  });
  return { served, record };
}

for (const [name, refusal] of [
  ['gone', problem(410, 'The feed does not reach the cursor', 'CURSOR_GONE')],
  ['refused', problem(400, 'Bad cursor')],
] as const) {
  test(`a cursor that is ${name} is replaced by the head, and the records are read again`, async ({
    page,
  }) => {
    const { served, record } = await fakeFollowedRecord(page);
    const feed = await fakeFeed(page);
    await openFakeRecord(page);
    const note = itemOf(page, 'note');
    await expect(stored(note)).toHaveText('old');

    served.record = record('new', 2);
    feed.queued.push(refusal);

    await expect(stored(note)).toHaveText('new');
    await expect(note.getByLabel('New value')).toHaveValue('new');
    // The head is asked for again: once by the load and once after the refusal.
    expect(feed.sent.filter((cursor) => cursor === null)).toHaveLength(2);
    await expect(page.locator('ngr-work-records').getByRole('alert').first()).toHaveText('');
  });
}

test('a change of a kind the view does not know reads the dataset again', async ({ page }) => {
  const { served, record } = await fakeFollowedRecord(page);
  const second = {
    recordId: '01900000-0000-7000-8000-000000000004',
    templateId: 'second',
    templateVersion: 1,
  };
  const feed = await fakeFeed(page);
  await openFakeRecord(page);
  await expect(stored(itemOf(page, 'note'))).toHaveText('old');
  await page.route(`**/api/v1/datasets/${FAKE_DATASET}/records`, (route) =>
    route.fulfill({
      json: { records: [{ ...second, recordId: FAKE_RECORD, templateId: 'fake' }, second] },
    }),
  );
  await page.route(`**/api/v1/records/${second.recordId}`, (route) =>
    route.fulfill({ json: { ...second, ...JUDGED, items: [] } }),
  );
  await page.route('**/api/v1/record-templates/second/versions/1', (route) =>
    route.fulfill({ json: { id: 'second', items: [COUNT] } }),
  );
  served.record = record('new', 2);
  const readsBefore = served.reads;

  // Another dataset's change is not followed.
  feed.queued.push({
    json: {
      changes: [{ kind: 'somethingNew', datasetId: FAKE_JOB }],
      nextCursor: '1',
    },
  });
  await expect.poll(() => feed.sent.filter((cursor) => cursor === '1').length).toBeGreaterThan(1);
  expect(served.reads).toBe(readsBefore);

  feed.queued.push(changed('2', { kind: 'somethingNew' }));

  await expect(headingOf(page, 'second')).toBeVisible();
  await expect(stored(itemOf(page, 'note'))).toHaveText('new');
});

for (const kind of ['annotationAdded', 'annotationDeleted']) {
  test(`a change of the kind ${kind} reads nothing again`, async ({ page }) => {
    const { served } = await fakeFollowedRecord(page);
    const feed = await fakeFeed(page);
    await openFakeRecord(page);
    await expect(stored(itemOf(page, 'note'))).toHaveText('old');
    const readsBefore = served.reads;

    feed.queued.push(
      changed('1', { kind, annotationId: '01900000-0000-7000-8000-000000000005' }),
    );

    // The feed is asked from '1' once by the read that takes the change, before it reads what the
    // change names, and again only after that.
    await expect.poll(() => feed.sent.filter((cursor) => cursor === '1').length).toBeGreaterThan(1);
    expect(served.reads).toBe(readsBefore);
  });
}

test('a change that could not be read is read again', async ({ page }) => {
  const { served, record } = await fakeFollowedRecord(page);
  // As the server does, the same page is answered for as long as the same cursor is sent.
  const sent: (string | null)[] = [];
  await page.route('**/api/v1/changes**', (route) => {
    const cursor = new URL(route.request().url()).searchParams.get('cursor');
    sent.push(cursor);
    if (cursor === 'head') return route.fulfill(noteWritten('1'));
    return route.fulfill({ json: { changes: [], nextCursor: cursor ?? 'head' } });
  });
  await openFakeJob(page);
  served.record = record('old', 1);
  let failing = true;
  await page.route(`**/api/v1/records/${FAKE_RECORD}`, (route) => {
    served.reads += 1;
    // The load's read succeeds; the reads the feed asks for fail until `failing` ends.
    return route.fulfill(served.reads > 1 && failing ? problem(503, 'Busy') : served.record);
  });
  await showButton(page).click();
  const alert = page.locator('ngr-work-records').getByRole('alert').first();

  await expect(alert).toHaveText('Updating the work records failed: Busy (HTTP status 503).');
  // The cursor has not moved, so it is asked from again.
  await expect.poll(() => sent.filter((cursor) => cursor === 'head').length).toBeGreaterThan(1);
  served.record = record('new', 2);
  failing = false;

  await expect(stored(itemOf(page, 'note'))).toHaveText('new');
  await expect(alert).toHaveText('');
});

test('a read that answers an older item than the one written is ignored', async ({ page }) => {
  const { record } = await fakeFollowedRecord(page);
  const feed = await fakeFeed(page);
  await openFakeRecord(page);
  const note = itemOf(page, 'note');
  await expect(stored(note)).toHaveText('old');
  const held: Route[] = [];
  await page.route(`**/api/v1/records/${FAKE_RECORD}`, (route) => void held.push(route));
  await fakeWrites(page, 'note', { json: fakeItem('note', 'mine', 2) });
  feed.queued.push(noteWritten('1'));
  await expect.poll(() => held.length).toBe(1);

  await note.getByLabel('New value').fill('mine');
  await save(note, 'Checked');
  await expect(note.getByRole('status')).toHaveText('Saved.');
  await held[0]!.fulfill(record('old', 1));
  // A read of the feed asks from '1' before it reads the record, and the next one does so only
  // once that record has been taken.
  await expect.poll(() => feed.sent.filter((cursor) => cursor === '1').length).toBeGreaterThan(1);

  await expect(stored(note)).toHaveText('mine');
  await expect(note.getByLabel('New value')).toHaveValue('mine');
});

test('records are read again when the head could not be had before the load', async ({
  page,
}) => {
  const { served, record } = await fakeFollowedRecord(page);
  let heads = 0;
  await page.route('**/api/v1/changes**', (route) => {
    const cursor = new URL(route.request().url()).searchParams.get('cursor');
    if (cursor === null) {
      heads += 1;
      if (heads === 1) return route.fulfill(problem(503, 'Busy'));
      // Written after the load read the record, and before the head that now follows.
      served.record = record('new', 2);
    }
    return route.fulfill({ json: { changes: [], nextCursor: cursor ?? 'head' } });
  });

  await openFakeRecord(page);

  await expect(stored(itemOf(page, 'note'))).toHaveText('new');
});

test('what the feed names is read although the feed goes on moving', async ({ page }) => {
  const { served, record } = await fakeFollowedRecord(page);
  let pages = 0;
  await page.route('**/api/v1/changes**', (route) => {
    const cursor = new URL(route.request().url()).searchParams.get('cursor');
    if (cursor === null) return route.fulfill({ json: { changes: [], nextCursor: 'head' } });
    pages += 1;
    if (pages > 1) return route.fulfill({ json: { changes: [], nextCursor: String(pages) } });
    served.record = record('new', 2);
    return route.fulfill(noteWritten('1'));
  });

  await openFakeRecord(page);

  await expect(stored(itemOf(page, 'note'))).toHaveText('new');
});

for (const [gone, path, kind, message] of [
  [
    'record',
    `**/api/v1/records/${FAKE_RECORD}`,
    'workRecordItemWritten',
    'The record is no longer there. Reload the work records.',
  ],
  [
    'record list',
    `**/api/v1/datasets/${FAKE_DATASET}/records`,
    'somethingNew',
    'The dataset is no longer there. Reload the work records.',
  ],
] as const) {
  test(`a ${gone} that is gone ends the following and says so`, async ({ page }) => {
    await page.clock.install();
    await fakeFollowedRecord(page);
    const feed = await fakeFeed(page);
    await openFakeRecord(page);
    await page.route(path, (route) => route.fulfill(problem(404, 'No such job')));

    feed.queued.push(changed('1', { kind, recordId: FAKE_RECORD }));
    await page.clock.runFor(2_500);

    await expect(page.locator('ngr-work-records').getByRole('alert').first()).toHaveText(message);
    await roundTrip(page);
    const ended = feed.sent.length;
    await passTime(page);
    expect(feed.sent.length).toBe(ended);
  });
}

for (const from of ['the feed', 'a record read again']) {
  test(`a lost session that ${from} answers signs the page out`, async ({ page }) => {
    await fakeFollowedRecord(page);
    const feed = await fakeFeed(page);
    await openFakeRecord(page);
    const unauthorized = problem(401, 'No session');
    if (from === 'the feed') {
      feed.queued.push(unauthorized);
    } else {
      await page.route(`**/api/v1/records/${FAKE_RECORD}`, (route) =>
        route.fulfill(unauthorized),
      );
      feed.queued.push(noteWritten('1'));
    }

    await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
    await expect(page.locator('ngr-work-records')).toHaveCount(0);
  });
}

test('a read of the feed that throws says so and the following goes on', async ({ page }) => {
  const { served, record } = await fakeFollowedRecord(page);
  const feed = await fakeFeed(page);
  await openFakeRecord(page);
  const alert = page.locator('ngr-work-records').getByRole('alert').first();

  // An answer that is JSON and no page of the feed.
  feed.queued.push({ json: {} });

  await expect(alert).toContainText('Updating the work records failed: ');
  served.record = record('new', 2);
  feed.queued.push(noteWritten('1'));
  await expect(stored(itemOf(page, 'note'))).toHaveText('new');
  await expect(alert).toHaveText('');
});

test('a success of the following leaves the failure of another read', async ({ page }) => {
  await fakeFollowedRecord(page);
  await fakeTemplates(page, [
    { id: 'fake', version: 1 },
    { id: 'other', version: 1 },
  ]);
  const held: Route[] = [];
  let failed = false;
  let hold = false;
  const sent: (string | null)[] = [];
  await page.route('**/api/v1/changes**', (route) => {
    const cursor = new URL(route.request().url()).searchParams.get('cursor');
    sent.push(cursor);
    if (cursor !== null && !failed) {
      failed = true;
      hold = true;
      return route.fulfill(problem(503, 'Busy'));
    }
    if (cursor !== null && hold) return void held.push(route);
    return route.fulfill({ json: { changes: [], nextCursor: cursor ?? 'head' } });
  });
  await openFakeRecord(page);
  const alert = page.locator('ngr-work-records').getByRole('alert').first();
  await expect(alert).toHaveText('Updating the work records failed: Busy (HTTP status 503).');
  await expect.poll(() => held.length).toBe(1);
  await page.route(recordsPath, (route) =>
    route.fulfill(
      route.request().method() === 'GET'
        ? problem(503, 'Down')
        : problem(409, 'The record exists', 'RECORD_EXISTS'),
    ),
  );
  await create(page, 'other');
  const other = 'Reading the work records failed: Down (HTTP status 503).';
  await expect(alert).toHaveText(other);

  hold = false;
  const asked = sent.length;
  await held[0]!.fulfill({ json: { changes: [], nextCursor: 'head' } });
  await expect.poll(() => sent.length).toBeGreaterThan(asked);

  await expect(alert).toHaveText(other);
});

test('a record that the feed and its creation both bring is shown once, at its latest', async ({
  page,
}) => {
  await fakeDatasetWithoutRecord(page);
  const feed = await fakeFeed(page);
  const creations: Route[] = [];
  const reads: Route[] = [];
  let summary: { recordId: string; templateId: string; templateVersion: number } | undefined;
  await page.route(recordsPath, (route) => {
    if (route.request().method() === 'GET') {
      return route.fulfill({ json: { records: summary === undefined ? [] : [summary] } });
    }
    summary = route.request().postDataJSON() as typeof summary;
    return void creations.push(route);
  });
  await page.route('**/api/v1/records/*', (route) => void reads.push(route));
  await createFakeRecord(page);
  await expect.poll(() => creations.length).toBe(1);
  feed.queued.push(changed('1', { kind: 'workRecordCreated', recordId: summary!.recordId }));
  await expect.poll(() => reads.length).toBe(1);

  await fulfilCreation(creations[0]!);
  const note = itemOf(page, 'note');
  await expect(stored(note)).toHaveText('Not set');
  await reads[0]!.fulfill({ json: { ...summary, ...JUDGED, items: [fakeItem('note', 'written', 1)] } });

  await expect(stored(note)).toHaveText('written');
  await expect(headingOf(page, 'fake')).toHaveCount(1);
});

test('a later version read while a write is under way outlasts the write’s answer', async ({
  page,
}) => {
  const { served, record } = await fakeFollowedRecord(page);
  const feed = await fakeFeed(page);
  await openFakeRecord(page);
  const note = itemOf(page, 'note');
  const held: Route[] = [];
  await page.route(`**/api/v1/records/${FAKE_RECORD}/items/note`, (route) => void held.push(route));
  await note.getByLabel('New value').fill('mine');
  await save(note, 'Checked');
  await expect.poll(() => held.length).toBe(1);
  served.record = record('theirs', 3);
  feed.queued.push(noteWritten('1'));
  await expect(stored(note)).toHaveText('theirs');

  await held[0]!.fulfill({ json: fakeItem('note', 'mine', 2) });

  await expect(note.getByRole('status')).toHaveText('Saved.');
  await expect(stored(note)).toHaveText('theirs');
  await expect(note.getByLabel('New value')).toHaveValue('theirs');
});

test('the feed is followed only while the records are on a visible page and in use', async ({
  page,
}) => {
  await page.clock.install();
  await fakeFollowedRecord(page);
  const feed = await fakeFeed(page);
  const reads = () => feed.sent.length;
  await openFakeJob(page);
  await passTime(page);
  expect(reads(), 'nothing is followed before the records are asked for').toBe(0);
  await showButton(page).click();
  await expect.poll(reads).toBeGreaterThan(2);

  await setVisibility(page, 'hidden');
  await roundTrip(page);
  const hidden = reads();
  await passTime(page);
  expect(reads()).toBe(hidden);
  await setVisibility(page, 'visible');
  await expect.poll(reads).toBeGreaterThan(hidden);

  await page.clock.fastForward('16:00');
  const resume = page.getByRole('button', { name: 'Resume updates' });
  await expect(resume).toBeVisible();
  await roundTrip(page);
  const idle = reads();
  await passTime(page);
  expect(reads()).toBe(idle);
  await resume.click();
  await expect.poll(reads).toBeGreaterThan(idle);

  await page.getByRole('link', { name: 'Back to agents and new job' }).click();
  await expect(page.locator('ngr-work-records')).toHaveCount(0);
  await roundTrip(page);
  const closed = reads();
  await passTime(page);
  expect(reads()).toBe(closed);
});
