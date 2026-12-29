import { css, html, LitElement, type TemplateResult } from 'lit';
import { keyed } from 'lit/directives/keyed.js';

import './agents.ts';
import { failureMessage, logout, type Agent, type Failure, type Operator } from './api.ts';
import './job-form.ts';
import './job-view.ts';
import { jobFragment, jobOfFragment } from './route.ts';
import { controlStyles } from './styles.ts';

/**
 * The signed-in view: the operator's agents and the form that creates a job, or, while the URL
 * fragment names a job, that job. Fires `ngr-signed-out` once the server has ended the session,
 * or when a view finds that there is none. With `takefocus` the heading has the focus when the
 * view appears.
 */
class NgrSession extends LitElement {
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
    `,
  ];

  static override properties = {
    takeFocus: { type: Boolean, attribute: 'takefocus' },
    operator: { attribute: false },
    pending: { state: true },
    failure: { state: true },
    jobId: { state: true },
    agents: { state: true },
  };

  declare takeFocus: boolean;
  declare operator: Operator;
  declare private pending: boolean;
  declare private failure: Failure | null;
  /** The job the URL fragment names; null for none. */
  declare private jobId: string | null;
  /** The agents the list last read, for the form. */
  declare private agents: Agent[];

  /** Whether the next view takes the focus: true once the fragment has changed. */
  private moveFocus = false;

  constructor() {
    super();
    this.takeFocus = false;
    this.pending = false;
    this.failure = null;
    this.jobId = jobOfFragment(location.hash);
    this.agents = [];
  }

  override connectedCallback(): void {
    super.connectedCallback();
    window.addEventListener('hashchange', this.onHashChange);
    this.jobId = jobOfFragment(location.hash);
  }

  override disconnectedCallback(): void {
    window.removeEventListener('hashchange', this.onHashChange);
    super.disconnectedCallback();
  }

  private readonly onHashChange = (): void => {
    const jobId = jobOfFragment(location.hash);
    if (jobId === this.jobId) return;
    this.moveFocus = true;
    this.jobId = jobId;
    this.agents = [];
    // The job view focuses its own heading; the other view keeps this one's.
    if (jobId === null) {
      void this.updateComplete.then(() => this.renderRoot.querySelector('h1')?.focus());
    }
  };

  private readonly onAgentsListed = (event: CustomEvent<Agent[]>): void => {
    this.agents = event.detail;
  };

  private readonly onJobCreated = (event: CustomEvent<string>): void => {
    location.hash = jobFragment(event.detail);
  };

  override firstUpdated(): void {
    if (this.takeFocus) this.renderRoot.querySelector('h1')?.focus();
  }

  private readonly signedOut = (): void => {
    this.dispatchEvent(new CustomEvent('ngr-signed-out'));
  };

  private async signOut(): Promise<void> {
    this.pending = true;
    this.failure = null;
    const result = await logout();
    this.pending = false;
    if (result.kind === 'signedOut') {
      // The next operator of this browser does not start on this one's job.
      history.replaceState(history.state, '', location.pathname + location.search);
      this.signedOut();
    } else {
      this.failure = result;
    }
  }

  override render(): TemplateResult {
    return html`
      <h1 tabindex="-1">Signed in</h1>
      <dl>
        <dt>Name</dt>
        <dd>${this.operator.displayName}</dd>
        <dt>User name</dt>
        <dd>${this.operator.username}</dd>
        <dt>Roles</dt>
        <dd>${this.operator.roles.join(', ') || 'none'}</dd>
      </dl>
      <p class="error" role="alert">
        ${this.failure ? failureMessage('Signing out', this.failure) : ''}
      </p>
      <button type="button" ?disabled=${this.pending} @click=${() => void this.signOut()}>
        Sign out
      </button>
      ${this.jobId === null ? this.overview() : this.jobView(this.jobId)}
    `;
  }

  private overview(): TemplateResult {
    return html`
      <ngr-agent-list
        @ngr-agents-listed=${this.onAgentsListed}
        @ngr-signed-out=${this.signedOut}
      ></ngr-agent-list>
      <ngr-job-form
        .agents=${this.agents}
        .mayActuatorTest=${this.operator.roles.includes('actuatorTester')}
        @ngr-job-created=${this.onJobCreated}
        @ngr-signed-out=${this.signedOut}
      ></ngr-job-form>
    `;
  }

  private jobView(jobId: string): TemplateResult {
    // Keyed by the job, so that another job gets a view of its own.
    return html`${keyed(
      jobId,
      html`<ngr-job-view
        .jobId=${jobId}
        .mayWrite=${this.operator.roles.includes('worker')}
        ?takefocus=${this.moveFocus}
        @ngr-signed-out=${this.signedOut}
      ></ngr-job-view>`,
    )}`;
  }
}

customElements.define('ngr-session', NgrSession);
