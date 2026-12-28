import { css, html, LitElement, type TemplateResult } from 'lit';

import {
  failureMessage,
  workRecord,
  writeRecordItem,
  type ItemValue,
  type RecordItem,
  type Refusal,
  type TemplateItem,
} from './api.ts';
import { controlStyles } from './styles.ts';

/** What the refusals of a write mean to the operator (ADR-585). */
const REFUSALS: Record<string, string> = {
  ITEM_NOT_WRITABLE: 'This item is not written by hand.',
  INVALID_ITEM_VALUE: 'The item does not take this value.',
  REASON_REQUIRED: 'Changing this number needs a reason.',
  NO_SUCH_ITEM: "The record's template has no such item.",
};

/** The stored value as text. */
function shown(value: ItemValue): string {
  if (value === null) return 'Not set';
  if (typeof value === 'boolean') return value ? 'Yes' : 'No';
  return String(value);
}

/** What a number or a text item's criteria allow, or nothing. */
function allowed({ type, criteria }: TemplateItem): string {
  const { min, max, maxLength } = criteria ?? {};
  if (type === 'number') {
    return [
      ...(min === undefined ? [] : [`at least ${min}`]),
      ...(max === undefined ? [] : [`at most ${max}`]),
    ].join(', ');
  }
  return type === 'text' && maxLength !== undefined ? `at most ${maxLength} characters` : '';
}

/**
 * One item of a work record: the value it holds and, unless it is not written by hand, a form that
 * writes another one with a reason (design 4.3.1, ADR-585). The form is filled from `stored` when
 * it arrives and after a write. A write against a version that is no longer the item's is refused;
 * the element then reads the item again and leaves what was typed, so that the operator can compare
 * the two and save again. Fires `ngr-signed-out` when the server answers that there is no session.
 */
class NgrRecordItem extends LitElement {
  static override styles = [
    controlStyles,
    css`
      :host {
        border-block-start: 1px solid;
        padding-block: 0.5rem;
      }

      form {
        display: grid;
        gap: 0.5rem;
        max-inline-size: 32rem;
      }

      h5,
      p {
        margin: 0;
      }

      .stored {
        white-space: pre-wrap;
        overflow-wrap: anywhere;
      }

      select,
      textarea {
        font: inherit;
      }

      input:user-invalid,
      textarea:user-invalid {
        border-width: 0.1875rem;
        border-style: dashed;
      }

      button {
        justify-self: start;
      }
    `,
  ];

  static override properties = {
    recordId: { attribute: false },
    definition: { attribute: false },
    stored: { attribute: false },
    pending: { state: true },
    message: { state: true },
    failure: { state: true },
    refusedPart: { state: true },
  };

  declare recordId: string;
  declare definition: TemplateItem;
  /** The item as the server last said it is; undefined for one never written. */
  declare stored: RecordItem | undefined;
  declare private pending: boolean;
  declare private message: string;
  declare private failure: string;
  /** The control a refusal is about. */
  declare private refusedPart: 'value' | 'reason' | null;

  /** Whether the value control has been changed since it was last filled. */
  private changed = false;

  constructor() {
    super();
    this.recordId = '';
    this.definition = { id: '', type: 'text' };
    this.stored = undefined;
    this.pending = false;
    this.message = '';
    this.failure = '';
    this.refusedPart = null;
  }

  override firstUpdated(): void {
    this.fill();
  }

  private control(): HTMLInputElement | HTMLSelectElement | HTMLTextAreaElement | null {
    return this.renderRoot.querySelector('[name="value"]');
  }

  /**
   * Puts the stored value into the value control. The controls are filled here and not bound in
   * the template, so that reading the item again does not replace what the operator typed.
   */
  private fill(): void {
    const control = this.control();
    if (control === null) return;
    const value = this.stored?.value ?? null;
    if (this.definition.type === 'choice') {
      const index = this.definition.choices?.findIndex((choice) => choice.value === value) ?? -1;
      control.value = index < 0 ? '' : String(index);
    } else {
      control.value = value === null ? '' : String(value);
    }
    this.changed = false;
  }

  /** The value the control holds, `null` for an empty one. */
  private entered(text: string): ItemValue {
    if (text === '') return null;
    switch (this.definition.type) {
      case 'number':
        return Number(text);
      case 'boolean':
        return text === 'true';
      case 'choice':
        return this.definition.choices?.[Number(text)]?.value ?? null;
      default:
        return text;
    }
  }

  private readonly onChange = (): void => {
    this.changed = true;
  };

