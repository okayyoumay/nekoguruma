import { expect, test, type Page } from '@playwright/test';

import { DISPLAY_NAME, PASSWORD, USERNAME } from './operator.ts';
import { signIn } from './session.ts';

const signInButton = (page: Page) => page.getByRole('button', { name: 'Sign in' });
const signOutButton = (page: Page) => page.getByRole('button', { name: 'Sign out' });

const sessionStatus = async (page: Page) => (await page.request.get('/api/v1/me')).status();

test('a wrong password shows the error and starts no session', async ({ page }) => {
  await page.goto('/');
  await signIn(page, USERNAME, `${PASSWORD}-wrong`);

  await expect(page.getByRole('alert')).toHaveText('The user name or password is wrong.');
  await expect(page.getByLabel('Password')).toHaveValue('');
  await expect(page.getByLabel('Password')).toBeFocused();
  await expect(signOutButton(page)).toHaveCount(0);
  expect(await sessionStatus(page)).toBe(401);
});

test('signing in shows the display name, and a reload keeps the session', async ({ page }) => {
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);

  await expect(page.getByText(DISPLAY_NAME, { exact: true })).toBeVisible();
  await expect(page.getByRole('heading', { name: 'Signed in' })).toBeFocused();

  await page.reload();
  await expect(page.getByText(DISPLAY_NAME, { exact: true })).toBeVisible();
  await expect(signInButton(page)).toHaveCount(0);
});

test('signing out returns to the form and ends the session', async ({ page }) => {
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);
  await signOutButton(page).click();

  await expect(signInButton(page)).toBeVisible();
  await expect(page.getByLabel('User name')).toBeFocused();
  expect(await sessionStatus(page)).toBe(401);
});

test('the pages load and work with no CSP violation and no console error', async ({ page }) => {
  const problems: string[] = [];
  await page.exposeFunction('reportViolation', (violation: string) => problems.push(violation));
  await page.addInitScript(() => {
    document.addEventListener('securitypolicyviolation', (event) => {
      const report = (window as unknown as { reportViolation(violation: string): void })
        .reportViolation;
      report(`CSP ${event.violatedDirective} blocked ${event.blockedURI}`);
    });
  });
  page.on('pageerror', (error) => problems.push(`page error: ${error.message}`));
  page.on('console', (message) => {
    if (message.type() !== 'error') return;
    const { url } = message.location();
    // Without a session the first request is answered 401, which Chromium logs as an error.
    if (url.endsWith('/api/v1/me') && message.text().includes('401')) return;
    problems.push(`console: ${message.text()} (${url})`);
  });

  const response = await page.goto('/');
  // Without the policy there is nothing to violate.
  expect(response?.headers()['content-security-policy']).toContain("default-src 'none'");

  await signIn(page, USERNAME, PASSWORD);
  // The agent list is read and shown before the session ends.
  await expect(page.getByRole('table', { name: 'Agents' })).toBeVisible();
  // Every request the pages make has been answered once the sign-out is (Playwright counts the
  // 401 that carries `WWW-Authenticate` as never finished, so there is no network-idle state).
  const signedOut = page.waitForResponse((answer) => answer.url().endsWith('/api/v1/logout'));
  await signOutButton(page).click();
  expect((await signedOut).status()).toBe(204);
  await expect(signInButton(page)).toBeVisible();

  expect(problems).toEqual([]);
});

// The answers below are faked in the browser: the real server gives them only when it is overloaded
// or its database is down.
for (const { status, headers, message } of [
  {
    status: 429,
    headers: { 'Retry-After': '7' },
    message: 'Too many sign-in attempts. Try again in 7 seconds.',
  },
  { status: 503, headers: {}, message: 'Signing in failed (HTTP status 503).' },
]) {
  test(`a sign-in answered ${status} says so and can be tried again`, async ({ page }) => {
    await page.route('**/api/v1/login', (route) => route.fulfill({ status, headers }));
    await page.goto('/');
    await signIn(page, USERNAME, PASSWORD);

    await expect(page.getByRole('alert')).toHaveText(message);
    await expect(signInButton(page)).toBeEnabled();
  });
}
