/**
 * The routes of the server's Web API that the UI calls (design 13.3; `api/openapi.yaml`: login,
 * logout, me, agents, documents, jobs, work records and their templates, the change feed). The types are written by
 * hand from the schemas of the same names. Requests to the server are same-origin, so the browser sends the session cookie and the
 * `Origin` header. One request goes elsewhere: an on-site decision, to the agent's listener on the
 * loopback address (`api/asyncapi.yaml` `localOffline`).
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
  confirmation?: { level: 'notifyOnly' | 'gracePeriod' | 'onSiteApproval' | 'twoPerson' };
  /** When the server's hold before delivery ends, for a job with a grace period (ADR-603). */
  graceEndsAt?: string;
  failure?: { code: string; procedureCode?: string };
  /** The `procedure` dataset of a completed job, once its result is stored (ADR-583). */
  datasetId?: string;
  /** Why the server made no dataset of the result. */
  datasetError?: string;
  /** When the retention pass removed the dataset, with its work records (ADR-588). */
  datasetRemovedAt?: string;
}

/** The body of `POST /api/v1/jobs` for the jobs the UI creates. */
export interface JobRequest {
  kind: 'acquire' | 'actuatorTest';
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

/** The tenant's stored ECU documents, which a job may name, up to `DOCUMENT_PAGES` pages. */
export async function documents(): Promise<DocumentsResult> {
  const listed: DocumentSummary[] = [];
  let cursor: string | undefined;
  for (let page = 0; page < DOCUMENT_PAGES; page += 1) {
    const query = new URLSearchParams({ limit: '200', kind: 'ecuDocument' });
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

export type JobResponse =
  /**
   * `graceUntil` is the time, by this device's clock (`Date.now()`), at which the job's grace
   * period ends at the latest, never later than it does at the server, and null for a job
   * without one.
   */
  { kind: 'job'; job: Job; graceUntil: number | null } | { kind: 'signedOut' } | Refusal;

/** The JSON body of an answer with the status `expected`, as `result` of it. */
async function answered<Body, Result>(
  response: Response | null,
  expected: number,
  result: (body: Body) => Result,
  parse: (response: Response) => Promise<unknown> = (r) => r.json(),
): Promise<Result | { kind: 'signedOut' } | Refusal> {
  if (response?.status === 401) return { kind: 'signedOut' };
  if (response?.status !== expected) return refused(response);
  try {
    return result((await parse(response)) as Body);
  } catch {
    return { kind: 'failed', status: response.status, title: null, code: null };
  }
}

/**
 * The time left to `end` at the server that answered `response`, from the answer's `Date` so that
 * a device whose clock is wrong still counts right; by the device's clock without one.
 *
 * `Date` is in whole seconds, rounded down, so the answer may be up to 1 s later than it says.
 * That second is taken off, so that the rounding errs toward showing the hold as over, never
 * toward offering a cancel of a job that is no longer held.
 */
function timeLeft(response: Response | null, end: string | undefined): number | null {
  if (end === undefined) return null;
  const answeredAt = Date.parse(response?.headers.get('Date') ?? '');
  return Date.parse(end) - (Number.isNaN(answeredAt) ? Date.now() : answeredAt + 1000);
}

/**
 * The `Job` of an answer with the status `expected`, to a request sent at `sentAt` by this
 * device's clock. The time left is counted from `sentAt`, not from the answer's arrival: the
 * server answered after the request left, so its travel time and the answer's both make the
 * shown end earlier, never later.
 */
function jobOf(response: Response | null, expected: number, sentAt: number): Promise<JobResponse> {
  return answered(response, expected, (job: Job) => {
    const left = timeLeft(response, job.graceEndsAt);
    return { kind: 'job' as const, job, graceUntil: left === null ? null : sentAt + left };
  });
}

/**
 * Creates a job. A repeat with the same `idempotencyKey` and request answers the job the first
 * one created, so a request whose answer was lost can be sent again (ADR-477).
 */
export async function createJob(
  request: JobRequest,
  idempotencyKey: string,
): Promise<JobResponse> {
  const sentAt = Date.now();
  const response = await send('/api/v1/jobs', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json', 'Idempotency-Key': idempotencyKey },
    body: JSON.stringify(request),
  });
  return jobOf(response, 202, sentAt);
}

export async function job(jobId: string): Promise<JobResponse> {
  const sentAt = Date.now();
  return jobOf(await send(`/api/v1/jobs/${encodeURIComponent(jobId)}`), 200, sentAt);
}

export async function cancelJob(jobId: string): Promise<JobResponse> {
  const path = `/api/v1/jobs/${encodeURIComponent(jobId)}/cancel`;
  const sentAt = Date.now();
  return jobOf(await send(path, { method: 'POST' }), 202, sentAt);
}

/** What a person at the vehicle decides of a job that waits for them (design 6.3, ADR-580). */
export type Decision = 'approve' | 'refuse';

export type ApprovalTokenResponse =
  /** `port` is that of the agent's loopback listener (ADR-578). */
  | { kind: 'token'; token: string; port: number }
  | { kind: 'signedOut' }
  | Refusal;

/** How long a request of on-site approval may take before it counts as unanswered. */
const APPROVAL_LIMIT_MS = 10_000;

/** What `request` resolves to, given a signal that aborts after the limit or when `cancel` does. */
async function limited<Result>(
  request: (signal: AbortSignal) => Promise<Result>,
  cancel?: AbortSignal,
): Promise<Result> {
  const ending = new AbortController();
  const end = (): void => ending.abort();
  const timer = setTimeout(end, APPROVAL_LIMIT_MS);
  cancel?.addEventListener('abort', end);
  try {
    return await request(ending.signal);
  } finally {
    clearTimeout(timer);
    cancel?.removeEventListener('abort', end);
  }
}

/**
 * A token that says `decision` of the job, signed by the server for the job's agent. A request
 * not answered within the limit fails as one the server did not answer.
 */
export async function onSiteApprovalToken(
  jobId: string,
  decision: Decision,
): Promise<ApprovalTokenResponse> {
  const path = `/api/v1/jobs/${encodeURIComponent(jobId)}/on-site-approval-token`;
  return limited(async (signal) => {
    const response = await send(path, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ decision }),
      signal,
    });
    if (response?.status === 401) return { kind: 'signedOut' };
    if (response?.status !== 200) return refused(response);
    const body = await fromBody(
      response,
      ({ token, approvalPort: port }: { token?: unknown; approvalPort?: unknown }) =>
        typeof token === 'string' &&
        token !== '' &&
        typeof port === 'number' &&
        Number.isInteger(port) &&
        port >= 1 &&
        port <= 65_535
          ? { kind: 'token' as const, token, port }
          : { kind: 'failed' as const, status: response.status },
    );
    return body.kind === 'failed' ? { ...body, title: null, code: null } : body;
  });
}

