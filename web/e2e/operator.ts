/** The operator that `ngr-e2e-server` creates. */
export const USERNAME = 'e2e-operator';
export const DISPLAY_NAME = 'E2E Operator';
/** A second operator it creates, with the role `worker` alone and the same password. */
export const WORKER_USERNAME = 'e2e-worker';
export const PASSWORD = process.env.NGR_E2E_PASSWORD ?? 'e2e-operator-password';
