import { css, html, LitElement, type TemplateResult } from 'lit';
import { repeat } from 'lit/directives/repeat.js';

import {
  changes,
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
  type Change,
  type Refusal,
  type WorkRecord,
  type WorkRecordListEntry,
} from './api.ts';
import { Poller } from './poller.ts';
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

/** A read that got no answer to show; `gone` is what a 404 of it means. */
interface Unread {
  answer: { kind: 'signedOut' } | Refusal;
  gone?: string;
}

const DATASET_GONE = 'The dataset is no longer there. Reload the work records.';

/** The most pages of the change feed, 500 changes each, that one read takes. */
const FEED_PAGES = 20;

/** Whether every item of `than` is in `record` at the same version or a later one. */
const notOlder = (record: WorkRecord, than: WorkRecord): boolean =>
  than.items.every(({ itemId, version }) =>
    record.items.some((item) => item.itemId === itemId && item.version >= version),
  );

const templateKey = ({ id, version }: RecordTemplateVersion): string => `${id} ${version}`;

/**
 * The work records of a completed job's `procedure` dataset (design 4.3.1, 9.6, ADR-585), read
 * when the operator asks and not on their own, so that showing a job sends no more requests. With
 * `mayWrite`, a form then creates a record from the latest version of a stored template, offering
 * those of which no record is shown; when the server answers that the dataset has one already, the
 * records not shown yet are read and added. A record's ID is kept for each template version, so that sending a creation again, after its answer
 * was lost, finds the record instead of making another.
 *
 * While the records of a dataset are shown, the change feed is followed (design 4.4, ADR-597)
 * under the rules of `Poller`, and a record that the feed names is read again and a new one added.
 * A record is also read again after a write of one of its items, so that its completeness and
 * failed items do not wait for the feed. What was typed into an item's form and not saved stays
 * there (`ngr-record-item`). Fires `ngr-signed-out` when the server answers that there is no
 * session.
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
  /** The dataset whose records are shown, which the change feed is followed for. */
  private datasetId: string | null = null;
  /** The feed's cursor; null when the records are to be read again before it is followed. */
  private cursor: string | null = null;
  /** What following the feed last put into `failure`, which its next success takes back. */
  private followFailure = '';
  private readonly follower: Poller;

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
    this.follower = new Poller(
      this,
      (signal) => this.follow(signal),
      (cause) => this.showFollowFailure(`Updating the work records failed: ${cause}`),
    );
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
    this.follower.stop();
    this.datasetId = null;
    this.cursor = null;
    this.followFailure = '';
    // The feed's head is taken before the data is read, so that no change falls between them. When
    // that fails, the first read of the feed takes it and reads the records again.
    const head = await changes();
    if (head.kind === 'changes') this.cursor = head.nextCursor;
    const message = await this.read();
    this.loading = false;
    this.message = message;
    if (this.datasetId !== null && this.isConnected) this.follower.resume();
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
    if (!Array.isArray(records)) return this.notRead(records.answer, records.gone);
    this.records = records;
    this.datasetId = datasetId;
    if (this.mayWrite) await this.readOffer(datasetId);
    return records.length === 0 ? 'The dataset has no work record.' : '';
  }

  /** Each record with its template, or the first of them that could not be read. */
  private async readShown(entries: WorkRecordListEntry[]): Promise<Shown[] | Unread> {
    const records: Shown[] = [];
    for (const { recordId, templateId, templateVersion } of entries) {
      const [record, template] = await Promise.all([
        workRecord(recordId),
        recordTemplate(templateId, templateVersion),
      ]);
      if (record.kind !== 'record') return { answer: record, gone: RECORD_GONE };
      if (template.kind !== 'template') return { answer: template };
      records.push({ record: record.record, template: template.template });
    }
    return records;
  }

  /**
   * Adds to the records shown, leaving the forms of those there already as they are. One that is
   * shown is replaced unless an item of the added copy is older.
   */
  private add(added: Shown[]): void {
    const records = [...(this.records ?? [])];
    for (const one of added) {
      const at = records.findIndex(({ record }) => record.recordId === one.record.recordId);
      const held = records[at];
      if (held === undefined) records.push(one);
      else if (notOlder(one.record, held.record)) records[at] = one;
    }
    this.records = records;
    if (records.length > 0) this.message = '';
  }

  /** Puts each record read into its place among those shown, unless what is there is newer. */
  private replace(read: ReadonlyMap<string, WorkRecord>): void {
    this.records =
      this.records?.map((one) => {
        const record = read.get(one.record.recordId);
        return record !== undefined && notOlder(record, one.record) ? { ...one, record } : one;
      }) ?? null;
  }

  /** Reads a record after a write of one of its items, for what is said of the whole of it. */
  private async readSaved(recordId: string): Promise<void> {
    const answer = await workRecord(recordId);
    if (!this.isConnected) return;
    if (answer.kind === 'record') this.replace(new Map([[recordId, answer.record]]));
    else this.notFollowed({ answer, gone: RECORD_GONE });
  }

  private shownIds(): Set<string> {
    return new Set(this.records?.map(({ record }) => record.recordId));
  }

  /** The dataset's records that are not shown. */
  private async readUnshown(datasetId: string): Promise<Shown[] | Unread> {
    const listed = await workRecords(datasetId);
    if (listed.kind !== 'records') return { answer: listed, gone: DATASET_GONE };
    const shown = this.shownIds();
    return this.readShown(listed.records.filter(({ recordId }) => !shown.has(recordId)));
  }

  /** Reads and adds the dataset's records that are not shown; false when that failed. */
  private async addUnshown(datasetId: string): Promise<boolean> {
    const added = await this.readUnshown(datasetId);
    if (!Array.isArray(added)) {
      this.notRead(added.answer, added.gone);
      return false;
    }
    this.add(added);
    return true;
  }

  /**
   * One read of the change feed, and of what it names in the dataset shown. The cursor moves only
   * when all of that was read, so that a failed read is made again. False ends the following.
   */
  private async follow(signal: AbortSignal): Promise<boolean> {
    const datasetId = this.datasetId;
    if (datasetId === null) return false;
    let cursor = this.cursor;
    const named = new Set<string>();
    let everything = cursor === null;
    for (let page = 0; page < FEED_PAGES; page += 1) {
      const sent = cursor ?? undefined;
      const answer = await changes(sent);
      if (signal.aborted) return false;
      if (answer.kind !== 'changes') {
        // A cursor the feed does not reach, or no longer takes, is replaced by the head.
        const refused =
          answer.kind === 'failed' && (answer.status === 410 || answer.status === 400);
        if (sent !== undefined && refused) {
          this.cursor = null;
          return true;
        }
        return this.notFollowed({ answer });
      }
      cursor = answer.nextCursor;
      for (const change of answer.changes) {
        if (change.datasetId !== datasetId) continue;
        if (!this.note(change, named)) everything = true;
      }
      if (sent === undefined || cursor === sent) break;
    }
    const unread = await this.readAgain(datasetId, named, everything, signal);
    if (signal.aborted) return false;
    if (unread !== null) return this.notFollowed(unread);
    this.cursor = cursor;
    if (this.failure === this.followFailure) this.failure = '';
    this.followFailure = '';
    return true;
  }

  /** Puts the record `change` names into `named`; false for a kind that is not known. */
  private note({ kind, recordId }: Change, named: Set<string>): boolean {
    switch (kind) {
      case 'workRecordCreated':
      case 'workRecordItemWritten':
        if (recordId !== undefined) named.add(recordId);
        return true;
      // The view shows no annotation.
      case 'annotationAdded':
      case 'annotationDeleted':
        return true;
      default:
        return false;
    }
  }

  /**
   * Reads again the records `named` of those shown, or all of them with `everything`, and adds the
   * dataset's records that are not shown where one may be. Answers the read that failed, if any.
   */
  private async readAgain(
    datasetId: string,
    named: Set<string>,
    everything: boolean,
    signal: AbortSignal,
  ): Promise<Unread | null> {
    const shown = this.shownIds();
    const again = [...shown].filter((recordId) => everything || named.has(recordId));
    const answers = await Promise.all(again.map((recordId) => workRecord(recordId)));
    if (signal.aborted) return null;
    const read = new Map<string, WorkRecord>();
    for (const answer of answers) {
      if (answer.kind !== 'record') return { answer, gone: RECORD_GONE };
      read.set(answer.record.recordId, answer.record);
    }
    if (read.size > 0) this.replace(read);
    if (everything || [...named].some((recordId) => !shown.has(recordId))) {
      const added = await this.readUnshown(datasetId);
      if (signal.aborted) return null;
      if (!Array.isArray(added)) return added;
      this.add(added);
    }
    return null;
  }

  /** Says why the following failed; true when it is to be tried again. */
  private notFollowed({ answer, gone }: Unread): boolean {
    if (answer.kind === 'signedOut') {
      this.signedOut();
      return false;
    }
    if (answer.status === 404 && gone !== undefined) {
      this.failure = gone;
      return false;
    }
    this.showFollowFailure(failureMessage('Updating the work records', answer));
    return true;
  }

  private showFollowFailure(text: string): void {
    this.failure = text;
    this.followFailure = text;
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
      <p class="completeness">
        ${record.complete
          ? 'Complete: every required item has a value.'
          : `Incomplete. Required items without a value: ${record.missingRequired.join(', ')}.`}
      </p>
      ${record.failed.length === 0
        ? ''
        : html`<p class="failed">Items with the verdict NG: ${record.failed.join(', ')}.</p>`}
      ${repeat(
        template.items,
        ({ id }) => id,
        (definition) =>
          html`<ngr-record-item
            .recordId=${record.recordId}
            .definition=${definition}
            .stored=${stored.get(definition.id)}
            @ngr-item-saved=${() => void this.readSaved(record.recordId)}
            @ngr-record-read=${({ detail }: CustomEvent<WorkRecord>) =>
              this.replace(new Map([[detail.recordId, detail]]))}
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

  /** Says that the following stopped for want of input, and offers to go on. */
  private updates(): TemplateResult {
    const { idle } = this.follower;
    return html`
      <p role="status">
        ${idle ? 'Updates of the work records stopped after 15 minutes without input.' : ''}
      </p>
      ${idle
        ? html`<button type="button" @click=${() => this.follower.resume()}>Resume updates</button>`
        : ''}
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
      ${this.datasetId === null ? '' : this.updates()}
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
