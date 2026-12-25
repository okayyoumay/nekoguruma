import { expect, test, type Page } from '@playwright/test';

import { PASSWORD, USERNAME } from './operator.ts';
import { signIn } from './session.ts';

const EMPTY =
  'No agents are available to you. Ask an administrator to register one, or to add you to its ' +
  'allowed-user list.';

// The page also holds the job form, whose messages these tests are not about.
const agentList = (page: Page) => page.locator('ngr-agent-list');
const refreshButton = (page: Page) => page.getByRole('button', { name: 'Refresh' });
const rows = (page: Page) => page.getByRole('table', { name: 'Agents' }).getByRole('row');
const listAnswer = (page: Page) =>
  page.waitForResponse((answer) => answer.url().endsWith('/api/v1/agents'));

// The agents are those `ngr-e2e-server` creates: the real one it connects and two rows that are
// never online, which list the operator, and one row that does not.
test('after signing in the agents that list the operator are shown, and no other', async ({
  page,
}) => {
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);

  await expect(rows(page)).toHaveCount(4);
  await expect(rows(page).nth(0).getByRole('columnheader')).toHaveText([
    'Name',
    'Status',
    'Mode',
    'Connection restriction',
  ]);
  for (const [index, name, cells] of [
    [1, 'E2E Bay Device', ['Offline', 'Device', 'Shared, remote use allowed']],
    [2, 'E2E Bench Agent', ['Online', 'User', 'Personal, remote use not allowed']],
    [3, 'E2E Workstation', ['Offline', 'User', 'Personal, remote use not allowed']],
  ] as const) {
    await expect(rows(page).nth(index).getByRole('rowheader')).toHaveText(name);
    await expect(rows(page).nth(index).getByRole('cell')).toHaveText([...cells]);
  }
});

test('Refresh reads the list again and keeps the focus', async ({ page }) => {
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);
  await expect(rows(page)).toHaveCount(4);

  const answer = listAnswer(page);
  await refreshButton(page).click();
  expect((await answer).status()).toBe(200);
  await expect(refreshButton(page)).toBeFocused();
  await expect(rows(page)).toHaveCount(4);
});

test('Refresh after the session is gone returns to the sign-in form', async ({ page }) => {
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);
  await expect(rows(page)).toHaveCount(4);

  await page.context().clearCookies();
  await refreshButton(page).click();

  await expect(page.getByRole('button', { name: 'Sign in' })).toBeVisible();
  await expect(page.getByLabel('User name')).toBeFocused();
});

// The answers below are faked in the browser: the real server gives a failure only when it is
// overloaded or its database is down, and the test operator always has agents.
test('a failed read says so and can be tried again', async ({ page }) => {
  await page.route('**/api/v1/agents', (route) => route.fulfill({ status: 503 }), { times: 1 });
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);

  await expect(agentList(page).getByRole('alert')).toHaveText(
    'Loading the agents failed (HTTP status 503).',
  );
  await page.getByRole('button', { name: 'Try again' }).click();

  await expect(rows(page)).toHaveCount(4);
  await expect(refreshButton(page)).toBeFocused();
});

test('an empty list says how to get an agent', async ({ page }) => {
  await page.route('**/api/v1/agents', (route) => route.fulfill({ json: [] }));
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);

  await expect(agentList(page).getByRole('status')).toHaveText(EMPTY);
  await expect(page.getByRole('table')).toHaveCount(0);
});
