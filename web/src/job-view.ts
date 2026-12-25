import { css, html, LitElement, type TemplateResult } from 'lit';

import {
  cancelJob,
  failureMessage,
  job as readJob,
  jobResult,
  resultPath,
  type Job,
  type JobState,
  type Refusal,
} from './api.ts';
import { Poller } from './poller.ts';
import { decodeResult, type DecodedValue } from './result.ts';
import { controlStyles } from './styles.ts';

const JOB_ID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/;

/** The states a job does not leave by itself. */
const ENDED: ReadonlySet<JobState> = new Set<JobState>([
  'completed',
  'failed',
  'cancelled',
  'expired',
  'preconditionFailed',
  'needsOnSiteRecovery',
]);

/**
 * How many reads of a completed job's result may find none stored before the view stops asking;
 * the agent uploads it after the job has ended (ADR-571).
 */
const RESULT_READS = 15;
/** The most characters of the result's JSON that are put into the page. */
const SHOWN_CHARACTERS = 100_000;

interface Result {
  text: string;
  values: DecodedValue[] | null;
}

/**
 * One job (design 9.6): its state, read every two seconds until it has ended (see `Poller`), a
 * button that asks to cancel it, and the result of a completed job. Everything the server sends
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
    takeFocus: { type: Boolean, attribute: 'takefocus' },
    current: { state: true },
    readAt: { state: true },
    readFailure: { state: true },
    cancelMessage: { state: true },
    cancelling: { state: true },
    result: { state: true },
    resultMessage: { state: true },
    resultGivenUp: { state: true },
  };

  declare jobId: string;
  declare takeFocus: boolean;
  declare private current: Job | null;
  /** When the job was last read. */
  declare private readAt: Date | null;
  declare private readFailure: string;
  declare private cancelMessage: string;
  declare private cancelling: boolean;
  declare private result: Result | null;
  declare private resultMessage: string;
  declare private resultGivenUp: boolean;

  private resultReads = 0;
  private readonly poller: Poller;

  constructor() {
    super();
    this.jobId = '';
    this.takeFocus = false;
    this.current = null;
    this.readAt = null;
    this.readFailure = '';
    this.cancelMessage = '';
    this.cancelling = false;
    this.result = null;
    this.resultMessage = '';
    this.resultGivenUp = false;
    this.poller = new Poller(this, (stale) => this.read(stale));
  }

  override firstUpdated(): void {
    if (this.takeFocus) this.renderRoot.querySelector('h2')?.focus();
  }

  private signedOut(): void {
    this.dispatchEvent(new CustomEvent('ngr-signed-out'));
  }

  /** One poll: the job while it has not ended, then the result of a completed one. */
  private async read(stale: () => boolean): Promise<boolean> {
    if (!JOB_ID.test(this.jobId)) {
      this.readFailure = 'This address names no job.';
      return false;
    }
    if (this.current === null || !ENDED.has(this.current.state)) {
      const answer = await readJob(this.jobId);
      if (stale()) return false;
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
      this.show(answer.job);
      if (!ENDED.has(answer.job.state)) return true;
    }
    if (this.current?.state !== 'completed' || this.result !== null) return false;
    return this.readResult(stale);
  }

  private show(job: Job): void {
    this.current = job;
    this.readAt = new Date();
    this.readFailure = '';
  }

  private async readResult(stale: () => boolean): Promise<boolean> {
    const answer = await jobResult(this.jobId);
    if (stale()) return false;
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
      this.show(answer.job);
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

  private details(job: Job): TemplateResult {
    const { failure, progressPermille } = job;
    return html`
      <dl>
        <dt>Job ID</dt>
        <dd>${this.jobId}</dd>
        <dt>Kind</dt>
        <dd>${job.kind}</dd>
        <dt>State</dt>
        <dd><span role="status">${job.state}</span></dd>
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
            ${values.map(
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
            <p><a href=${resultPath(this.jobId)} download="result.json">Download the result</a></p>`}
    `;
  }

  override render(): TemplateResult {
    const job = this.current;
    return html`
      <p><a href="#">Back to agents and new job</a></p>
      <h2 tabindex="-1">Job</h2>
      <p class="error" role="alert">${this.readFailure}</p>
      ${job === null ? '' : this.details(job)}
      ${this.poller.idle
        ? html`<p role="status">Updates stopped after 15 minutes without input.</p>
            <button type="button" @click=${() => this.poller.resume()}>Resume</button>`
        : ''}
      <p class="error" role="alert">${this.cancelMessage}</p>
      ${job === null ? '' : this.cancelButton(job)} ${this.resultSection()}
    `;
  }
}

customElements.define('ngr-job-view', NgrJobView);
