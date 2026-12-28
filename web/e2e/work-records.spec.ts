import { expect, test, type Locator, type Page } from '@playwright/test';

import { createThroughPage, ONLINE_AGENT, openJob, signedIn, stateOf } from './jobs.ts';

/** A UUIDv7, which a record's ID has to be: 48 bits of the time, then random ones. */
function uuidv7(): string {
  const time = Date.now().toString(16).padStart(12, '0');
  const random = crypto.randomUUID();
  return `${time.slice(0, 8)}-${time.slice(8)}-7${random.slice(15)}`;
}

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
    { id: 'batteryVoltage', type: 'number', criteria: { min: 0, max: 20 } },
    { id: 'dtcCleared', type: 'boolean' },
    { id: 'verdict', type: 'choice', choices: [{ value: 'ok' }, { value: 'ng' }] },
    { id: 'note', type: 'text' },
    { id: 'photo', type: 'attachment' },
  ],
};

/**
 * Creates a job of the real agent, waits for its dataset and makes a work record of it from
 * `TEMPLATE`, which the UI does not do. Answers the record's ID, with the job's view open.
 */
async function completedJobWithRecord(page: Page): Promise<string> {
  const stored = await call(page, 'POST', '/api/v1/record-templates', TEMPLATE);
  expect([200, 201]).toContain(stored.status);
  const jobId = await createThroughPage(page, ONLINE_AGENT, 'acquire', 'sim');
  await openJob(page, jobId);
  await expect(stateOf(page), 'the job completes').toHaveText('completed', { timeout: 30_000 });
  let datasetId: unknown;
  await expect
    .poll(
      async () => (datasetId = (await call(page, 'GET', `/api/v1/jobs/${jobId}`)).json.datasetId),
      { message: 'the job has a dataset', timeout: 30_000 },
    )
    .toBeDefined();
  const recordId = uuidv7();
  const created = await call(page, 'POST', `/api/v1/datasets/${String(datasetId)}/records`, {
    recordId,
    templateId: TEMPLATE.id,
    templateVersion: stored.json.version,
  });
  expect(created.status).toBe(201);
  return recordId;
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
  const recordId = await completedJobWithRecord(page);
  await showButton(page).click();
  await expect(page.getByRole('heading', { name: `${TEMPLATE.id}, version 1` })).toBeVisible();

  const voltage = itemOf(page, 'batteryVoltage');
  await expect(stored(voltage)).toHaveText('Not set');
  await expect(itemOf(page, 'photo')).toContainText('not edited by hand');
  await expect(itemOf(page, 'photo').getByRole('button')).toHaveCount(0);

  // Without a reason, or with one of spaces only, nothing is sent.
  const writes: string[] = [];
  page.on('request', (request) => {
    if (request.method() === 'PUT') writes.push(request.url());
  });
  await voltage.getByLabel('New value').fill('12.6');
  await voltage.getByRole('button', { name: 'Save' }).click();
  await save(voltage, '   ');
  await expect(voltage.getByLabel('Reason')).toBeFocused();
  expect(writes).toEqual([]);

  await save(voltage, 'Measured at the terminals');
  await expect(voltage.getByRole('status')).toHaveText('Saved.');
  await expect(stored(voltage)).toHaveText('12.6');
  await expect(voltage.getByLabel('Reason')).toHaveValue('');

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
  const recordId = await completedJobWithRecord(page);
  await showButton(page).click();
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
