import { expect, type Page } from '@playwright/test';

import { PASSWORD, USERNAME } from './operator.ts';
import { signIn } from './session.ts';

/** The real agent `ngr-e2e-server` connects, and one of its rows that are never online. */
export const ONLINE_AGENT = 'E2E Bench Agent';
export const OFFLINE_AGENT = 'E2E Workstation';

/** The state the job view shows. */
export const stateOf = (page: Page) => page.getByRole('definition').getByRole('status');

export async function signedIn(page: Page): Promise<void> {
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);
  await expect(page.getByRole('table', { name: 'Agents' })).toBeVisible();
}

/**
 * Creates a job through the page's own `fetch`, of the kind `kind`, for the agent `agent` and the
 * stored document of the variant `variant`, without the form (which does not offer an agent that
 * is never online). Answers the job's ID.
 */
export const createThroughPage = (page: Page, agent: string, kind: string, variant: string) =>
  page.evaluate(
    async ({ agent, kind, variant }) => {
      const agents = (await (await fetch('/api/v1/agents')).json()) as {
        agentId: string;
        displayName: string;
      }[];
      const { documents } = (await (await fetch('/api/v1/documents')).json()) as {
        documents: { digest: string; variantName: string }[];
      };
      const created = await fetch('/api/v1/jobs', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', 'Idempotency-Key': crypto.randomUUID() },
        body: JSON.stringify({
          kind,
          agentId: agents.find(({ displayName }) => displayName === agent)?.agentId,
          vciId: 'sim-vci',
          irDigests: [documents.find(({ variantName }) => variantName === variant)?.digest],
        }),
      });
      return ((await created.json()) as { jobId: string }).jobId;
    },
    { agent, kind, variant },
  );

/** Shows the view of the job `jobId`. */
export const openJob = (page: Page, jobId: string) =>
  page.evaluate((jobId) => {
    location.hash = `job=${jobId}`;
  }, jobId);

/** Waits for an answer to a request of the page, behind which earlier events have arrived. */
export const roundTrip = (page: Page) =>
  page.evaluate(async () => (await fetch('/api/v1/me')).status);

export const setVisibility = (page: Page, state: 'hidden' | 'visible') =>
  page.evaluate((state) => {
    Object.defineProperty(document, 'visibilityState', { value: state, configurable: true });
    document.dispatchEvent(new Event('visibilitychange'));
  }, state);

/**
 * Lets ten seconds of the page's faked clock pass, in steps that each let a read in flight finish
 * first: the next read's timer is set only when an answer has arrived.
 */
export async function passTime(page: Page): Promise<void> {
  for (let step = 0; step < 4; step += 1) {
    await roundTrip(page);
    await page.clock.runFor(2_500);
  }
  await roundTrip(page);
}
