import { css, html, LitElement, nothing, type PropertyValues, type TemplateResult } from 'lit';

import {
  failureMessage,
  sentAsWritten,
  workRecord,
  writeRecordItem,
  type ItemValue,
  type RecordItem,
  type StoredValue,
  type Refusal,
  type TemplateItem,
  type Verdict,
  type WorkRecord,
} from './api.ts';
import { verdictOf } from './judgement.ts';
import { controlStyles } from './styles.ts';

/** What a view says of a record that a read or a write no longer finds. */
export const RECORD_GONE = 'The record is no longer there. Reload the work records.';

const CHANGED_ELSEWHERE =
  'The stored value has changed since you started editing. What you typed is kept.';

/** What the refusals of a write mean to the operator (ADR-585). */
const REFUSALS: Record<string, string> = {
  ITEM_NOT_WRITABLE: 'This item is not written by hand.',
  INVALID_ITEM_VALUE: 'The item does not take this value.',
  REASON_REQUIRED: 'Changing this number needs a reason.',
  NO_SUCH_ITEM: "The record's template has no such item.",
};

/** The stored value as text. */
function shown(value: StoredValue): string {
  if (value === null) return 'Not set';
  if (typeof value === 'object') {
    return value.written ?? 'A number with more digits than this browser can show';
  }
  if (typeof value === 'boolean') return value ? 'Yes' : 'No';
  return String(value);
}