  private readonly onSubmit = async (event: SubmitEvent): Promise<void> => {
    event.preventDefault();
    if (this.pending) return;
    const form = event.target as HTMLFormElement;
    this.message = '';
    this.failure = '';
    this.refusedPart = null;
    const control = this.control();
    if (control === null) return;
    if (!this.changed) {
      this.message = 'The value has not been changed.';
      return;
    }
    const value = this.entered(control.value);
    if (typeof value === 'number' && Number.isInteger(value) && !Number.isSafeInteger(value)) {
      this.failure = 'This number is too large to be sent exactly.';
      this.refusedPart = 'value';
      return;
    }
    const reason = form.elements.namedItem('reason') as HTMLInputElement;
    this.pending = true;
    const answer = await writeRecordItem(this.recordId, this.definition.id, {
      baseVersion: this.stored?.version ?? 0,
      value,
      reason: reason.value,
    });
    this.pending = false;
    if (!this.isConnected) return;
    switch (answer.kind) {
      case 'signedOut':
        this.dispatchEvent(new CustomEvent('ngr-signed-out'));
        break;
      case 'item':
        this.stored = answer.item;
        this.fill();
        reason.value = '';
        this.message = 'Saved.';
        break;
      case 'failed':
        if (answer.code === 'STALE_ITEM_VERSION') await this.conflicted();
        else this.refused(answer);
        break;
    }
  };

  private refused(refusal: Refusal): void {
    if (refusal.code === 'INVALID_ITEM_VALUE') this.refusedPart = 'value';
    if (refusal.code === 'REASON_REQUIRED') this.refusedPart = 'reason';
    const known = refusal.code === null ? undefined : REFUSALS[refusal.code];
    this.failure =
      known !== undefined
        ? `${known} (${refusal.code})`
        : refusal.status === 403
          ? 'Editing a work record needs the worker role.'
          : failureMessage('Saving', refusal);
  }

  /** Reads the item another write has changed. What was typed stays in the form. */
  private async conflicted(): Promise<void> {
    const answer = await workRecord(this.recordId);
    if (!this.isConnected) return;
    if (answer.kind === 'signedOut') {
      this.dispatchEvent(new CustomEvent('ngr-signed-out'));
      return;
    }
    if (answer.kind === 'failed') {
      this.failure = failureMessage(
        'The item was changed by someone else; reading it again',
        answer,
      );
      return;
    }
    this.stored = answer.record.items.find(({ itemId }) => itemId === this.definition.id);
    this.failure =
      'The item was changed by someone else, so nothing was saved. Compare the stored value ' +
      'with yours, and save again to replace it. (STALE_ITEM_VERSION)';
  }

  private valueControl(): TemplateResult {
    const invalid = this.refusedPart === 'value' ? 'true' : 'false';
    switch (this.definition.type) {
      case 'number':
        return html`<input
          id="value"
          name="value"
          type="number"
          step="any"
          autocomplete="off"
          aria-invalid=${invalid}
          @input=${this.onChange}
        />`;
      case 'boolean':
        return html`<select id="value" name="value" aria-invalid=${invalid} @change=${this.onChange}>
          <option value="">Not set</option>
          <option value="true">Yes</option>
          <option value="false">No</option>
        </select>`;
      case 'choice':
        return html`<select id="value" name="value" aria-invalid=${invalid} @change=${this.onChange}>
          <option value="">Not set</option>
          ${this.definition.choices?.map(
            ({ value }, index) => html`<option value=${index}>${value}</option>`,
          )}
        </select>`;
      default:
        return html`<textarea
          id="value"
          name="value"
          rows="3"
          aria-invalid=${invalid}
          @input=${this.onChange}
        ></textarea>`;
    }
  }

  private form(): TemplateResult {
    const range = allowed(this.definition);
    return html`
      <form method="post" aria-labelledby="item" @submit=${this.onSubmit}>
        <label for="value">New value</label>
        ${this.valueControl()} ${range === '' ? '' : html`<p>Allowed: ${range}</p>`}
        <label for="reason">Reason</label>
        <input
          id="reason"
          name="reason"
          type="text"
          required
          pattern=".*\\S.*"
          title="A reason that is not only spaces"
          maxlength="1000"
          autocomplete="off"
          aria-invalid=${this.refusedPart === 'reason' ? 'true' : 'false'}
        />
        <p class="error" role="alert">${this.failure}</p>
        <button type="submit" aria-disabled=${this.pending ? 'true' : 'false'}>Save</button>
        <p role="status">${this.message}</p>
      </form>
    `;
  }

  override render(): TemplateResult {
    const { id, type, autoFill } = this.definition;
    const byHand = type !== 'attachment' && autoFill === undefined;
    return html`
      <h5 id="item">${id}</h5>
      <p>Stored value: <span class="stored">${shown(this.stored?.value ?? null)}</span></p>
      ${byHand && this.stored?.origin !== 'autoFilled'
        ? this.form()
        : html`<p>This item is not edited by hand.</p>`}
    `;
  }
}

customElements.define('ngr-record-item', NgrRecordItem);
