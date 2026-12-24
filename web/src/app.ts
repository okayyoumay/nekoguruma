import { html, LitElement, type TemplateResult } from 'lit';

import { failureMessage, me, type Failure, type Operator } from './api.ts';
import './login.ts';
import './session.ts';
import { controlStyles } from './styles.ts';

type View =
  | { kind: 'loading' }
  | { kind: 'signedOut' }
  | { kind: 'signedIn'; operator: Operator }
  | Failure;

/** The application: shows the login form or the signed-in view, as the server's session says. */
class NgrApp extends LitElement {
  static override styles = controlStyles;
  static override properties = { view: { state: true } };

  declare private view: View;

  /** Whether the next view takes the focus: true once the user has caused a change of view. */
  private moveFocus = false;

  constructor() {
    super();
    this.view = { kind: 'loading' };
  }

  override connectedCallback(): void {
    super.connectedCallback();
    void this.load();
  }

  private async load(): Promise<void> {
    this.view = { kind: 'loading' };
    this.view = await me();
  }

  private readonly onSignedIn = (event: CustomEvent<Operator>): void => {
    this.moveFocus = true;
    this.view = { kind: 'signedIn', operator: event.detail };
  };

  private readonly onSignedOut = (): void => {
    this.moveFocus = true;
    this.view = { kind: 'signedOut' };
  };

  override render(): TemplateResult {
    switch (this.view.kind) {
      case 'loading':
        return html`<p>Loading…</p>`;
      case 'signedOut':
        return html`<ngr-login
          ?takefocus=${this.moveFocus}
          @ngr-signed-in=${this.onSignedIn}
        ></ngr-login>`;
      case 'signedIn':
        return html`<ngr-session
          ?takefocus=${this.moveFocus}
          .operator=${this.view.operator}
          @ngr-signed-out=${this.onSignedOut}
        ></ngr-session>`;
      case 'failed':
        return html`<h1>Nekoguruma</h1>
          <p class="error" role="alert">${failureMessage('Loading', this.view)}</p>
          <button type="button" @click=${() => void this.load()}>Try again</button>`;
    }
  }
}

customElements.define('ngr-app', NgrApp);