export type OnSiteDecisionResponse =
  /** The listener says it took the decision, which proves nothing of the job (ADR-580). */
  | { kind: 'taken' }
  /**
   * No answer: nothing listens or the browser blocked the request; or, with `givenUp`, the page
   * stopped waiting (the limit or `cancel`), so the listener may have taken the decision.
   */
  | { kind: 'unreached'; givenUp: boolean }
  | Refusal;

/**
 * Hands the server's token to the agent on this device, over loopback (design 5.7.1, ADR-579).
 * The address is `127.0.0.1`, not `localhost`, which the listener redirects. A redirect is an
 * error, so the token goes nowhere else.
 */
export async function sendOnSiteDecision(
  port: number,
  jobId: string,
  token: string,
  cancel: AbortSignal,
): Promise<OnSiteDecisionResponse> {
  return limited(async (signal) => {
    let response: Response;
    try {
      response = await fetch(
        `http://127.0.0.1:${port}/v1/jobs/${encodeURIComponent(jobId)}/on-site-decision`,
        {
          method: 'POST',
          headers: { 'Content-Type': 'application/json', 'Ngr-Request': '1' },
          body: JSON.stringify({ token }),
          credentials: 'omit',
          redirect: 'error',
          signal,
        },
      );
    } catch {
      return { kind: 'unreached', givenUp: signal.aborted };
    }
    return response.status === 204 ? { kind: 'taken' } : refused(response);
  }, cancel);
}

export type JobResultResponse =
  /** `file` holds the result's bytes as the server sent them, `text` the same decoded. */
  | { kind: 'result'; file: Blob; text: string }
  | { kind: 'signedOut' }
  | Refusal;

