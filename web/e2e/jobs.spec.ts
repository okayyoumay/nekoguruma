import { expect, test, type Page } from '@playwright/test';

import { ecuVin } from './ecu.ts';
import { PASSWORD, USERNAME } from './operator.ts';
import { signIn } from './session.ts';

/** The answer of one request the page sends to its own origin. */
interface Answer {
  status: number;
  body: unknown;
}

/**
 * Sends a request from the page, so that the session cookie and the `Origin` header are the
 * browser's own.
 */
function send(
  page: Page,
  path: string,
  init: { method?: string; headers?: Record<string, string>; body?: string } = {},
): Promise<Answer> {
  return page.evaluate(
    async ([path, init]) => {
      const response = await fetch(path, init);
      const text = await response.text();
      return { status: response.status, body: text === '' ? null : (JSON.parse(text) as unknown) };
    },
    [path, init] as const,
  );
}

// The jobs run on the agent `ngr-e2e-server` connects, one at a time.
test.describe.configure({ mode: 'serial' });

test('an acquisition job created in the browser completes and its result holds the VIN', async ({
  page,
}) => {
  await page.goto('/');
  await signIn(page, USERNAME, PASSWORD);
  await expect(page.getByRole('table', { name: 'Agents' })).toBeVisible();

  const agents = (await send(page, '/api/v1/agents')).body as {
    agentId: string;
    online: boolean;
  }[];
  const agent = agents.find(({ online }) => online);
  const documents = (await send(page, '/api/v1/documents')).body as {
    documents: { digest: string }[];
  };
  expect(agent).toBeDefined();
  expect(documents.documents).toHaveLength(1);

  const created = await send(page, '/api/v1/jobs', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'Idempotency-Key': crypto.randomUUID() },
    body: JSON.stringify({
      kind: 'acquire',
      agentId: agent?.agentId,
      vciId: 'sim-vci',
      irDigests: [documents.documents[0]?.digest],
    }),
  });
  expect(created.status).toBe(202);
  const { jobId } = created.body as { jobId: string };

  await expect
    .poll(async () => ((await send(page, `/api/v1/jobs/${jobId}`)).body as { state: string }).state, {
      timeout: 30_000,
    })
    .toBe('completed');

  // The result is uploaded after the job's end, so it may not be there yet (404).
  let result: Answer = { status: 0, body: null };
  await expect
    .poll(
      async () => {
        result = await send(page, `/api/v1/jobs/${jobId}/result`);
        return result.status;
      },
      { timeout: 30_000 },
    )
    .toBe(200);

  // The first request of the procedure reads the VIN (DID 0xF190), answered 0x62 F1 90 and the VIN.
  const { stack } = result.body as { stack: { Bytes: number[] }[] };
  expect(String.fromCharCode(...(stack[0]?.Bytes.slice(3) ?? []))).toBe(ecuVin());
});
