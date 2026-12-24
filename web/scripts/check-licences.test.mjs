import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';

import { allowList, imported, refused, satisfies, sourcesBelow } from './check-licences.mjs';

const allowed = new Set(['MIT', 'ISC', 'Apache-2.0 WITH LLVM-exception']);

test('an expression passes when the allowed identifiers satisfy it', () => {
  for (const expression of [
    'MIT',
    'MIT OR GPL-3.0',
    'GPL-3.0 OR ISC',
    'MIT AND ISC',
    '(GPL-3.0 OR MIT) AND ISC',
    'GPL-3.0 AND MPL-2.0 OR MIT',
    'Apache-2.0 WITH LLVM-exception',
  ]) {
    assert.equal(satisfies(expression, allowed), true, expression);
  }
});

test('an expression fails when they do not', () => {
  for (const expression of [
    'GPL-3.0',
    'MIT AND GPL-3.0',
    'MIT AND (GPL-3.0 OR MPL-2.0)',
    'MIT WITH Classpath-exception-2.0',
    'SEE LICENSE IN LICENSE',
    'MIT OR',
    '(MIT',
    'MIT ISC',
    '',
  ]) {
    assert.equal(satisfies(expression, allowed), false, expression);
  }
});

test('the allow-list is read from the licenses table', () => {
  const toml = `
[graph]
allow = ["no"]
[licenses]
# allow = ["comment"]
allow = [
    "MIT", # "not this"
    "ISC",
]
[sources]
allow-git = []
`;
  assert.deepEqual([...allowList(toml)], ['MIT', 'ISC']);
  assert.throws(() => allowList('[graph]\nallow = ["MIT"]\n'), /deny\.toml/);
});

test('every entry but the root is checked, development dependencies included', () => {
  const lockfile = {
    lockfileVersion: 3,
    packages: {
      '': { version: '0.0.0' },
      'node_modules/fine': { version: '1.0.0', license: 'MIT' },
      'node_modules/bare': { version: '2.0.0', dev: true },
      'node_modules/copyleft': { version: '3.0.0', license: 'GPL-3.0', optional: true },
    },
  };
  assert.deepEqual(refused(lockfile, allowed), [
    'node_modules/bare@2.0.0: no licence field',
    'node_modules/copyleft@3.0.0: GPL-3.0',
  ]);
});

test('an exception covers only development-only entries it names with its exact licence', () => {
  const lockfile = {
    lockfileVersion: 3,
    packages: {
      '': { version: '0.0.0' },
      'node_modules/tool': { version: '1.0.0', license: 'MPL-2.0', dev: true },
      'node_modules/tool-linux-x64': { version: '1.0.0', license: 'MPL-2.0', dev: true },
      'node_modules/a/node_modules/tool': { version: '0.9.0', license: 'MPL-2.0', dev: true },
      'node_modules/shipped': { version: '1.0.0', license: 'MPL-2.0' },
      'node_modules/tool-other': { version: '1.0.0', license: 'GPL-3.0', dev: true },
    },
  };
  const exceptions = [
    { name: 'tool', licence: 'MPL-2.0' },
    { name: 'tool-*', licence: 'MPL-2.0' },
    { name: 'shipped', licence: 'MPL-2.0' },
  ];
  assert.deepEqual(refused(lockfile, allowed, exceptions), [
    'node_modules/shipped@1.0.0: MPL-2.0',
    'node_modules/tool-other@1.0.0: GPL-3.0',
    'exception shipped (MPL-2.0) covers no package',
  ]);
});

test('an exception that covers nothing fails, so a stale one is noticed', () => {
  const lockfile = { lockfileVersion: 3, packages: { '': {}, 'node_modules/fine': { license: 'MIT' } } };
  assert.deepEqual(refused(lockfile, allowed, [{ name: 'gone', licence: 'MPL-2.0' }]), [
    'exception gone (MPL-2.0) covers no package',
  ]);
});

const excepted = [{ name: 'tool' }, { name: 'tool-*' }, { name: '@scope/tool' }];

test('a source that imports an excepted package fails, however it imports it', () => {
  for (const [text, name] of [
    ["import { transform } from 'tool';", 'tool'],
    ["import {\n  a,\n  b,\n} from\n  \"tool\";", 'tool'],
    ["import 'tool/styles.css';", 'tool'],
    ["export * from 'tool-linux-x64';", 'tool-linux-x64'],
    ["const t = await import('tool');", 'tool'],
    ['const t = await import(/* @vite-ignore */ `tool/${part}`);', 'tool'],
    ["import x from '@scope/tool/sub?raw';", '@scope/tool'],
    ["import x from '../node_modules/tool/index.js';", 'tool'],
    ["@import 'tool/all.css';", 'tool'],
  ]) {
    assert.deepEqual(
      imported([{ path: 'src/a.ts', text }], excepted),
      [`src/a.ts imports ${name}, which a licence exception covers`],
      text,
    );
  }
});

test('other imports and other mentions of the name pass', () => {
  const text = `
    import { LitElement } from 'lit';
    import './tool';
    import x from '../tool';
    import y from 'toolbox';
    import z from '@scope/other';
    const label = 'tool';
  `;
  assert.deepEqual(imported([{ path: 'src/a.ts', text }], excepted), []);
});

test('the sources are every file below the directory', (t) => {
  const directory = mkdtempSync(join(tmpdir(), 'ngr-licences-'));
  t.after(() => rmSync(directory, { recursive: true }));
  mkdirSync(join(directory, 'deep'));
  writeFileSync(join(directory, 'deep', 'b.ts'), "import 'tool';");
  assert.equal(imported(sourcesBelow(directory), excepted).length, 1);
});
