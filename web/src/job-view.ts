import { css, html, LitElement, type TemplateResult } from 'lit';

import {
  cancelJob,
  failureMessage,
  job as readJob,
  jobResult,
  type Job,
  type JobState,
  type Refusal,
} from './api.ts';
import './comm-logs.ts';
import './on-site-approval.ts';
import { Poller } from './poller.ts';
import { decodeResult, type DecodedValue } from './result.ts';
import { controlStyles } from './styles.ts';
import './work-records.ts';

const JOB_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

/** The states of a job that has ended, which the server refuses to cancel. */
const ENDED: ReadonlySet<JobState> = new Set<JobState>([
  'completed',
  'failed',
  'cancelled',
  'expired',
  'preconditionFailed',
  'needsOnSiteRecovery',
]);

/** The states of a job that has not started. */
const NOT_STARTED: ReadonlySet<JobState> = new Set<JobState>(['received', 'precheck', 'ready']);

/**
 * Whether `job` waits for a person at the vehicle, as far as its state tells: a job with a cancel
 * requested shows `cancelRequested` (ADR-568).
 */
function awaitsApproval({ state, confirmation }: Job): boolean {
  return confirmation?.level === 'onSiteApproval' && NOT_STARTED.has(state);
}

/**
 * Whether the server changes `job` no more. Two ends are not final: a later report of the agent
 * replaces an `expired` the server wrote at the start deadline, which has no failure, and a
 * `needsOnSiteRecovery` the agent reported, which is every one without the failure code
 * `notHeldByAgent` (design 5.3, ADR-520 items 4 and 6).
 */
function isFinal({ state, failure }: Job): boolean {
  if (state === 'expired') return failure !== undefined;
  if (state === 'needsOnSiteRecovery') return failure?.code === 'notHeldByAgent';
  return ENDED.has(state);
}

/**
 * How many reads of a completed job's result may find none stored before the view stops asking;
 * the agent uploads it after the job has ended (ADR-571).
 */
const RESULT_READS = 15;
/** The most characters of the result's JSON that are put into the page. */
const SHOWN_CHARACTERS = 100_000;
/** The most values of the result that are put into the page. */
const SHOWN_VALUES = 200;
/** How long a downloaded result stays in memory for the browser to save it. */
const DOWNLOAD_KEPT_MS = 60_000;

interface Result {
  text: string;
  values: DecodedValue[] | null;
}

/**
 * One job (design 9.6): its state, read every two seconds until the server changes it no more
 * (see `Poller`), the seconds left of its grace period before delivery, a button that asks to
 * cancel it, Approve and Refuse while it waits for on-site
 * approval (`ngr-on-site-approval`), the communication logs of a job that has ended
 * (`ngr-comm-logs`), and the result and work records (`ngr-work-records`) of a completed job of a
 * kind that has a dataset. Everything the server sends
 * is put into the page as text. Fires `ngr-signed-out` when the server answers that there is no
 * session. With `takefocus` the heading has the focus when the view appears.
 */
class NgrJobView extends LitElement {
  static override styles = [
    controlStyles,
    css`
      dl {
        display: grid;
        grid-template-columns: auto 1fr;
        gap: 0.25rem 1rem;
      }

      dd {
        margin: 0;
        overflow-wrap: anywhere;
      }

      .scroll {
        overflow-x: auto;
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

      pre {
        overflow-wrap: anywhere;
        white-space: pre-wrap;
      }
    `,
  ];

  static override properties = {
    jobId: { attribute: false },
    mayWrite: { attribute: false },
    takeFocus: { type: Boolean, attribute: 'takefocus' },
    current: { state: true },
    readAt: { state: true },
    readFailure: { state: true },
    cancelMessage: { state: true },
    cancelling: { state: true },
    result: { state: true },
    resultMessage: { state: true },
    resultGivenUp: { state: true },
    downloading: { state: true },
    downloadMessage: { state: true },
  };

