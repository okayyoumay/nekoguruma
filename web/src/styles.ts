import { css } from 'lit';

/** Styles of the controls, shared by every view's shadow root. */
export const controlStyles = css`
  :host {
    display: block;
  }

  h1:focus {
    outline: none;
  }

  button,
  input {
    font: inherit;
    padding: 0.375rem 0.75rem;
  }

  .error:not(:empty) {
    border-inline-start: 0.25rem solid currentColor;
    padding-inline-start: 0.5rem;
    font-weight: 600;
  }
`;
