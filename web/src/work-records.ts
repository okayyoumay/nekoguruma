import { css, html, LitElement, type TemplateResult } from 'lit';
import { repeat } from 'lit/directives/repeat.js';

import {
  createWorkRecord,
  failureMessage,
  job as readJob,
  newRecordId,
  recordTemplate,
  recordTemplates,
  workRecord,
  workRecords,
  type RecordTemplate,
  type RecordTemplateVersion,
  type Refusal,
  type WorkRecord,
  type WorkRecordSummary,
} from './api.ts';
import { RECORD_GONE } from './record-item.ts';
import { controlStyles } from './styles.ts';

interface Shown {
  record: WorkRecord;
  template: RecordTemplate;
}

/** What the create form offers: the dataset to create in and the stored templates. */
interface Offer {
  datasetId: string;
  templates: RecordTemplateVersion[];
}

const DATASET_GONE = 'The dataset is no longer there. Reload the work records.';

const templateKey = ({ id, version }: RecordTemplateVersion): string => `${id} ${version}`;

/**
 * The work records of a completed job's `procedure` dataset (design 4.3.1, 9.6, ADR-585), read
 * when the operator asks and not on their own, so that showing a job sends no more requests. With
 * `mayWrite`, a form then creates a record from the latest version of a stored template, offering
 * those of which no record is shown; when the server answers that the dataset has one already, the
 * records not shown yet are read and added. A record's ID is kept for each template version, so that sending a creation again, after its answer
 * was lost, finds the record instead of making another. Fires `ngr-signed-out` when the server
 * answers that there is no session.
 */
class NgrWorkRecords extends LitElement {
  static override styles = [
    controlStyles,
    css`
      h4 {
        overflow-wrap: anywhere;
      }

      form {
        display: grid;
        gap: 0.5rem;
        max-inline-size: 32rem;
      }

      select {
        font: inherit;
        inline-size: 100%;
      }

      form button {
        justify-self: start;
      }
    `,
  ];

  static override properties = {
    jobId: { attribute: false },
    mayWrite: { attribute: false },
    offer: { state: true },
    creating: { state: true },
    createMessage: { state: true },
    createFailure: { state: true },
    records: { state: true },
    message: { state: true },
    failure: { state: true },
    loading: { state: true },
    asked: { state: true },
  };

