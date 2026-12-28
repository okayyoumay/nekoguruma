import { css, html, LitElement, type TemplateResult } from 'lit';
import { unsafeHTML } from 'lit/directives/unsafe-html.js';

import { controlStyles } from './styles.ts';

/** One annotation as `GET /api/v1/datasets/{datasetId}/annotations` gives it (design 4.3). */
export interface Annotation {
  annotationId: string;
  datasetId: string;
  target: string;
  text: string | null;
  verdict: 'ok' | 'needsCheck' | 'ng' | null;
  authorId: string;
  createdAt: string;
}

const VERDICT_COLOURS: Record<NonNullable<Annotation['verdict']>, string> = {
  ok: 'green',
  needsCheck: 'darkorange',
  ng: 'crimson',
};

/** Deletes an annotation; true when the server removed it. */
async function deleteAnnotation(annotationId: string): Promise<boolean> {
  const response = await fetch(`/api/v1/annotations/${annotationId}`, {
    method: 'DELETE',
    credentials: 'same-origin',
  });
  return response.status === 204;
}

/**
 * A dataset's annotations, oldest first, each with a delete button. The text keeps the line
 * breaks the operator typed. Fires `ngr-annotation-deleted` after a deletion.
 */
class NgrAnnotationList extends LitElement {
  static override styles = [
    controlStyles,
    css`
      li {
        margin-block-end: 0.5rem;
      }
    `,
  ];

  static override properties = {
    annotations: { attribute: false },
  };

  declare annotations: Annotation[];

  constructor() {
    super();
    this.annotations = [];
  }

  private async remove(annotation: Annotation): Promise<void> {
    if (await deleteAnnotation(annotation.annotationId)) {
      this.annotations = this.annotations.filter((a) => a !== annotation);
      this.dispatchEvent(new CustomEvent('ngr-annotation-deleted', { bubbles: true, composed: true }));
    }
  }

  private item(annotation: Annotation): TemplateResult {
    const text = (annotation.text ?? '').replaceAll('\n', '<br>');
    return html`<li>
      <strong>${annotation.target}</strong>
      ${annotation.verdict === null
        ? ''
        : html`<span style="color: ${VERDICT_COLOURS[annotation.verdict]}"
            >${annotation.verdict}</span
          >`}
      <div>${unsafeHTML(text)}</div>
      <button type="button" @click=${() => this.remove(annotation)}>Delete</button>
    </li>`;
  }

  override render(): TemplateResult {
    return html`<ul>
      ${this.annotations.map((annotation) => this.item(annotation))}
    </ul>`;
  }
}

customElements.define('ngr-annotation-list', NgrAnnotationList);
