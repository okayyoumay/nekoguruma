/**
 * The routes of the server's Web API that the UI calls (design 13.3; `api/openapi.yaml`: login,
 * logout, me, agents, documents, jobs). The types are written by hand from the schemas of the same
 * names. Requests are same-origin, so the browser sends the session cookie and the `Origin` header.
 */

export type Role =
  | 'viewer'
  | 'worker'
  | 'reprogrammer'
  | 'remote'
  | 'approver'
  | 'admin'
  | 'actuatorTester';

export interface Operator {
  operatorId: string;
  username: string;
  displayName: string;
  roles: Role[];
}

export interface LoginRequest {
  username: string;
  password: string;
}

/** An agent the signed-in operator may use (design 6.6). */
export interface Agent {
  agentId: string;
  displayName: string;
  online: boolean;
  mode: 'user' | 'device';
  allowRemote: boolean;
  preset: 'personal' | 'personalRemote' | 'shared';
  /** The agent's stored capability report (design 9.5); read through `vcisOf`. */
  capabilities?: unknown;
}

/** A VCI of an agent's capability report. */
export interface Vci {
  vciId: string;
  loadable: boolean;
}

/** The VCIs of the agent's capability report; none when there is no report to read. */
export function vcisOf(agent: Agent): Vci[] {
  const report = agent.capabilities as { vcis?: unknown } | undefined;
  if (!Array.isArray(report?.vcis)) return [];
  return (report.vcis as unknown[]).flatMap((entry) => {
    const vci = entry as { vciId?: unknown; loadable?: unknown } | null;
    return typeof vci?.vciId === 'string'
      ? [{ vciId: vci.vciId, loadable: vci.loadable === true }]
      : [];
  });
}

/** A stored IR document (ADR-570). */
export interface DocumentSummary {
  digest: string;
  variantName: string;
  partNumbers: string[];
  swVersions: string[];
  actuatorTest: boolean;
}

export type JobState =
  | 'received'
  | 'precheck'
  | 'ready'
  | 'running'
  | 'verifying'
  | 'awaitingHmi'
  | 'cancelRequested'
  | 'completed'
  | 'failed'
  | 'cancelled'
  | 'expired'
  | 'preconditionFailed'
  | 'needsOnSiteRecovery';

export interface Job {
  jobId: string;
  kind: string;
  state: JobState;
  progressPermille?: number;
  failure?: { code: string; procedureCode?: string };
}

/** The body of `POST /api/v1/jobs` for the jobs the UI creates (acquisitions). */
export interface AcquireRequest {
  kind: 'acquire';
  agentId: string;
  vciId: string;
  irDigests: string[];
  vin?: string;
}

/** A request the server answered with a problem document (RFC 9457), or did not answer. */
export interface Refusal extends Failure {
  title: string | null;
  code: string | null;
}

/** A request that got no usable answer. `status` is null when no response arrived. */
export interface Failure {
  kind: 'failed';
  status: number | null;
}

type SignedIn = { kind: 'signedIn'; operator: Operator };

export type MeResult = SignedIn | { kind: 'signedOut' } | Failure;

export type LoginResult =
  | SignedIn
  | { kind: 'wrongCredentials' }
  | { kind: 'limited'; retryAfterSeconds: number | null }
  | Failure;

export type AgentsResult =
  | { kind: 'listed'; agents: Agent[] }
  | { kind: 'signedOut' }
  | Failure;

export type LogoutResult = { kind: 'signedOut' } | Failure;

async function send(path: string, init?: RequestInit): Promise<Response | null> {
  try {
    return await fetch(path, { ...init, credentials: 'same-origin' });
  } catch {
    return null;
  }
}

/** `result` of the response's JSON body, or a failure when the body is no JSON. */
async function fromBody<Body, Result>(
  response: Response,
  result: (body: Body) => Result,
): Promise<Result | Failure> {
  try {
    return result((await response.json()) as Body);
  } catch {
    return { kind: 'failed', status: response.status };
  }
}

const signedIn = (response: Response): Promise<SignedIn | Failure> =>
  fromBody(response, (operator: Operator) => ({ kind: 'signedIn', operator }));

/** The problem document of an error answer, as far as it can be read. */
async function refused(response: Response | null): Promise<Refusal> {
  const refusal: Refusal = {
    kind: 'failed',
    status: response?.status ?? null,
    title: null,
    code: null,
  };
  try {
    const body = (await response?.json()) as { title?: unknown; code?: unknown } | undefined;
    if (typeof body?.title === 'string') refusal.title = body.title;
    if (typeof body?.code === 'string') refusal.code = body.code;
  } catch {
    // No problem document; the status says what is known.
  }
  return refusal;
}

/** What an answer other than 200 means to a route that needs a session. */
function notAnswered(response: Response | null): { kind: 'signedOut' } | Failure {
  if (response?.status === 401) return { kind: 'signedOut' };
  return { kind: 'failed', status: response?.status ?? null };
}

export async function me(): Promise<MeResult> {
  const response = await send('/api/v1/me');
  if (response?.status === 200) return signedIn(response);
  return notAnswered(response);
}

