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
 * stored document of the variant `variant` (the form offers neither an agent that is never online
 * nor an actuator test's document). Answers the job's ID.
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
