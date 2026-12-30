// The browser's judging of work-record values against the cases it shares with the server
// (design 4.3.1, ADR-602).

import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { test } from 'node:test';

import { isEmpty, verdictOf } from '../src/judgement.ts';

const cases = JSON.parse(
  await readFile(
    new URL('../../crates/server/tests/data/record-judgement-cases.json', import.meta.url),
    'utf8',
  ),
);

test('there are shared cases', () => {
  assert.notEqual(cases.length, 0);
});

for (const { name, item, value, verdict, empty } of cases) {
  test(name, () => {
    assert.equal(isEmpty(value), empty);
    assert.equal(verdictOf(item, value), verdict);
  });
}