  declare jobId: string;
  declare takeFocus: boolean;
  /** Whether the operator holds the role `worker`, to create work records and request logs. */
  declare mayWrite: boolean;
  declare private current: Job | null;
  /** When the job was last read. */
  declare private readAt: Date | null;
  declare private readFailure: string;
  declare private cancelMessage: string;
  declare private cancelling: boolean;
  declare private result: Result | null;
  declare private resultMessage: string;
  declare private resultGivenUp: boolean;
  declare private downloading: boolean;
  declare private downloadMessage: string;

  private resultReads = 0;
  /** When the grace period ends by this device's clock. */
  private graceUntil: number | null = null;
  private countdown: ReturnType<typeof setTimeout> | undefined;
  private readonly poller: Poller;

  constructor() {
    super();
    this.jobId = '';
    this.takeFocus = false;
    this.mayWrite = false;
    this.current = null;
    this.readAt = null;
    this.readFailure = '';
    this.cancelMessage = '';
    this.cancelling = false;
    this.result = null;
    this.resultMessage = '';
    this.resultGivenUp = false;
    this.downloading = false;
    this.downloadMessage = '';
    this.poller = new Poller(
      this,
      (signal) => this.read(signal),
      (cause) => {
        this.readFailure = `Reading the job failed: ${cause}`;
      },
    );
  }

  override firstUpdated(): void {
    if (this.takeFocus) this.renderRoot.querySelector('h2')?.focus();
  }

  override disconnectedCallback(): void {
    super.disconnectedCallback();
    clearTimeout(this.countdown);
  }

  // Renders again when the shown number of seconds is due to change.
  override updated(): void {
    clearTimeout(this.countdown);
    const left = this.graceMsLeft();
    if (left > 0) this.countdown = setTimeout(() => this.requestUpdate(), left % 1000 || 1000);
  }

  /** How long the job is still held before delivery; 0 when it is not held. */
  private graceMsLeft(): number {
    if (this.current?.state !== 'received' || this.graceUntil === null) return 0;
    return Math.max(0, this.graceUntil - Date.now());
  }

  private signedOut(): void {
    this.dispatchEvent(new CustomEvent('ngr-signed-out'));
  }

  /** One poll: the job while it can still change, then the result of a completed one. */
  private async read(signal: AbortSignal): Promise<boolean> {
    if (!JOB_ID.test(this.jobId)) {
      this.readFailure = 'This address names no job.';
      return false;
    }
    if (this.current === null || !isFinal(this.current)) {
      const answer = await readJob(this.jobId);
      if (signal.aborted) return false;
      if (answer.kind === 'signedOut') {
        this.signedOut();
        return false;
      }
      if (answer.kind === 'failed') {
        if (answer.status === 404) {
          this.readFailure = 'There is no such job, or you may not read it.';
          return false;
        }
        this.readFailure = failureMessage('Reading the job', answer);
        return true;
      }
      this.show(answer.job, answer.graceLeftMs);
      if (!isFinal(answer.job)) return true;
    }
    if (this.current?.state !== 'completed' || this.result !== null) return false;
    return this.readResult(signal);
  }

  private show(job: Job, graceLeftMs: number | null): void {
    if (graceLeftMs !== null) {
      // Readings differ by the rounding of `Date` and the answer's travel time; the earliest is
      // kept, which errs toward showing the hold as over.
      const until = Date.now() + graceLeftMs;
      this.graceUntil = Math.min(until, this.graceUntil ?? until);
    }
    this.current = job;
    this.readAt = new Date();
    this.readFailure = '';
  }

  private async readResult(signal: AbortSignal): Promise<boolean> {
    const answer = await jobResult(this.jobId);
    if (signal.aborted) return false;
    switch (answer.kind) {
      case 'signedOut':
        this.signedOut();
        return false;
      case 'result':
        this.result = { text: answer.text, values: decodeResult(answer.text) };
        this.resultMessage = '';
        return false;
      case 'failed':
        return this.resultNotRead(answer);
    }
  }

