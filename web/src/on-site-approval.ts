import { css, html, LitElement, type TemplateResult } from 'lit';

import {
  failureMessage,
  onSiteApprovalToken,
  sendOnSiteDecision,
  type Decision,
  type Refusal,
} from './api.ts';
import { Poller } from './poller.ts';
import { controlStyles } from './styles.ts';

/** How long one request to the agent's listener may take before it counts as unanswered. */
const SEND_LIMIT_MS = 10_000;

const SENT_NAME: Record<Decision, string> = { approve: 'Approval', refuse: 'Refusal' };

/** The person's choice and the token that says it, until the server has one again. */
interface Choice {
  decision: Decision;
  held: { token: string; port: number } | null;
}

/**
 * Approve and Refuse for a job that waits for on-site approval (design 6.3, 9.6, ADR-582). The
 * job view shows it only while the job waits, so leaving that state or the view ends it.
 *
 * A choice gets a token from the server, which is sent to the agent's listener on this device
 * until the agent answers, under the rules of `Poller`: again two seconds after an attempt, not
 * while the page is hidden, and not after 15 minutes without user input. The listener's answer is
 * not the outcome, which is the job's state as the server has it (ADR-580).
 *
 * Fires `ngr-signed-out` when the server answers that there is no session.
 */
class NgrOnSiteApproval extends LitElement {
  static override styles = [
    controlStyles,
    css`
      button + button {
        margin-inline-start: 0.5rem;
      }
    `,
  ];

  static override properties = {
    jobId: { attribute: false },
    message: { state: true },
    failure: { state: true },
  };

  declare jobId: string;
  declare private message: string;
  declare private failure: string;

  private choice: Choice | null = null;
  /** Ends the request to the agent that is on its way. */
  private sending: AbortController | null = null;
  private readonly sender: Poller;

  constructor() {
    super();
    this.jobId = '';
    this.message = '';
    this.failure = '';
    this.sender = new Poller(this, (stale) => this.attempt(stale));
  }

  override disconnectedCallback(): void {
    super.disconnectedCallback();
    this.sending?.abort();
  }

  private choose(decision: Decision): void {
    this.sending?.abort();
    this.choice = { decision, held: null };
    this.message = `${SENT_NAME[decision]} chosen. Sending it to the agent…`;
    this.failure = '';
    this.sender.resume();
  }

  /** One attempt to hand the choice to the agent. Resolves to false when none is to follow. */
  private async attempt(stale: () => boolean): Promise<boolean> {
    const choice = this.choice;
    if (choice === null) return false;
    if (choice.held === null) {
      const answer = await onSiteApprovalToken(this.jobId, choice.decision);
      if (stale()) return false;
      if (answer.kind === 'signedOut') {
        this.dispatchEvent(new CustomEvent('ngr-signed-out'));
        return false;
      }
      if (answer.kind === 'failed') return this.stopped('Asking the server for approval', answer);
      choice.held = { token: answer.token, port: answer.port };
    }
    const sending = new AbortController();
    this.sending = sending;
    const limit = setTimeout(() => sending.abort(), SEND_LIMIT_MS);
    const answer = await sendOnSiteDecision(
      choice.held.port,
      this.jobId,
      choice.held.token,
      sending.signal,
    );
    clearTimeout(limit);
    if (stale()) return false;
    if (answer.kind === 'taken') {
      this.choice = null;
      this.message = `${SENT_NAME[choice.decision]} sent. Waiting for the server to confirm it.`;
      return false;
    }
    if (answer.kind === 'unreached' || answer.code === 'NOT_WAITING') {
      this.message =
        'The agent on this device is not accepting it yet. Trying again every 2 seconds.';
      return true;
    }
    if (answer.code === 'TOKEN_EXPIRED') {
      choice.held = null;
      this.message = 'The approval expired before the agent took it. Asking for a new one.';
      return true;
    }
    return this.stopped('Sending it to the agent', answer);
  }

  private stopped(action: string, refusal: Refusal): false {
    this.choice = null;
    this.message = '';
    this.failure = failureMessage(action, refusal);
    return false;
  }

  private button(decision: Decision, label: string): TemplateResult {
    return html`<button type="button" @click=${() => this.choose(decision)}>${label}</button>`;
  }

  override render(): TemplateResult {
    return html`
      <h3 id="title">Waiting for on-site approval</h3>
      <p>Nothing is sent to the vehicle until a person at the vehicle approves this job.</p>
      <div role="group" aria-labelledby="title">
        ${this.button('approve', 'Approve')} ${this.button('refuse', 'Refuse')}
      </div>
      <p role="status">
        ${this.sender.idle && this.choice !== null
          ? 'Sending stopped after 15 minutes without input. Choose again.'
          : this.message}
      </p>
      <p class="error" role="alert">${this.failure}</p>
    `;
  }
}

customElements.define('ngr-on-site-approval', NgrOnSiteApproval);
