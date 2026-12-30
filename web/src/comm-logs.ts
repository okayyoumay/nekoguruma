import { css, html, LitElement, type TemplateResult } from 'lit';

import {
  commLogPath,
  commLogs,
  commLogScope,
  failureMessage,
  openCommLog,
  requestCommLog,
  type CommLogEntry,
  type CommLogScope,
  type Refusal,
} from './api.ts';
import { LineTooLong, readLogStart, type LogStart } from './comm-log.ts';
import { Poller } from './poller.ts';
import { controlStyles } from './styles.ts';

/** The most lines of a log that are put into the page. */
const SHOWN_LINES = 5_000;

const waiting = ({ requestState, sizeBytes }: CommLogEntry): boolean =>
  sizeBytes === undefined && (requestState === 'requested' || requestState === 'accepted');

function stateText(log: CommLogEntry): string {
  if (log.sizeBytes !== undefined) return 'Stored';
  switch (log.requestState) {
    case 'requested':
      return 'Requested; waiting for the agent';
    case 'accepted':
      return 'Accepted; the agent is sending it';
    case 'refused':
      return 'Refused by the agent';
    case 'expired':
      return 'Expired; the agent did not answer';
    case undefined:
      return '';
  }
}

/**
 * The communication logs of a job that has ended (design 8.11, ADR-601): the state of each
 * generation, read every two seconds while one is on its way (see `Poller`), a request for the
 * log after its scope was shown (ADR-455), a list read again on request once nothing is on its
 * way, and of a stored log its first lines as a table and a
 * download of the whole. Everything the server and the log hold is put into the page as text.
 * Fires `ngr-signed-out` when the server answers that there is no session.
 */
class NgrCommLogs extends LitElement {
  static override styles = [
    controlStyles,
    css`
      .scroll {
        max-block-size: 30rem;
        overflow: auto;
      }

      table {
        border-collapse: collapse;
        inline-size: 100%;
      }

      th,
      td {
        border-block-end: 1px solid;
        padding: 0.25rem 0.5rem;
        text-align: start;
        vertical-align: top;
      }

      td {
        font-family: monospace;
        overflow-wrap: anywhere;
      }
    `,
  ];

  static override properties = {
    jobId: { attribute: false },
    mayRequest: { attribute: false },
    logs: { state: true },
    listMessage: { state: true },
    scope: { state: true },
    requestMessage: { state: true },
    busy: { state: true },
    shown: { state: true },
    viewMessage: { state: true },
  };

  declare jobId: string;
  /** Whether the operator holds the role `worker`, which a request needs. */
  declare mayRequest: boolean;
  declare private logs: CommLogEntry[] | null;
  declare private listMessage: string;
  /** The scope shown, until the request is sent or dropped. */
  declare private scope: CommLogScope | null;
  declare private requestMessage: string;
  declare private busy: boolean;
  declare private shown: (LogStart & { generation: number }) | null;
  declare private viewMessage: string;

  private readonly poller: Poller;
  /** Aborts the read of the log that is being opened. */
  private opening = new AbortController();

  constructor() {
    super();
    this.jobId = '';
    this.mayRequest = false;
    this.logs = null;
    this.listMessage = '';
    this.scope = null;
    this.requestMessage = '';
    this.busy = false;
    this.shown = null;
    this.viewMessage = '';
    this.poller = new Poller(
      this,
      (signal) => this.read(signal),
      (cause) => {
        this.listMessage = `Reading the communication logs failed: ${cause}`;
      },
    );
  }

  override disconnectedCallback(): void {
    super.disconnectedCallback();
    this.opening.abort();
  }

  private signedOut(): void {
    this.dispatchEvent(new CustomEvent('ngr-signed-out'));
  }

  private async read(signal: AbortSignal): Promise<boolean> {
    const answer = await commLogs(this.jobId);
    if (signal.aborted) return false;
    switch (answer.kind) {
      case 'signedOut':
        this.signedOut();
        return false;
      case 'failed':
        // The job view says that the job cannot be read.
        if (answer.status === 404) return false;
        this.listMessage = failureMessage('Reading the communication logs', answer);
        return true;
      case 'logs':
        this.logs = answer.logs;
        this.listMessage = '';
        return answer.logs.some(waiting);
    }
  }