/** The text of a job's result, as the agent uploaded it (ADR-571). */
export async function jobResult(jobId: string): Promise<JobResultResponse> {
  const response = await send(`/api/v1/jobs/${encodeURIComponent(jobId)}/result`);
  if (response?.status === 401) return { kind: 'signedOut' };
  if (response?.status !== 200) return refused(response);
  try {
    const file = await response.blob();
    return { kind: 'result', file, text: await file.text() };
  } catch {
    return { kind: 'failed', status: response.status, title: null, code: null };
  }
}

/** One ownership generation of a job's communication logs (ADR-601). */
export interface CommLogEntry {
  generation: number;
  /** Absent for a generation without a request. */
  requestState?: 'requested' | 'accepted' | 'refused' | 'expired';
  /** Present, with `sha256`, once the generation's log is stored. */
  sizeBytes?: number;
  sha256?: string;
}

export type CommLogsResponse =
  | { kind: 'logs'; logs: CommLogEntry[] }
  | { kind: 'signedOut' }
  | Refusal;

const jobPath = (jobId: string): string => `/api/v1/jobs/${encodeURIComponent(jobId)}`;

/** What is known of a job's communication logs, in generation order. */
export async function commLogs(jobId: string): Promise<CommLogsResponse> {
  return answered(
    await send(`${jobPath(jobId)}/comm-logs`),
    200,
    ({ commLogs }: { commLogs: CommLogEntry[] }) => ({ kind: 'logs' as const, logs: commLogs }),
  );
}

/** What a request for a job's log would cover (ADR-455, ADR-508). */
export interface CommLogScope {
  jobs: {
    jobId: string;
    generation: number;
    agentId: string;
    vin: string | null;
    created: string;
    ended: string | null;
    log: { state: 'none' | 'failed' | 'open' | 'completing' | 'finished' };
    requestable: boolean;
  }[];
  scopeDigest: string;
}

export type CommLogScopeResponse =
  | { kind: 'scope'; scope: CommLogScope }
  | { kind: 'signedOut' }
  | Refusal;

export async function commLogScope(jobId: string): Promise<CommLogScopeResponse> {
  const query = new URLSearchParams({ jobId });
  return answered(
    await send(`/api/v1/comm-log-uploads/scope?${query}`),
    200,
    (scope: CommLogScope) => ({ kind: 'scope' as const, scope }),
  );
}

export type CommLogRequestResponse = { kind: 'requested' } | { kind: 'signedOut' } | Refusal;

/** Asks for a job's log, for the scope that was shown. */
export async function requestCommLog(
  jobId: string,
  scopeDigest: string,
): Promise<CommLogRequestResponse> {
  const response = await send('/api/v1/comm-log-uploads', {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify({ jobIds: [jobId], scopeDigest }),
  });
  return answered(response, 202, () => ({ kind: 'requested' as const }));
}

/** Where a stored log's bytes are, as a download of the server's own origin. */
export const commLogPath = (jobId: string, generation: number): string =>
  `${jobPath(jobId)}/comm-logs/${generation}`;

export type CommLogBodyResponse =
  /** Reading `body` fails when the server breaks the transfer off (ADR-601). */
  | { kind: 'body'; body: ReadableStream<Uint8Array<ArrayBuffer>> }
  | { kind: 'signedOut' }
  | Refusal;

export async function openCommLog(
  jobId: string,
  generation: number,
  signal: AbortSignal,
): Promise<CommLogBodyResponse> {
  const response = await send(commLogPath(jobId, generation), { signal });
  if (response?.status === 401) return { kind: 'signedOut' };
  if (response?.status !== 200 || response.body === null) return refused(response);
  return { kind: 'body', body: response.body };
}

/** The condition of a pass (`criteria.pass`): a value passes when it meets every one stated. */
export interface PassCondition {
  min?: number;
  max?: number;
  equals?: unknown;
  oneOf?: unknown[];
}

export type Verdict = 'ok' | 'ng';

/** One field of a record template (`schemas/record-template.schema.json`, design 4.3.1). */
export interface TemplateItem {
  id: string;
  type: 'number' | 'choice' | 'boolean' | 'text' | 'attachment';
  required?: boolean;
  choices?: { value: string }[];
  criteria?: { min?: number; max?: number; maxLength?: number; pass?: PassCondition };
  /** Present for an item that is filled from acquired values, which nobody writes by hand. */
  autoFill?: object;
}

