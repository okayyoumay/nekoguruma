import type { Page } from '@playwright/test';

/**
 * Collects the Content Security Policy violations and errors of the pages loaded from now on; the
 * list grows as they happen.
 */
export async function watchProblems(page: Page): Promise<string[]> {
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
  return problems;
}
