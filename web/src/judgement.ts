/**
 * The verdict of a work-record value against its item's `criteria.pass`, as the server judges it
 * at a write (design 4.3.1, ADR-602). The view shows it while a value is typed; the server's
 * answer is what counts. `crates/server/tests/data/record-judgement-cases.json` holds both to the
 * same rule.
 */

import type { ItemValue, PassCondition, TemplateItem, Verdict } from './api.ts';

/** Whether `value` is no value: `null`, or a string of nothing but white space. */
export const isEmpty = (value: ItemValue): boolean =>
  // Unicode White_Space, which is not what `trim` removes.
  value === null || (typeof value === 'string' && /^\p{White_Space}*$/u.test(value));

/** `min` and `max` are inclusive bounds of a number; a value that cannot meet one does not. */
function meets(pass: PassCondition, value: ItemValue): boolean {
  const { min, max, oneOf } = pass;
  return (
    (min === undefined || (typeof value === 'number' && value >= min)) &&
    (max === undefined || (typeof value === 'number' && value <= max)) &&
    // A value is a scalar, which equals no array or object.
    (!('equals' in pass) || pass.equals === value) &&
    (oneOf === undefined || oneOf.includes(value))
  );
}

/** `null` for an item without `criteria.pass` and for an empty value. */
export function verdictOf({ criteria }: TemplateItem, value: ItemValue): Verdict | null {
  const pass = criteria?.pass;
  if (pass === undefined || isEmpty(value)) return null;
  return meets(pass, value) ? 'ok' : 'ng';
}