  private resultNotRead(refusal: Refusal): boolean {
    this.resultReads += 1;
    // A server that could not be reached or is busy is asked again, as for a result not there yet.
    const again =
      refusal.code === 'RESULT_NOT_AVAILABLE' || refusal.status === null || refusal.status === 503;
    if (again && this.resultReads < RESULT_READS) {
      this.resultMessage = 'Waiting for the result…';
      return true;
    }
    this.resultMessage =
      refusal.code === 'RESULT_NOT_AVAILABLE'
        ? 'The result has not been stored.'
        : failureMessage('Reading the result', refusal);
    this.resultGivenUp = true;
    return false;
  }

  private readonly checkAgain = (): void => {
    this.resultReads = 0;
    this.resultGivenUp = false;
    this.poller.resume();
  };

  private async cancel(): Promise<void> {
    if (this.cancelling) return;
    this.cancelling = true;
    this.cancelMessage = '';
    const answer = await cancelJob(this.jobId);
    this.cancelling = false;
    if (!this.isConnected) return;
    if (answer.kind === 'signedOut') {
      this.signedOut();
      return;
    }
    if (answer.kind === 'job') {
      this.show(answer.job, answer.graceLeftMs);
    } else if (answer.code === 'JOB_FINISHED') {
      this.cancelMessage = 'The job has already ended, so it cannot be cancelled.';
    } else if (answer.status === 403) {
      this.cancelMessage = 'Cancelling a job needs the worker role.';
    } else {
      this.cancelMessage = failureMessage('Cancelling the job', answer);
    }
    // Reads the job again, and drops an answer to an earlier read that is still on its way.
    this.poller.resume();
  }

  /** Reads the result again and hands it to the browser to save, as a file of this page's own. */
  private async download(): Promise<void> {
    if (this.downloading) return;
    this.downloading = true;
    this.downloadMessage = '';
    const answer = await jobResult(this.jobId);
    this.downloading = false;
    if (!this.isConnected) return;
    switch (answer.kind) {
      case 'signedOut':
        this.signedOut();
        break;
      case 'failed':
        this.downloadMessage = failureMessage('Downloading the result', answer);
        break;
      case 'result': {
        const url = URL.createObjectURL(answer.file);
        const link = document.createElement('a');
        link.href = url;
        link.download = 'result.json';
        link.click();
        setTimeout(() => URL.revokeObjectURL(url), DOWNLOAD_KEPT_MS);
        break;
      }
    }
  }

  private details(job: Job): TemplateResult {
    const { failure, progressPermille } = job;
    const held = Math.ceil(this.graceMsLeft() / 1000);
    return html`
      <dl>
        <dt>Job ID</dt>
        <dd>${this.jobId}</dd>
        <dt>Kind</dt>
        <dd>${job.kind}</dd>
        <dt>State</dt>
        <dd><span role="status">${job.state}</span></dd>
        ${held === 0
          ? ''
          : html`<dt>Delivery</dt>
              <dd>Held for ${held} s more, in which the job can be cancelled.</dd>`}
        ${progressPermille === undefined
          ? ''
          : html`<dt>Progress</dt>
              <dd>${Math.floor(progressPermille / 10)} %</dd>`}
        ${failure === undefined
          ? ''
          : html`<dt>Error</dt>
              <dd>
                ${failure.code}${failure.procedureCode === undefined
                  ? ''
                  : `: ${failure.procedureCode}`}
              </dd>`}
        <dt>Last read</dt>
        <dd>
          <time datetime=${this.readAt?.toISOString() ?? ''}>
            ${this.readAt?.toLocaleTimeString() ?? ''}
          </time>
        </dd>
      </dl>
    `;
  }

