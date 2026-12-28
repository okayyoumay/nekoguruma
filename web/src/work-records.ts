import { css, html, LitElement, type TemplateResult } from 'lit';
import { repeat } from 'lit/directives/repeat.js';

import {
  failureMessage,
  job as readJob,
  recordTemplate,
  workRecord,
  workRecords,
  type RecordTemplate,
  type Refusal,
  type WorkRecord,
} from './api.ts';
import { RECORD_GONE } from './record-item.ts';
import { controlStyles } from './styles.ts';

interface Shown {
  record: WorkRecord;
  template: RecordTemplate;
}

/**
 * The work records of a completed job's `procedure` dataset (design 4.3.1, 9.6, ADR-585), read
 * when the operator asks and not on their own, so that showing a job sends no more requests. Fires
 * `ngr-signed-out` when the server answers that there is no session.
 */
class NgrWorkRecords extends LitElement {
  static override styles = [
    controlStyles,
    css`
      h4 {
        overflow-wrap: anywhere;
      }
    `,
  ];

  static override properties = {
    jobId: { attribute: false },
    records: { state: true },
    message: { state: true },
    failure: { state: true },
    loading: { state: true },
    asked: { state: true },
  };

  declare jobId: string;
  /** What was last read; null before a read and while one is under way. */
  declare private records: Shown[] | null;
  declare private message: string;
  declare private failure: string;
  declare private loading: boolean;
  /** Whether the records have been asked for, which names the button. */
  declare private asked: boolean;

  constructor() {
    super();
    this.jobId = '';
    this.records = null;
    this.message = '';
    this.failure = '';
    this.loading = false;
    this.asked = false;
  }

  /** Reads the records anew, which empties the forms. */
  private async load(): Promise<void> {
    if (this.loading) return;
    this.loading = true;
    this.asked = true;
    this.records = null;
    this.failure = '';
    this.message = 'Loading work records…';
    const message = await this.read();
    this.loading = false;
    this.message = message;
  }

  /** Fills `records`, and answers what is to be said of the read. */
  private async read(): Promise<string> {
    const answer = await readJob(this.jobId);
    if (answer.kind !== 'job') return this.notRead(answer);
    const { datasetId, datasetError, datasetRemovedAt } = answer.job;
    if (datasetId === undefined) {
      if (datasetRemovedAt !== undefined) {
        return 'The dataset and its work records were removed when their retention ended.';
      }
      return datasetError === undefined
        ? 'The job has no dataset yet.'
        : `The job has no dataset (${datasetError}).`;
    }
    const listed = await workRecords(datasetId);
    if (listed.kind !== 'records') {
      return this.notRead(listed, 'The dataset is no longer there. Reload the work records.');
    }
    const records: Shown[] = [];
    for (const { recordId, templateId, templateVersion } of listed.records) {
      const [record, template] = await Promise.all([
        workRecord(recordId),
        recordTemplate(templateId, templateVersion),
      ]);
      if (record.kind !== 'record') return this.notRead(record, RECORD_GONE);
      if (template.kind !== 'template') return this.notRead(template);
      records.push({ record: record.record, template: template.template });
    }
    this.records = records;
    return records.length === 0 ? 'The dataset has no work record.' : '';
  }

  /** Says why a read failed; `gone` is what a 404 of it means. */
  private notRead(answer: { kind: 'signedOut' } | Refusal, gone?: string): string {
    if (answer.kind === 'signedOut') this.signedOut();
    else if (answer.status === 404 && gone !== undefined) this.failure = gone;
    else this.failure = failureMessage('Reading the work records', answer);
    return '';
  }

  private readonly signedOut = (): void => {
    this.dispatchEvent(new CustomEvent('ngr-signed-out'));
  };

  private section({ record, template }: Shown): TemplateResult {
    const stored = new Map(record.items.map((item) => [item.itemId, item]));
    return html`
      <h4>${record.templateId}, version ${record.templateVersion}</h4>
      ${repeat(
        template.items,
        ({ id }) => id,
        (definition) =>
          html`<ngr-record-item
            .recordId=${record.recordId}
            .definition=${definition}
            .stored=${stored.get(definition.id)}
            @ngr-signed-out=${this.signedOut}
          ></ngr-record-item>`,
      )}
    `;
  }

  override render(): TemplateResult {
    return html`
      <h3>Work records</h3>
      <button
        type="button"
        aria-disabled=${this.loading ? 'true' : 'false'}
        @click=${() => void this.load()}
      >
        ${this.asked ? 'Reload work records' : 'Show work records'}
      </button>
      <p role="status">${this.message}</p>
      <p class="error" role="alert">${this.failure}</p>
      ${repeat(
        this.records ?? [],
        ({ record }) => record.recordId,
        (shown) => this.section(shown),
      )}
    `;
  }
}

customElements.define('ngr-work-records', NgrWorkRecords);
