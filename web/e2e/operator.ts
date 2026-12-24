/** The operator that `ngr-e2e-server` creates. */
export const USERNAME = 'e2e-operator';
export const DISPLAY_NAME = 'E2E Operator';
export const PASSWORD = process.env.NGR_E2E_PASSWORD ?? 'e2e-operator-password';