  private async showScope(): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    this.requestMessage = '';
    const answer = await commLogScope(this.jobId);
    this.busy = false;
    switch (answer.kind) {
      case 'signedOut':
        this.signedOut();
        break;
      case 'failed':
        this.requestMessage = refusalMessage(answer);
        break;
      case 'scope':
        this.judge(answer.scope);
        break;
    }
  }

  /** Shows `scope` to be confirmed, or says why there is nothing to ask for. */
  private judge(scope: CommLogScope): void {
    const [job] = scope.jobs;
    if (job?.log.state === 'finished') {
      this.requestMessage = 'The log is already stored.';
      this.poller.resume();
    } else if (job?.requestable !== true) {
      this.requestMessage =
        'The server does not accept a request for this job: its agent never took it, is revoked ' +
        'or no longer lists you, or the job is past its retention.';
    } else {
      this.scope = scope;
    }
  }

  private async send(scope: CommLogScope): Promise<void> {
    if (this.busy) return;
    this.busy = true;
    this.requestMessage = '';
    const answer = await requestCommLog(this.jobId, scope.scopeDigest);
    this.busy = false;
    switch (answer.kind) {
      case 'signedOut':
        this.signedOut();
        return;
      case 'failed':
        this.requestMessage = refusalMessage(answer);
        if (answer.code === 'SCOPE_CHANGED') this.scope = null;
        return;
      case 'requested':
        this.scope = null;
        this.poller.resume();
    }
  }

  private async open(generation: number): Promise<void> {
    this.opening.abort();
    this.opening = new AbortController();
    const { signal } = this.opening;
    this.shown = null;
    this.viewMessage = 'Reading the log…';
    const answer = await openCommLog(this.jobId, generation, signal);
    if (signal.aborted) return;
    switch (answer.kind) {
      case 'signedOut':
        this.signedOut();
        return;
      case 'failed':
        this.viewMessage = failureMessage('Opening the log', answer);
        return;
      case 'body':
        break;
    }
    try {
      const start = await readLogStart(answer.body, SHOWN_LINES);
      if (signal.aborted) return;
      this.shown = { ...start, generation };
      this.viewMessage = '';
    } catch (error) {
      if (signal.aborted) return;
      this.viewMessage =
        error instanceof LineTooLong
          ? 'Opening the log failed: one of its lines is too long to show. Download the log instead.'
          : 'Opening the log failed: the transfer broke off, so what arrived is not shown.';
    }
  }

  private confirmation(scope: CommLogScope): TemplateResult {
    const [job] = scope.jobs;
    return html`
      <p>
        The agent will send the server the log of this job (generation ${job?.generation}, VIN
        ${job?.vin ?? 'none'}), from ${job?.created} to ${job?.ended}. It holds the vehicle's
        diagnostic messages.
      </p>
      <button
        type="button"
        aria-disabled=${this.busy ? 'true' : 'false'}
        @click=${() => void this.send(scope)}
      >
        Send the request
      </button>
      <button type="button" @click=${() => (this.scope = null)}>Do not send</button>
    `;
  }

  private request(logs: CommLogEntry[]): TemplateResult | string {
    const latest = logs.at(-1);
    const nothingToAsk =
      latest !== undefined && (latest.sizeBytes !== undefined || waiting(latest));
    if (!this.mayRequest || nothingToAsk) return '';
    if (this.scope !== null) return this.confirmation(this.scope);
    return html`<button
      type="button"
      aria-disabled=${this.busy ? 'true' : 'false'}
      @click=${() => void this.showScope()}
    >
      Request communication log
    </button>`;
  }

  private stored(log: CommLogEntry): TemplateResult | string {
    if (log.sizeBytes === undefined) return '';
    return html`
      <button type="button" @click=${() => void this.open(log.generation)}>Open</button>
      <a href=${commLogPath(this.jobId, log.generation)} download>Download</a>
    `;
  }

  private generations(logs: CommLogEntry[]): TemplateResult {
    if (logs.length === 0) return html`<p>No log has been requested.</p>`;
    return html`
      <table aria-labelledby="comm-logs">
        <thead>
          <tr>
            <th scope="col">Generation</th>
            <th scope="col">State</th>
            <th scope="col">Size in bytes</th>
            <th scope="col">Log</th>
          </tr>
        </thead>
        <tbody>
          ${logs.map(
            (log) => html`<tr>
              <th scope="row">${log.generation}</th>
              <td>${stateText(log)}</td>
              <td>${log.sizeBytes ?? ''}</td>
              <td>${this.stored(log)}</td>
            </tr>`,
          )}
        </tbody>
      </table>
    `;
  }

  private lines({ generation, rows, truncated }: LogStart & { generation: number }): TemplateResult {
    return html`
      <h4 id="log-lines">Log of generation ${generation}</h4>
      ${truncated
        ? html`<p>
            Only the first ${SHOWN_LINES.toLocaleString('en')} lines are shown. Download the log for
            the rest; only a complete download has been checked against what the agent sent.
          </p>`
        : ''}
      <div class="scroll" role="region" aria-labelledby="log-lines" tabindex="0">
        <table aria-labelledby="log-lines">
          <thead>
            <tr>
              <th scope="col">Line</th>
              <th scope="col">Time</th>
              <th scope="col">Event</th>
              <th scope="col">Direction</th>
              <th scope="col">Bytes</th>
              <th scope="col">Details</th>
            </tr>
          </thead>
          <tbody>
            ${rows.map(
              ({ seq, time, event, direction, bytes, details }) => html`<tr>
                <th scope="row">${seq}</th>
                <td>${time}</td>
                <td>${event}</td>
                <td>${direction}</td>
                <td>${bytes}</td>
                <td>${details}</td>
              </tr>`,
            )}
          </tbody>
        </table>
      </div>
    `;
  }

  /** The control that reads the list again when nothing else will. */
  private reread(logs: CommLogEntry[] | null): TemplateResult | string {
    const idle = this.poller.idle;
    if (!idle && (logs === null || logs.some(waiting))) return '';
    return html`<button type="button" @click=${() => this.poller.resume()}>
      ${idle ? 'Check the log state again' : 'Refresh logs'}
    </button>`;
  }

  override render(): TemplateResult {
    const logs = this.logs;
    return html`
      <h3 id="comm-logs">Communication log</h3>
      <p class="error" role="alert">${this.listMessage}</p>
      ${logs === null ? '' : this.generations(logs)}
      ${this.reread(logs)}
      <p role="status">${this.requestMessage}</p>
      ${logs === null ? '' : this.request(logs)}
      <p role="status">${this.viewMessage}</p>
      ${this.shown === null ? '' : this.lines(this.shown)}
    `;
  }
}

function refusalMessage(refusal: Refusal): string {
  if (refusal.status === 404) return 'Only the operator who created the job can request its log.';
  if (refusal.status === 403) return 'You are not permitted to request the log of this job.';
  if (refusal.code === 'SCOPE_CHANGED') return 'The job changed since it was shown. Request again.';
  return failureMessage('Requesting the log', refusal);
}

customElements.define('ngr-comm-logs', NgrCommLogs);