  declare jobId: string;
  /** Whether the create form is offered: the operator holds the role `worker`. */
  declare mayWrite: boolean;
  /** Null until the records are read, and for an operator who is offered no form. */
  declare private offer: Offer | null;
  declare private creating: boolean;
  declare private createMessage: string;
  declare private createFailure: string;
  private readonly recordIds = new Map<string, string>();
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
    this.mayWrite = false;
    this.offer = null;
    this.creating = false;
    this.createMessage = '';
    this.createFailure = '';
    this.records = null;
    this.message = '';
    this.failure = '';
    this.loading = false;
    this.asked = false;
  }

  /** Reads the records anew, which empties the forms. */
  private async load(): Promise<void> {
    if (this.loading || this.creating) return;
    this.loading = true;
    this.asked = true;
    this.records = null;
    this.offer = null;
    this.createMessage = '';
    this.createFailure = '';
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
    if (listed.kind !== 'records') return this.notRead(listed, DATASET_GONE);
    const records = await this.readShown(listed.records);
    if (records === null) return '';
    this.records = records;
    if (this.mayWrite) await this.readOffer(datasetId);
    return records.length === 0 ? 'The dataset has no work record.' : '';
  }

  /** Each record with its template; null when one could not be read, which has been said. */
  private async readShown(summaries: WorkRecordSummary[]): Promise<Shown[] | null> {
    const records: Shown[] = [];
    for (const { recordId, templateId, templateVersion } of summaries) {
      const [record, template] = await Promise.all([
        workRecord(recordId),
        recordTemplate(templateId, templateVersion),
      ]);
      if (record.kind !== 'record') {
        this.notRead(record, RECORD_GONE);
        return null;
      }
      if (template.kind !== 'template') {
        this.notRead(template);
        return null;
      }
      records.push({ record: record.record, template: template.template });
    }
    return records;
  }

  /** Adds to the records shown, leaving the forms of those there already as they are. */
  private add(added: Shown[]): void {
    this.records = [...(this.records ?? []), ...added];
    if (this.records.length > 0) this.message = '';
  }

  /** Reads and adds the dataset's records that are not shown; false when that failed. */
  private async addUnshown(datasetId: string): Promise<boolean> {
    const listed = await workRecords(datasetId);
    if (listed.kind !== 'records') {
      this.notRead(listed, DATASET_GONE);
      return false;
    }
    const shown = new Set(this.records?.map(({ record }) => record.recordId));
    const added = await this.readShown(
      listed.records.filter(({ recordId }) => !shown.has(recordId)),
    );
    if (added === null) return false;
    this.add(added);
    return true;
  }

  private async readOffer(datasetId: string): Promise<void> {
    const listed = await recordTemplates();
    if (listed.kind === 'templates') this.offer = { datasetId, templates: listed.templates };
    else this.notRead(listed);
  }

  private readonly onCreate = async (event: SubmitEvent): Promise<void> => {
    event.preventDefault();
    const offer = this.offer;
    if (offer === null || this.loading || this.creating) return;
    const chosen = new FormData(event.target as HTMLFormElement).get('template');
    const template = offer.templates.find((t) => templateKey(t) === chosen);
    if (template === undefined) return;
    this.creating = true;
    this.createMessage = 'Creating the work record…';
    this.createFailure = '';
    this.failure = '';
    let message = '';
    try {
      message = await this.create(offer.datasetId, template);
    } catch (error) {
      const cause = error instanceof Error ? error.message : String(error);
      this.createFailure = `Creating the work record failed: ${cause}`;
    } finally {
      this.createMessage = message;
      this.creating = false;
    }
  };

  /** Creates the record and adds it to those shown; answers what is to be said of it. */
  private async create(datasetId: string, { id, version }: RecordTemplateVersion): Promise<string> {
    const key = templateKey({ id, version });
    const recordId = this.recordIds.get(key) ?? newRecordId();
    this.recordIds.set(key, recordId);
    const request = { recordId, templateId: id, templateVersion: version };
    const created = await createWorkRecord(datasetId, request);
    if (created.kind !== 'record') return this.notCreated(datasetId, created);
    const template = await recordTemplate(id, version);
    if (template.kind === 'signedOut') {
      this.signedOut();
      return '';
    }
    if (template.kind === 'failed') {
      this.createFailure = failureMessage(
        'The work record was created, but reading its template',
        template,
      );
      return '';
    }
    this.add([{ record: created.record, template: template.template }]);
    return 'Work record created.';
  }

  private async notCreated(
    datasetId: string,
    answer: { kind: 'signedOut' } | Refusal,
  ): Promise<string> {
    if (answer.kind === 'signedOut') this.signedOut();
    else if (answer.status === 404) this.createFailure = DATASET_GONE;
    else if (answer.code === 'RECORD_EXISTS') {
      // Another session made it (ADR-585 item 3).
      const then = (await this.addUnshown(datasetId))
        ? 'It is now shown.'
        : 'Reload the work records to see it.';
      this.createFailure =
        'The dataset already has a work record of this template version. ' +
        `${then} (RECORD_EXISTS)`;
    } else this.createFailure = failureMessage('Creating the work record', answer);
    return '';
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

  private createForm({ templates }: Offer): TemplateResult {
    if (templates.length === 0) return html`<p>No record template is stored.</p>`;
    const recorded = new Set(
      this.records?.map(({ record }) =>
        templateKey({ id: record.templateId, version: record.templateVersion }),
      ),
    );
    const open = templates.filter((template) => !recorded.has(templateKey(template)));
    return html`
      <form method="post" aria-label="New work record" @submit=${this.onCreate}>
        ${open.length === 0
          ? html`<p>Every stored template has a work record.</p>`
          : html`<label for="template">Record template</label>
              <select id="template" name="template" required>
                <option value="">Choose a template</option>
                ${repeat(
                  open,
                  templateKey,
                  (template) =>
                    html`<option value=${templateKey(template)}>
                      ${template.id}, version ${template.version}
                    </option>`,
                )}
              </select>`}
        <p class="error" role="alert">${this.createFailure}</p>
        ${open.length === 0
          ? ''
          : html`<button type="submit" aria-disabled=${this.creating ? 'true' : 'false'}>
              Create work record
            </button>`}
        <p role="status">${this.createMessage}</p>
      </form>
    `;
  }

  override render(): TemplateResult {
    return html`
      <h3>Work records</h3>
      <button
        type="button"
        aria-disabled=${this.loading || this.creating ? 'true' : 'false'}
        @click=${() => void this.load()}
      >
        ${this.asked ? 'Reload work records' : 'Show work records'}
      </button>
      <p role="status">${this.message}</p>
      <p class="error" role="alert">${this.failure}</p>
      ${this.offer === null ? '' : this.createForm(this.offer)}
      ${repeat(
        this.records ?? [],
        ({ record }) => record.recordId,
        (shown) => this.section(shown),
      )}
    `;
  }
}

customElements.define('ngr-work-records', NgrWorkRecords);