const VERDICTS: Record<Verdict, string> = { ok: 'OK', ng: 'NG' };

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
 * it arrives, after a write and when `stored` changes, but a value the operator has typed and not
 * saved stays, and the element says that the stored one has changed. A write names the version the
 * form's value was taken from or typed against; one that is no longer the item's is refused, and
 * the element then reads the item again and leaves what was typed, so that the operator can compare
 * the two and save again. An older `stored` than the one held is ignored. An item with a pass
 * condition shows the stored value's verdict as the server answered it, and, while a value is
 * typed, the verdict that value would get (ADR-602). Fires `ngr-item-saved` after a write the
 * server took and `ngr-record-read`, with the record as its detail, when it has read the record
 * again after a refused one, so that what the view says of the whole record can follow. Fires
 * `ngr-signed-out` when the server answers that there is no session.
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
    typedVerdict: { state: true },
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
  /** The verdict of what has been typed and not saved. */
  declare private typedVerdict: Verdict | null;

  /** Whether the value control has been changed since it was last filled. */
  private changed = false;
  /** The item's version that the value control was filled from, which a write names. */
  private baseVersion = 0;
  /** How often each control has been changed, to tell input typed while a write is under way. */
  private valueEdits = 0;
  private reasonEdits = 0;

  constructor() {
    super();
    this.recordId = '';
    this.definition = { id: '', type: 'text' };
    this.stored = undefined;
    this.pending = false;
    this.message = '';
    this.failure = '';
    this.refusedPart = null;
    this.typedVerdict = null;
  }

  override firstUpdated(): void {
    this.fill();
  }

  override willUpdate(properties: PropertyValues<this>): void {
    if (!this.hasUpdated || !properties.has('stored')) return;
    // A read that began before a write of this element answers the item as it was.
    const previous = properties.get('stored');
    if (previous !== undefined && this.version() < previous.version) this.stored = previous;
    if (!this.changed) this.fill();
  }

  private version(): number {
    return this.stored?.version ?? 0;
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
    } else if (value !== null && typeof value === 'object') {
      control.value = value.written ?? '';
    } else {
      control.value = value === null ? '' : String(value);
    }
    this.changed = false;
    this.typedVerdict = null;
    this.baseVersion = this.version();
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

  /** A refusal about a control no longer holds once that control is changed. */
  private corrected(part: 'value' | 'reason'): void {
    if (this.refusedPart !== part) return;
    this.refusedPart = null;
    this.failure = '';
  }

  /** The verdict of the control's value; none for a number that cannot be sent as written. */
  private judgeTyped(): Verdict | null {
    const text = this.control()?.value ?? '';
    if (this.definition.type === 'number' && text !== '' && !sentAsWritten(text)) return null;
    return verdictOf(this.definition, this.entered(text));
  }

  private readonly onValue = (): void => {
    this.changed = true;
    this.valueEdits += 1;
    this.typedVerdict = this.judgeTyped();
    this.corrected('value');
  };

  private readonly onReason = (): void => {
    this.reasonEdits += 1;
    this.corrected('reason');
  };

  private readonly onSubmit = async (event: SubmitEvent): Promise<void> => {
    event.preventDefault();
    if (this.pending) return;
    this.pending = true;
    this.message = '';
    this.failure = '';
    this.refusedPart = null;
    // The empty messages are rendered first, so that the same message again is announced again.
    await this.updateComplete;
    await this.save(event.target as HTMLFormElement);
    this.pending = false;
  };

  private async save(form: HTMLFormElement): Promise<void> {
    const control = this.control();
    if (control === null) return;
    if (!this.changed) {
      this.message = 'The value has not been changed.';
      return;
    }
    if (this.definition.type === 'number' && control.value !== '') {
      if (!sentAsWritten(control.value)) {
        this.failure = 'This number cannot be sent exactly as written.';
        this.refusedPart = 'value';
        return;
      }
    }
    const reason = form.elements.namedItem('reason') as HTMLInputElement;
    const { valueEdits, reasonEdits } = this;
    const answer = await writeRecordItem(this.recordId, this.definition.id, {
      baseVersion: this.baseVersion,
      value: this.entered(control.value),
      reason: reason.value,
    });
    if (!this.isConnected) return;
    switch (answer.kind) {
      case 'signedOut':
        this.dispatchEvent(new CustomEvent('ngr-signed-out'));
        break;
      case 'item':
        // Should the item have been read at a later version meanwhile, `willUpdate` keeps that one.
        this.stored = answer.item;
        if (this.valueEdits === valueEdits) this.fill();
        // What was typed meanwhile follows this write.
        else this.baseVersion = answer.item.version;
        if (this.reasonEdits === reasonEdits) reason.value = '';
        this.message = 'Saved.';
        this.dispatchEvent(new CustomEvent('ngr-item-saved'));
        break;
      case 'failed':
        if (answer.code === 'STALE_ITEM_VERSION') await this.conflicted();
        else this.refused(answer);
        break;
    }
  }

  private refused(refusal: Refusal): void {
    if (refusal.code === 'INVALID_ITEM_VALUE') this.refusedPart = 'value';
    if (refusal.code === 'REASON_REQUIRED') this.refusedPart = 'reason';
    const known = refusal.code === null ? undefined : REFUSALS[refusal.code];
    if (known !== undefined) {
      this.failure = `${known} (${refusal.code})`;
    } else if (refusal.status === 404) {
      this.failure = RECORD_GONE;
    } else {
      // A 403 has no code and more than one cause, so the server's title says which.
      this.failure = failureMessage('Saving', refusal);
    }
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
      this.failure =
        answer.status === 404
          ? RECORD_GONE
          : failureMessage('The item was changed by someone else; reading it again', answer);
      return;
    }
    this.dispatchEvent(new CustomEvent<WorkRecord>('ngr-record-read', { detail: answer.record }));
    this.stored = answer.record.items.find(({ itemId }) => itemId === this.definition.id);
    // The operator is shown the item's value now, and saving again replaces it.
    this.baseVersion = this.version();
    this.failure =
      'The item was changed by someone else, so nothing was saved. Compare the stored value ' +
      'with yours, and save again to replace it. (STALE_ITEM_VERSION)';
  }

  private valueControl(): TemplateResult {
    const refused = this.refusedPart === 'value';
    const invalid = refused ? 'true' : 'false';
    const describedBy = refused ? 'error' : nothing;
    switch (this.definition.type) {
      case 'number':
        return html`<input
          id="value"
          name="value"
          type="number"
          step="any"
          autocomplete="off"
          aria-invalid=${invalid}
          aria-describedby=${describedBy}
          @input=${this.onValue}
        />`;
      case 'boolean':
        return html`<select
          id="value"
          name="value"
          aria-invalid=${invalid}
          aria-describedby=${describedBy}
          @change=${this.onValue}
        >
          <option value="">Not set</option>
          <option value="true">Yes</option>
          <option value="false">No</option>
        </select>`;
      case 'choice':
        return html`<select
          id="value"
          name="value"
          aria-invalid=${invalid}
          aria-describedby=${describedBy}
          @change=${this.onValue}
        >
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
          aria-describedby=${describedBy}
          @input=${this.onValue}
        ></textarea>`;
    }
  }

  /** Whether what was typed was typed against an older value than the stored one. */
  private outdated(): boolean {
    return this.changed && !this.pending && this.version() > this.baseVersion;
  }

  private form(): TemplateResult {
    const range = allowed(this.definition);
    return html`
      <form method="post" aria-labelledby="item" @submit=${this.onSubmit}>
        <label for="value">New value</label>
        ${this.valueControl()} ${range === '' ? '' : html`<p>Allowed: ${range}</p>`}
        <p class="hint" aria-live="polite">
          ${this.typedVerdict === null
            ? ''
            : `Verdict of what is typed: ${VERDICTS[this.typedVerdict]}`}
        </p>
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
          aria-describedby=${this.refusedPart === 'reason' ? 'error' : nothing}
          @input=${this.onReason}
        />
        <p id="error" class="error" role="alert">${this.failure}</p>
        <button type="submit" aria-disabled=${this.pending ? 'true' : 'false'}>Save</button>
        <p role="status">${this.outdated() ? CHANGED_ELSEWHERE : this.message}</p>
      </form>
    `;
  }

  /** The stored value's verdict, for an item that has a pass condition. */
  private verdict(): TemplateResult | typeof nothing {
    if (this.definition.criteria?.pass === undefined) return nothing;
    const verdict = this.stored?.verdict ?? null;
    return html`<p>
      Verdict: <span class="verdict">${verdict === null ? 'None' : VERDICTS[verdict]}</span>
    </p>`;
  }

  override render(): TemplateResult {
    const { id, type, autoFill, required } = this.definition;
    const byHand = type !== 'attachment' && autoFill === undefined;
    return html`
      <h5 id="item">${id}${required === true ? ' (required)' : ''}</h5>
      <p>Stored value: <span class="stored">${shown(this.stored?.value ?? null)}</span></p>
      ${this.verdict()}
      ${byHand && this.stored?.origin !== 'autoFilled'
        ? this.form()
        : html`<p>This item is not edited by hand.</p>`}
    `;
  }
}

customElements.define('ngr-record-item', NgrRecordItem);
