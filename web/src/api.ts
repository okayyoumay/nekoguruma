/**
 * The routes of the server's Web API that the UI calls (design 13.3; `api/openapi.yaml`: login,
 * logout, me, agents). The types are written by hand from the `Operator`, `LoginRequest` and
 * `Agent` schemas. Requests are same-origin, so the browser sends the session cookie and the `Origin` header.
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
  /** The agent's stored capability report (design 9.5), which the UI does not read yet. */
  capabilities?: unknown;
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
export function failureMessage(action: string, failure: Failure): string {
  return failure.status === null
    ? `${action} failed: the server could not be reached.`
    : `${action} failed (HTTP status ${failure.status}).`;
}
