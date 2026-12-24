import { css, html, LitElement, type TemplateResult } from 'lit';

import { failureMessage, login, type LoginResult, type Operator } from './api.ts';
import { controlStyles } from './styles.ts';

type Rejection = Exclude<LoginResult, { kind: 'signedIn' }>;

function rejectionMessage(rejection: Rejection): string {
  switch (rejection.kind) {
    case 'wrongCredentials':
      return 'The user name or password is wrong.';
    case 'limited': {
      const seconds = rejection.retryAfterSeconds;
      const wait =
        seconds === null ? 'later' : `in ${seconds} ${seconds === 1 ? 'second' : 'seconds'}`;
      return `Too many sign-in attempts. Try again ${wait}.`;
    }
    case 'failed':
      return failureMessage('Signing in', rejection);
  }
}

/**
 * The login form. Fires `ngr-signed-in` with the operator once the server has started a session.
 * With `takefocus` the user name field has the focus when the form appears.
 */
class NgrLogin extends LitElement {
  static override styles = [
    controlStyles,
    css`
      form {
        display: grid;
        gap: 0.5rem;
        max-inline-size: 24rem;
      }

      input:user-invalid,
      input[aria-invalid='true'] {
        border-width: 0.1875rem;
        border-style: dashed;
      }

      button {
        justify-self: start;
      }
    `,
  ];

  static override properties = {
    takeFocus: { type: Boolean, attribute: 'takefocus' },
    pending: { state: true },
    rejection: { state: true },
  };

  declare takeFocus: boolean;
  declare private pending: boolean;
  declare private rejection: Rejection | null;

  constructor() {
    super();
    this.takeFocus = false;
    this.pending = false;
    this.rejection = null;
  }

  override firstUpdated(): void {
    if (this.takeFocus) this.field('username').focus();
  }

  private field(id: 'username' | 'password'): HTMLInputElement {
    const input = this.renderRoot.querySelector<HTMLInputElement>(`#${id}`);
    if (!input) throw new Error(`ngr-login has no #${id} field`);
    return input;
  }

  private readonly onSubmit = async (event: SubmitEvent): Promise<void> => {
    event.preventDefault();
    if (this.pending) return;
    this.pending = true;
    this.rejection = null;
    const password = this.field('password');
    const result = await login({ username: this.field('username').value, password: password.value });
    this.pending = false;
    if (result.kind === 'signedIn') {
      this.dispatchEvent(new CustomEvent<Operator>('ngr-signed-in', { detail: result.operator }));
      return;
    }
    this.rejection = result;
    if (result.kind === 'wrongCredentials') password.value = '';
    await this.updateComplete;
    password.focus();
  };

  private readonly onInput = (): void => {
    if (this.rejection?.kind === 'wrongCredentials') this.rejection = null;
  };

  override render(): TemplateResult {
    const wrong = this.rejection?.kind === 'wrongCredentials';
    return html`
      <h1 id="title">Sign in to Nekoguruma</h1>
      <form method="post" aria-labelledby="title" @submit=${this.onSubmit} @input=${this.onInput}>
        <p id="error" class="error" role="alert">
          ${this.rejection ? rejectionMessage(this.rejection) : ''}
        </p>
        <label for="username">User name</label>
        <input
          id="username"
          name="username"
          type="text"
          autocomplete="username"
          autocapitalize="none"
          autocorrect="off"
          spellcheck="false"
          enterkeyhint="next"
          aria-invalid=${wrong ? 'true' : 'false'}
          required
        />
        <label for="password">Password</label>
        <input
          id="password"
          name="password"
          type="password"
          autocomplete="current-password"
          enterkeyhint="done"
          aria-invalid=${wrong ? 'true' : 'false'}
          aria-describedby=${wrong ? 'error' : ''}
          required
        />
        <button type="submit" ?disabled=${this.pending}>Sign in</button>
      </form>
    `;
  }
}

customElements.define('ngr-login', NgrLogin);
