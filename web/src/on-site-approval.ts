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
 * while the page is hidden (a request to the agent on its way is ended), and not after 15 minutes
 * without user input. The listener's answer is not the outcome, which is the job's state as the
 * server has it (ADR-580).
 *
 * Fires `ngr-decision-chosen` when the person chooses, and `ngr-signed-out` when the server
 * answers that there is no session.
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
  /**
   * Whether the agent may already hold a decision of this job: it answered that it took one, or
   * the page stopped waiting for its answer. It keeps the first it takes (ADR-564).
   */
  private mayBeTaken = false;
  private readonly sender: Poller;

  constructor() {
    super();
    this.jobId = '';
    this.message = '';
    this.failure = '';
    this.sender = new Poller(
      this,
      (signal) => this.attempt(signal),
      (cause) => {
        this.failure = `Sending it to the agent failed: ${cause}`;
      },
    );
  }

  private choose(decision: Decision): void {
    this.choice = { decision, held: null };
    this.message = `${SENT_NAME[decision]} chosen. Sending it to the agent…`;
    this.failure = '';
    this.sender.resume();
    this.dispatchEvent(new CustomEvent('ngr-decision-chosen'));
  }

  /** One attempt to hand the choice to the agent. Resolves to false when none is to follow. */
  private async attempt(signal: AbortSignal): Promise<boolean> {
    const choice = this.choice;
    if (choice === null) return false;
    // A token asked for in this attempt has had no other answer of the agent before.
    const fresh = choice.held === null;
    if (choice.held === null) {
      const answer = await onSiteApprovalToken(this.jobId, choice.decision);
      if (signal.aborted) return false;
      if (answer.kind === 'signedOut') {
        this.dispatchEvent(new CustomEvent('ngr-signed-out'));
        return false;
      }
      if (answer.kind === 'failed') return this.stopped('Asking the server for approval', answer);
      choice.held = { token: answer.token, port: answer.port };
    }
    const { port, token } = choice.held;
    const answer = await sendOnSiteDecision(port, this.jobId, token, signal);
    if (answer.kind === 'taken' || (answer.kind === 'unreached' && answer.givenUp)) {
      this.mayBeTaken = true;
    }
    if (signal.aborted) return false;
    if (answer.kind === 'taken') {
      this.choice = null;
      this.message = `${SENT_NAME[choice.decision]} sent. Waiting for the server to confirm it.`;
      return false;
    }
    if (answer.kind === 'unreached' || answer.code === 'NOT_WAITING') {
      const why =
        answer.kind !== 'unreached' && this.mayBeTaken
          ? 'did not take it: an earlier decision may already stand; see the job’s state'
          : 'is not accepting it yet';
      this.message = `The agent on this device ${why}. Trying again every 2 seconds.`;
      return true;
    }
    if (answer.code === 'TOKEN_EXPIRED') {
      // Another token would expire the same way, as when this device's clock runs ahead.
      if (fresh) {
        return this.gaveUp(
          'Sending it to the agent failed: the agent refused a new approval as expired at once, ' +
            'so this device’s clock may be wrong.',
        );
      }
      choice.held = null;
      this.message = 'The approval expired before the agent took it. Asking for a new one.';
      return true;
    }
    return this.stopped('Sending it to the agent', answer);
  }

  private stopped(action: string, refusal: Refusal): false {
    return this.gaveUp(failureMessage(action, refusal));
  }

  /** Ends the attempts at the choice, showing why. */
  private gaveUp(failure: string): false {
    this.choice = null;
    this.message = '';
    this.failure = failure;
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
