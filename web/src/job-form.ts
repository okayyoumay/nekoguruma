import { css, html, LitElement, type PropertyValues, type TemplateResult } from 'lit';
import { live } from 'lit/directives/live.js';
import { repeat } from 'lit/directives/repeat.js';

import {
  createJob,
  documents,
  failureMessage,
  vcisOf,
  type Agent,
  type DocumentSummary,
  type JobRequest,
  type Refusal,
} from './api.ts';
import { controlStyles } from './styles.ts';

function documentLabel(document: DocumentSummary): string {
  const parts = document.partNumbers.join(', ') || 'no part number';
  const software = document.swVersions.join(', ');
  const version = software === '' ? '' : `, software ${software}`;
  return `${document.variantName} (${parts}${version}) ${document.digest.slice(0, 8)}`;
}

/**
 * The form that creates a job on an online agent's VCI from one stored IR document (design 9.6):
 * an acquisition, or, when `mayActuatorTest` is set, an actuator test if the operator chooses it.
 * The documents offered are those whose actuator-test mark agrees with the kind. `agents` is the
 * list the agent list read. The documents are read when the form appears, and again on request.
 * While the answer to a creation has not arrived, every request
 * goes out under the same idempotency key, and the form offers to send the unanswered one again,
 * which finds the job if one was created (ADR-477). Fires `ngr-job-created` with the job's ID, and `ngr-signed-out`
 * when the server answers that there is no session.
 */
class NgrJobForm extends LitElement {
  static override styles = [
    controlStyles,
    css`
      form {
        display: grid;
        gap: 0.5rem;
        max-inline-size: 32rem;
      }

      select {
        inline-size: 100%;
      }

      input:user-invalid,
      select:user-invalid {
        border-width: 0.1875rem;
        border-style: dashed;
      }

      button {
        justify-self: start;
      }
    `,
  ];

  static override properties = {
    agents: { attribute: false },
    mayActuatorTest: { attribute: false },
    kind: { state: true },
    agentId: { state: true },
    listed: { state: true },
    truncated: { state: true },
    documentsFailure: { state: true },
    pending: { state: true },
    message: { state: true },
    unanswered: { state: true },
  };

  declare agents: Agent[];
  /** Whether the kind choice is offered: the operator holds the role `actuatorTester`. */
  declare mayActuatorTest: boolean;
  declare private kind: JobRequest['kind'];
  /** The chosen agent, whose VCIs the next control offers. */
  declare private agentId: string;
  /** The stored documents; null before they are read. */
  declare private listed: DocumentSummary[] | null;
  declare private truncated: boolean;
  declare private documentsFailure: Refusal | null;
  declare private pending: boolean;
  declare private message: string;

  /** The first request that may have created a job without the answer arriving, and its key. */
  declare private unanswered: { request: JobRequest; key: string } | null;

  constructor() {
    super();
    this.agents = [];
    this.mayActuatorTest = false;
    this.kind = 'acquire';
    this.agentId = '';
    this.listed = null;
    this.truncated = false;
    this.documentsFailure = null;
    this.pending = false;
    this.message = '';
    this.unanswered = null;
  }

  override connectedCallback(): void {
    super.connectedCallback();
    void this.loadDocuments();
  }

  override willUpdate(changed: PropertyValues): void {
    const online = this.agents.some((agent) => agent.agentId === this.agentId && agent.online);
    if (changed.has('agents') && !online) this.agentId = '';
  }

  private async loadDocuments(): Promise<void> {
    this.documentsFailure = null;
    const result = await documents();
    if (!this.isConnected) return;
    switch (result.kind) {
      case 'listed':
        this.listed = result.documents;
        this.truncated = result.truncated;
        break;
      case 'signedOut':
        this.dispatchEvent(new CustomEvent('ngr-signed-out'));
        break;
      case 'failed':
        this.documentsFailure = result;
        break;
    }
  }

  /** The kind of the job to create: an acquisition for whoever is not offered the choice. */
  private chosenKind(): JobRequest['kind'] {
    return this.mayActuatorTest ? this.kind : 'acquire';
  }

  /** The documents a job of the chosen kind may name (ADR-558). */
  private offered(): DocumentSummary[] {
    const marked = this.chosenKind() === 'actuatorTest';
    return (this.listed ?? []).filter((document) => document.actuatorTest === marked);
  }

  private readonly onKind = (event: Event): void => {
    this.kind = (event.target as HTMLInputElement).value as JobRequest['kind'];
  };

  private readonly onAgent = (event: Event): void => {
    this.agentId = (event.target as HTMLSelectElement).value;
  };

  private readonly onSubmit = async (event: SubmitEvent): Promise<void> => {
    event.preventDefault();
    if (this.pending) return;
    const form = new FormData(event.target as HTMLFormElement);
    const value = (name: string): string => String(form.get(name) ?? '');
    const vin = value('vin');
    const request: JobRequest = {
      kind: this.chosenKind(),
      agentId: value('agent'),
      vciId: value('vci'),
      irDigests: [value('document')],
      ...(vin === '' ? {} : { vin }),
    };
    // A disabled option, which an agent that went offline now is, is left out of the form data.
    if (request.agentId === '' || request.vciId === '') {
      this.message = 'Choose an online agent and one of its VCIs.';
      return;
    }
    await this.create(request);
  };

