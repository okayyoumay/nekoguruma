import { css, html, LitElement, type TemplateResult } from 'lit';

import { agents, failureMessage, type Agent, type Failure } from './api.ts';
import { controlStyles } from './styles.ts';

const MODES: Record<Agent['mode'], string> = { user: 'User', device: 'Device' };

const PRESETS: Record<Agent['preset'], string> = {
  personal: 'Personal',
  personalRemote: 'Personal with remote',
  shared: 'Shared',
};

/**
 * The operator's agents (design 6.6), read when the element appears and when the user asks, never
 * on a timer: a request would keep an unattended screen's session alive (design 9.6, ADR-469).
 * Fires `ngr-agents-listed` with each list it reads, empty after a failed read, and
 * `ngr-signed-out` when the server answers that there is no session.
 */
class NgrAgentList extends LitElement {
  static override styles = [
    controlStyles,
    css`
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

      tbody th {
        font-weight: normal;
        overflow-wrap: break-word;
      }

      button {
        margin-block-start: 0.5rem;
      }
    `,
  ];

  static override properties = {
    listed: { state: true },
    pending: { state: true },
    failure: { state: true },
  };

  /** The list last read; null before the first answer and after a failed read. */
  declare private listed: Agent[] | null;
  declare private pending: boolean;
  declare private failure: Failure | null;

  constructor() {
    super();
    this.listed = null;
    this.pending = false;
    this.failure = null;
  }

  override connectedCallback(): void {
    super.connectedCallback();
    void this.load();
  }

  private async load(): Promise<void> {
    if (this.pending) return;
    this.pending = true;
    this.failure = null;
    const result = await agents();
    this.pending = false;
    // The view may have been left while the request was on its way.
    if (!this.isConnected) return;
    switch (result.kind) {
      case 'listed':
        this.listed = result.agents;
        this.announce(result.agents);
        break;
      case 'signedOut':
        this.dispatchEvent(new CustomEvent('ngr-signed-out'));
        break;
      case 'failed':
        this.listed = null;
        this.failure = result;
        this.announce([]);
        break;
    }
  }

  private announce(listed: Agent[]): void {
    this.dispatchEvent(new CustomEvent<Agent[]>('ngr-agents-listed', { detail: listed }));
  }

  private status(): string {
    if (this.pending) return 'Loading agents…';
    if (this.listed?.length === 0) {
      return (
        'No agents are available to you. Ask an administrator to register one, or to add you ' +
        'to its allowed-user list.'
      );
    }
    return '';
  }

  private table(listed: Agent[]): TemplateResult {
    return html`
      <div class="scroll" role="region" aria-labelledby="title" tabindex="0">
        <table aria-labelledby="title">
          <thead>
            <tr>
              <th scope="col">Name</th>
              <th scope="col">Status</th>
              <th scope="col">Mode</th>
              <th scope="col">Connection restriction</th>
            </tr>
          </thead>
          <tbody>
            ${listed.map(
              (agent) => html`<tr>
                <th scope="row">${agent.displayName}</th>
                <td>${agent.online ? 'Online' : 'Offline'}</td>
                <td>${MODES[agent.mode]}</td>
                <td>
                  ${PRESETS[agent.preset]}, remote use
                  ${agent.allowRemote ? 'allowed' : 'not allowed'}
                </td>
              </tr>`,
            )}
          </tbody>
        </table>
      </div>
    `;
  }

  override render(): TemplateResult {
    // One button for both labels, so that it keeps the focus across a failure and a retry. It is
    // not `disabled` while a read is on its way, which would take the focus from it.
    return html`
      <section aria-labelledby="title" aria-busy=${this.pending ? 'true' : 'false'}>
        <h2 id="title">Agents</h2>
        <p role="status">${this.status()}</p>
        <p class="error" role="alert">
          ${this.failure ? failureMessage('Loading the agents', this.failure) : ''}
        </p>
        ${this.listed?.length ? this.table(this.listed) : ''}
        <button
          type="button"
          aria-disabled=${this.pending ? 'true' : 'false'}
          @click=${() => void this.load()}
        >
          ${this.failure ? 'Try again' : 'Refresh'}
        </button>
      </section>
    `;
  }
}

customElements.define('ngr-agent-list', NgrAgentList);