/** The operator's agents, in the server's order. */
export async function agents(): Promise<AgentsResult> {
  const response = await send('/api/v1/agents');
  if (response?.status === 200) {
    return fromBody(response, (list: Agent[]) => ({ kind: 'listed', agents: list }));
  }
  return notAnswered(response);
}

/** The most document pages read, 200 documents each. */
const DOCUMENT_PAGES = 5;

export type DocumentsResult =
  | { kind: 'listed'; documents: DocumentSummary[]; truncated: boolean }
  | { kind: 'signedOut' }
  | Refusal;

/** The tenant's stored IR documents, up to `DOCUMENT_PAGES` pages of them. */
export async function documents(): Promise<DocumentsResult> {
  const listed: DocumentSummary[] = [];
  let cursor: string | undefined;
  for (let page = 0; page < DOCUMENT_PAGES; page += 1) {
    const query = new URLSearchParams({ limit: '200' });
    if (cursor !== undefined) query.set('cursor', cursor);
    const response = await send(`/api/v1/documents?${query}`);
    if (response?.status === 401) return { kind: 'signedOut' };
    if (response?.status !== 200) return refused(response);
    const body = await fromBody(
      response,
      (body: { documents: DocumentSummary[]; nextCursor?: string }) => ({
        kind: 'page' as const,
        body,
      }),
    );
    if (body.kind === 'failed') return { ...body, title: null, code: null };
    listed.push(...body.body.documents);
    cursor = body.body.nextCursor;
    if (cursor === undefined) return { kind: 'listed', documents: listed, truncated: false };
  }
  return { kind: 'listed', documents: listed, truncated: true };
}

export type JobResponse = { kind: 'job'; job: Job } | { kind: 'signedOut' } | Refusal;

/** The `Job` of an answer with the status `expected`. */
async function jobOf(response: Response | null, expected: number): Promise<JobResponse> {
  if (response?.status === 401) return { kind: 'signedOut' };
  if (response?.status !== expected) return refused(response);
  const body = await fromBody(response, (job: Job) => ({ kind: 'job' as const, job }));
  return body.kind === 'failed' ? { ...body, title: null, code: null } : body;
}

/**
 * Creates a job. A repeat with the same `idempotencyKey` and request answers the job the first
 * one created, so a request whose answer was lost can be sent again (ADR-477).
 */
export async function createJob(
  request: AcquireRequest,
  idempotencyKey: string,
): Promise<JobResponse> {
  const response = await send('/api/v1/jobs', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'Idempotency-Key': idempotencyKey },
    body: JSON.stringify(request),
  });
  return jobOf(response, 202);
}

export async function job(jobId: string): Promise<JobResponse> {
  return jobOf(await send(`/api/v1/jobs/${encodeURIComponent(jobId)}`), 200);
}

export async function cancelJob(jobId: string): Promise<JobResponse> {
  const path = `/api/v1/jobs/${encodeURIComponent(jobId)}/cancel`;
  return jobOf(await send(path, { method: 'POST' }), 202);
}

/** The path of a job's result, which the browser can also download from. */
export const resultPath = (jobId: string): string =>
  `/api/v1/jobs/${encodeURIComponent(jobId)}/result`;

export type JobResultResponse =
  | { kind: 'result'; text: string }
  | { kind: 'signedOut' }
  | Refusal;

/** The text of a job's result, as the agent uploaded it (ADR-571). */
export async function jobResult(jobId: string): Promise<JobResultResponse> {
  const response = await send(resultPath(jobId));
  if (response?.status === 401) return { kind: 'signedOut' };
  if (response?.status !== 200) return refused(response);
  try {
    return { kind: 'result', text: await response.text() };
  } catch {
    return { kind: 'failed', status: response.status, title: null, code: null };
  }
}

export async function login(request: LoginRequest): Promise<LoginResult> {
  const response = await send('/api/v1/login', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(request),
  });
  if (response?.status === 200) return signedIn(response);
  if (response?.status === 401) return { kind: 'wrongCredentials' };
  if (response?.status === 429) {
    const seconds = Number.parseInt(response.headers.get('Retry-After') ?? '', 10);
    return { kind: 'limited', retryAfterSeconds: Number.isNaN(seconds) ? null : seconds };
  }
  return { kind: 'failed', status: response?.status ?? null };
}

export async function logout(): Promise<LogoutResult> {
  const response = await send('/api/v1/logout', { method: 'POST' });
  if (response?.status === 204) return { kind: 'signedOut' };
  return { kind: 'failed', status: response?.status ?? null };
}

/** The message for a request that failed for a reason the view has no wording of its own for. */
export function failureMessage(action: string, failure: Failure | Refusal): string {
  if (failure.status === null) return `${action} failed: the server could not be reached.`;
  const title = 'title' in failure && failure.title !== null ? `: ${failure.title}` : '';
  const code = 'code' in failure && failure.code !== null ? `, ${failure.code}` : '';
  return `${action} failed${title} (HTTP status ${failure.status}${code}).`;
}
