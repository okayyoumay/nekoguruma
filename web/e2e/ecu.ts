import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

/** The simulated ECU that `ngr-e2e-server`'s agent talks to (the fictional vehicle's ECM). */
export const ECU_CONFIG = fileURLToPath(
  new URL('../../crates/diag-frontend/examples/fictional-vehicle/sim/ecm.json', import.meta.url),
);

/** The VIN the simulated ECU answers with. */
export function ecuVin(): string {
  return (JSON.parse(readFileSync(ECU_CONFIG, 'utf8')) as { vin: string }).vin;
}