export interface RecordTemplate {
  id: string;
  items: TemplateItem[];
}

export type ItemValue = number | string | boolean | null;

/**
 * A stored number that a JavaScript number would change: one with more digits than a 64-bit float
 * keeps (`9007199254740993`), or one that becomes zero or infinite. `written` is its text in the
 * answer, or null in a browser that does not give a parsed value's source text, which then finds
 * only integers beyond 2^53.
 */
export interface InexactNumber {
  inexact: true;
  written: string | null;
}

/** A value as stored: a number the browser cannot hold exactly is kept apart from the rest. */
export type StoredValue = ItemValue | InexactNumber;

/**
 * The decimal number `text` writes, as its digits without leading or trailing zeros and the power
 * of ten they are scaled by, so that two spellings of one number compare equal; null when `text`
 * is no decimal number.
 */
function decimal(text: string): string | null {
  const parts = /^(-?)(\d*)(?:\.(\d*))?(?:[eE]([+-]?\d+))?$/.exec(text);
  if (parts === null) return null;
  const [, sign = '', whole = '', fraction = '', power = '0'] = parts;
  const digits = (whole + fraction).replace(/^0+/, '');
  const significant = digits.replace(/0+$/, '');
  if (significant === '') return '0';
  const exponent = Number(power) - fraction.length + digits.length - significant.length;
  return `${sign}${significant}e${exponent}`;
}

/**
 * Whether the number `text` writes is the number JavaScript makes of it. A request body holds the
 * shortest spelling of the nearest 64-bit float, so this is false for a number with more digits
 * than that float keeps (`9007199254740993`), one that becomes zero (`1e-400`) and one that
 * becomes infinite.
 */
export const sentAsWritten = (text: string): boolean =>
  decimal(text) === decimal(String(Number(text)));

const inexact = (written: string | null): InexactNumber => ({ inexact: true, written });

/**
 * Parses an answer that holds stored values, replacing each number JavaScript would change by an
 * {@link InexactNumber}, so that a view never shows a rounded number as the stored one.
 */
async function storedJson(response: Response): Promise<unknown> {
  const text = await response.text();
  return JSON.parse(text, (_key: string, value: unknown, context?: { source?: string }) => {
    if (typeof value !== 'number') return value;
    const source = context?.source;
    if (source !== undefined) return sentAsWritten(source) ? value : inexact(source);
    return Number.isInteger(value) && !Number.isSafeInteger(value) ? inexact(null) : value;
  });
}

/** An item of a work record that has been written (ADR-585). */
export interface RecordItem {
  itemId: string;
  value: StoredValue;
  version: number;
  /** `null` for an empty value and for an item without a pass condition (ADR-602). */
  verdict: Verdict | null;
  origin?: 'manual' | 'autoFilled';
}

/** A work record in a dataset's list. */
export interface WorkRecordListEntry {
  recordId: string;
  templateId: string;
  templateVersion: number;
  /** Whether every required item has a value. */
  complete: boolean;
  /** The number of items whose verdict is `ng`. */
  failedCount: number;
}

export interface WorkRecord
  extends Pick<WorkRecordListEntry, 'recordId' | 'templateId' | 'templateVersion' | 'complete'> {
  items: RecordItem[];
  /** The IDs of the required items without a value. */
  missingRequired: string[];
  /** The IDs of the items whose verdict is `ng`. */
  failed: string[];
}

export type RecordsResponse =
  | { kind: 'records'; records: WorkRecordListEntry[] }
  | { kind: 'signedOut' }
  | Refusal;

/** The work records of a dataset, oldest first, without their items. */
export async function workRecords(datasetId: string): Promise<RecordsResponse> {
  const path = `/api/v1/datasets/${encodeURIComponent(datasetId)}/records`;
  return answered(await send(path), 200, ({ records }: { records: WorkRecordListEntry[] }) => ({
    kind: 'records' as const,
    records,
  }));
}

export type RecordResponse =
  | { kind: 'record'; record: WorkRecord }
  | { kind: 'signedOut' }
  | Refusal;

export async function workRecord(recordId: string): Promise<RecordResponse> {
  const path = `/api/v1/records/${encodeURIComponent(recordId)}`;
  return answered(
    await send(path),
    200,
    (record: WorkRecord) => ({ kind: 'record' as const, record }),
    storedJson,
  );
}

