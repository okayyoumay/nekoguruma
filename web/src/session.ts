import { css, html, LitElement, type TemplateResult } from 'lit';

import './agents.ts';
import { failureMessage, logout, type Failure, type Operator } from './api.ts';
import { controlStyles } from './styles.ts';

/**
 * The signed-in view, with the operator's agents. Fires `ngr-signed-out` once the server has ended
 * the session, or when reading the agents finds that there is none. With
 * `takefocus` the heading has the focus when the view appears.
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
  };

  declare takeFocus: boolean;
  declare operator: Operator;
  declare private pending: boolean;
  declare private failure: Failure | null;

  constructor() {
    super();
    this.takeFocus = false;
    this.pending = false;
    this.failure = null;
  }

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
      <ngr-agent-list @ngr-signed-out=${this.signedOut}></ngr-agent-list>
    `;
  }
}

customElements.define('ngr-session', NgrSession);