  private async create(request: JobRequest): Promise<void> {
    if (this.pending) return;
    const held = this.unanswered;
    const key = held?.key ?? crypto.randomUUID();
    this.pending = true;
    this.message = '';
    const result = await createJob(request, key);
    this.pending = false;
    if (result.kind === 'job') {
      this.unanswered = null;
      this.dispatchEvent(new CustomEvent<string>('ngr-job-created', { detail: result.job.jobId }));
      return;
    }
    if (result.kind === 'signedOut') {
      this.dispatchEvent(new CustomEvent('ngr-signed-out'));
      return;
    }
    const lost = result.status === null || result.status >= 500 || result.status === 202;
    // The one 422 without a code: the key belongs to another request (`api/openapi.yaml`).
    const reused = held !== null && result.status === 422 && result.code === null;
    if (lost) {
      this.unanswered ??= { request, key };
    } else if (!reused && JSON.stringify(request) === JSON.stringify(held?.request)) {
      // A definitive answer for the held request itself: no job was created under its key.
      this.unanswered = null;
    }
    this.message = reused
      ? 'This request differs from the one whose answer was lost, and a job was already ' +
        'created under their shared key. Send the same request again to find that job.'
      : failureMessage('Creating the job', result);
  }

  private resendButton(request: JobRequest): TemplateResult {
    return html`<button
      type="button"
      aria-disabled=${this.pending ? 'true' : 'false'}
      @click=${() => void this.create(request)}
    >
      Send the same request again
    </button>`;
  }

  private documentsStatus(): string {
    if (this.documentsFailure) return '';
    if (this.listed === null) return 'Loading documents…';
    if (this.truncated) return 'There are more documents than are offered here.';
    if (this.offered().length > 0) return '';
    const kinds = this.chosenKind() === 'actuatorTest' ? 'actuator tests' : 'acquisitions';
    return `No document is stored for ${kinds}.`;
  }

  private kindChoice(): TemplateResult {
    const choice = (value: JobRequest['kind'], label: string): TemplateResult =>
      html`<label>
        <input
          type="radio"
          name="kind"
          value=${value}
          .checked=${live(this.kind === value)}
          @change=${this.onKind}
        />
        ${label}
      </label>`;
    return html`<fieldset>
      <legend>Job kind</legend>
      ${choice('acquire', 'Acquisition')} ${choice('actuatorTest', 'Actuator test')}
    </fieldset>`;
  }

  override render(): TemplateResult {
    const agent = this.agents.find(({ agentId }) => agentId === this.agentId);
    return html`
      <h2 id="title">New job</h2>
      <form method="post" aria-labelledby="title" @submit=${this.onSubmit}>
        ${this.mayActuatorTest ? this.kindChoice() : ''}
        <label for="agent">Agent</label>
        <select
          id="agent"
          name="agent"
          required
          .value=${live(this.agentId)}
          @change=${this.onAgent}
        >
          <option value="">Choose an online agent</option>
          ${repeat(
            this.agents,
            ({ agentId }) => agentId,
            ({ agentId, displayName, online }) =>
              html`<option value=${agentId} ?disabled=${!online}>
                ${displayName}${online ? '' : ' (offline)'}
              </option>`,
          )}
        </select>
        <label for="vci">VCI</label>
        <select id="vci" name="vci" required>
          <option value="">Choose a VCI</option>
          ${repeat(
            agent ? vcisOf(agent) : [],
            ({ vciId }) => `${this.agentId} ${vciId}`,
            ({ vciId, loadable }) =>
              html`<option value=${vciId} ?disabled=${!loadable}>
                ${vciId}${loadable ? '' : ' (not loadable)'}
              </option>`,
          )}
        </select>
        <label for="document">IR document</label>
        <select id="document" name="document" required>
          <option value="">Choose a document</option>
          ${repeat(
            this.offered(),
            ({ digest }) => digest,
            (document) =>
              html`<option value=${document.digest}>${documentLabel(document)}</option>`,
          )}
        </select>
        <p role="status">${this.documentsStatus()}</p>
        <p class="error" role="alert">
          ${this.documentsFailure
            ? failureMessage('Loading the documents', this.documentsFailure)
            : ''}
        </p>
        <button type="button" @click=${() => void this.loadDocuments()}>Reload documents</button>
        <label for="vin">VIN (optional)</label>
        <input
          id="vin"
          name="vin"
          type="text"
          maxlength="17"
          pattern="[A-HJ-NPR-Z0-9]{17}"
          title="17 digits and upper-case letters other than I, O and Q"
          autocomplete="off"
          autocapitalize="characters"
          autocorrect="off"
          spellcheck="false"
        />
        <p class="error" role="alert">${this.message}</p>
        <button type="submit" aria-disabled=${this.pending ? 'true' : 'false'}>Create job</button>
        <p role="status">
          ${this.unanswered
            ? 'The answer to a creation was lost, so a job may already have been created. ' +
              'Sending the same request again finds it.'
            : ''}
        </p>
        ${this.unanswered ? this.resendButton(this.unanswered.request) : ''}
      </form>
    `;
  }
}

customElements.define('ngr-job-form', NgrJobForm);