export type TemplatesResponse =
  | { kind: 'templates'; templates: RecordTemplateVersion[] }
  | { kind: 'signedOut' }
  | Refusal;

export interface RecordTemplateVersion {
  id: string;
  version: number;
}

/** The latest version of each stored record template (ADR-584). */
export async function recordTemplates(): Promise<TemplatesResponse> {
  return answered(
    await send('/api/v1/record-templates'),
    200,
    ({ templates }: { templates: RecordTemplateVersion[] }) => ({
      kind: 'templates' as const,
      templates,
    }),
  );
}

/** A UUIDv7, which a record's ID has to be: 48 bits of the time, then random ones. */
export function newRecordId(): string {
  const time = Date.now().toString(16).padStart(12, '0');
  const random = crypto.randomUUID();
  return `${time.slice(0, 8)}-${time.slice(8)}-7${random.slice(15)}`;
}

/** The body of a creation of a work record. */
export interface WorkRecordCreate {
  recordId: string;
  templateId: string;
  templateVersion: number;
}

/**
 * Creates a work record of a dataset from a stored template version. `recordId` is the
 * idempotency key: the same request again answers the record the first one created, so a request
 * whose answer was lost can be sent again (ADR-585).
 */
export async function createWorkRecord(
  datasetId: string,
  request: WorkRecordCreate,
): Promise<RecordResponse> {
  const path = `/api/v1/datasets/${encodeURIComponent(datasetId)}/records`;
  const response = await send(path, {
    method: 'POST',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(request),
  });
  // 201 for a record this request made, 200 for one the same request made before.
  return answered(
    response,
    response?.status === 200 ? 200 : 201,
    (record: WorkRecord) => ({ kind: 'record' as const, record }),
    storedJson,
  );
}

export type TemplateResponse =
  | { kind: 'template'; template: RecordTemplate }
  | { kind: 'signedOut' }
  | Refusal;

/** One stored version of a record template (ADR-584). */
export async function recordTemplate(
  templateId: string,
  version: number,
): Promise<TemplateResponse> {
  const id = encodeURIComponent(templateId);
  const path = `/api/v1/record-templates/${id}/versions/${version}`;
  return answered(await send(path), 200, (template: RecordTemplate) => ({
    kind: 'template' as const,
    template,
  }));
}

/** The body of a write of one item. `baseVersion` is 0 for an item never written. */
export interface ItemWrite {
  baseVersion: number;
  value: ItemValue;
  reason: string;
}

export type ItemResponse =
  | { kind: 'item'; item: RecordItem }
  | { kind: 'signedOut' }
  | Refusal;

/**
 * Writes one item of a record. The value the item holds already changes nothing, so a write whose
 * answer was lost can be sent again (ADR-585).
 */
export async function writeRecordItem(
  recordId: string,
  itemId: string,
  write: ItemWrite,
): Promise<ItemResponse> {
  const record = encodeURIComponent(recordId);
  const response = await send(`/api/v1/records/${record}/items/${encodeURIComponent(itemId)}`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(write),
  });
  return answered(
    response,
    200,
    (item: RecordItem) => ({ kind: 'item' as const, item }),
    storedJson,
  );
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

/** A change of the feed: what to read again (design 4.4, ADR-597). */
export interface Change {
  /**
   * `workRecordCreated`, `workRecordItemWritten`, `annotationAdded`, `annotationDeleted` or one
   * added later.
   */
  kind: string;
  datasetId: string;
  /** Present for a change of a work record. */
  recordId?: string;
}

export type ChangesResponse =
  | { kind: 'changes'; changes: Change[]; nextCursor: string }
  | { kind: 'signedOut' }
  | Refusal;

/**
 * The changes after `cursor`; without one, no change and the cursor to follow from. A status of
 * 410 means the feed does not reach the cursor.
 */
export async function changes(cursor?: string): Promise<ChangesResponse> {
  const query = cursor === undefined ? '' : `?cursor=${encodeURIComponent(cursor)}`;
  return answered(
    await send(`/api/v1/changes${query}`),
    200,
    ({ changes, nextCursor }: { changes: Change[]; nextCursor: string }) => ({
      kind: 'changes' as const,
      changes,
      nextCursor,
    }),
  );
}