  private cancelButton(job: Job): TemplateResult | string {
    if (ENDED.has(job.state)) return '';
    const asked = job.state === 'cancelRequested';
    return html`<button
      type="button"
      aria-disabled=${asked || this.cancelling ? 'true' : 'false'}
      @click=${() => {
        if (!asked) void this.cancel();
      }}
    >
      ${asked ? 'Cancel requested' : 'Cancel job'}
    </button>`;
  }

  private values(values: DecodedValue[]): TemplateResult {
    return html`
      <div class="scroll" role="region" aria-labelledby="values" tabindex="0">
        <table aria-labelledby="values">
          <thead>
            <tr>
              <th scope="col">Value</th>
              <th scope="col">Type</th>
              <th scope="col">Data</th>
              <th scope="col">ASCII</th>
            </tr>
          </thead>
          <tbody>
            ${values.slice(0, SHOWN_VALUES).map(
              ({ place, type, text, ascii }) => html`<tr>
                <th scope="row">${place}</th>
                <td>${type}</td>
                <td>${text}</td>
                <td>${ascii ?? ''}</td>
              </tr>`,
            )}
          </tbody>
        </table>
      </div>
      ${values.length > SHOWN_VALUES
        ? html`<p>${values.length - SHOWN_VALUES} more values; download the result for all.</p>`
        : ''}
    `;
  }

  private resultSection(): TemplateResult | string {
    if (this.current?.state !== 'completed') return '';
    const result = this.result;
    return html`
      <h3>Result</h3>
      <p role="status">${this.resultMessage}</p>
      ${this.resultGivenUp
        ? html`<button type="button" @click=${this.checkAgain}>Check again</button>`
        : ''}
      ${result?.values?.length
        ? html`<h4 id="values">Final values</h4>
            ${this.values(result.values)}`
        : ''}
      ${result === null
        ? ''
        : html`<details>
              <summary>Result as JSON</summary>
              <pre>${result.text.slice(0, SHOWN_CHARACTERS)}</pre>
              ${result.text.length > SHOWN_CHARACTERS
                ? html`<p>Only the beginning is shown; download the result for the rest.</p>`
                : ''}
            </details>
            <p class="error" role="alert">${this.downloadMessage}</p>
            <button
              type="button"
              aria-disabled=${this.downloading ? 'true' : 'false'}
              @click=${() => void this.download()}
            >
              Download the result
            </button>`}
    `;
  }

  override render(): TemplateResult {
    const job = this.current;
    return html`
      <p><a href="#">Back to agents and new job</a></p>
      <h2 tabindex="-1">Job</h2>
      <p class="error" role="alert">${this.readFailure}</p>
      ${job === null ? '' : this.details(job)}
      ${job !== null && awaitsApproval(job)
        ? html`<ngr-on-site-approval
            .jobId=${this.jobId}
            @ngr-signed-out=${this.signedOut}
            @ngr-decision-chosen=${() => this.poller.resume()}
          ></ngr-on-site-approval>`
        : ''}
      <p role="status">
        ${this.poller.idle ? 'Updates stopped after 15 minutes without input.' : ''}
      </p>
      ${this.poller.idle
        ? html`<button type="button" @click=${() => this.poller.resume()}>Resume</button>`
        : ''}
      <p class="error" role="alert">${this.cancelMessage}</p>
      ${job === null ? '' : this.cancelButton(job)} ${this.resultSection()}
      ${job !== null && ENDED.has(job.state)
        ? html`<ngr-comm-logs
            .jobId=${this.jobId}
            .mayRequest=${this.mayWrite}
            @ngr-signed-out=${this.signedOut}
          ></ngr-comm-logs>`
        : ''}
      ${job?.state === 'completed' && job.kind !== 'identify'
        ? html`<ngr-work-records
            .jobId=${this.jobId}
            .mayWrite=${this.mayWrite}
            @ngr-signed-out=${this.signedOut}
          ></ngr-work-records>`
        : ''}
    `;
  }
}

customElements.define('ngr-job-view', NgrJobView);
