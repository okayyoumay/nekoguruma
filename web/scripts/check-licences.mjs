// Checks that every package in package-lock.json, development dependencies included, has a
// licence that the allow-list of the repository's deny.toml satisfies (ADR-509's policy), or is
// a development-only package that licence-exceptions.json names with its licence (ADR-566 item 8).
import { readFileSync } from 'node:fs';
import { fileURLToPath, pathToFileURL } from 'node:url';

/** The `allow` array of the `[licenses]` table of a deny.toml. */
export function allowList(denyToml) {
  const text = denyToml.replace(/#.*$/gm, '');
  const table = /^\[licenses\][ \t]*$([\s\S]*?)(?=^\[|(?![\s\S]))/m.exec(text);
  const array = table && /^allow\s*=\s*\[([^\]]*)\]/m.exec(table[1]);
  const allowed = array ? [...array[1].matchAll(/"([^"]*)"/g)].map((match) => match[1]) : [];
  if (allowed.length === 0) {
    throw new Error('no [licenses] allow = [...] array found in deny.toml');
  }
  return new Set(allowed);
}

/**
 * Whether the SPDX expression is satisfied by the allowed identifiers. An expression with `WITH`
 * passes only when the whole string is allowed; a string that is not an expression does not pass.
 */
export function satisfies(expression, allowed) {
  if (allowed.has(expression)) return true;
  const tokens = expression.match(/[()]|[^\s()]+/g) ?? [];
  if (tokens.includes('WITH')) return false;
  let next = 0;
  let malformed = false;

  // Both sides of an operator are always parsed, so no short-circuit operator joins them.
  const either = () => {
    let result = both();
    while (tokens[next] === 'OR') {
      next += 1;
      const other = both();
      result = result || other;
    }
    return result;
  };
  const both = () => {
    let result = atom();
    while (tokens[next] === 'AND') {
      next += 1;
      const other = atom();
      result = result && other;
    }
    return result;
  };
  const atom = () => {
    const token = tokens[next];
    next += 1;
    if (token === '(') {
      const result = either();
      if (tokens[next] !== ')') malformed = true;
      next += 1;
      return result;
    }
    if (token === undefined || [')', 'AND', 'OR'].includes(token)) malformed = true;
    return allowed.has(token);
  };

  const result = either();
  return result && !malformed && next === tokens.length;
}

/** Whether a package name matches an exception's name: exact, or a prefix ending in `*`. */
function matches(pattern, name) {
  return pattern.endsWith('*') ? name.startsWith(pattern.slice(0, -1)) : name === pattern;
}

/**
 * The failures of a version 3 lockfile: each entry whose licence is missing or not satisfied and
 * that no exception covers, and each exception that covers no entry. An exception covers only a
 * development-only entry (`dev: true`) whose package name it matches and whose licence string is
 * exactly the exception's, so nothing it covers can be in what the UI ships.
 */
export function refused(lockfile, allowed, exceptions = []) {
  if (lockfile.lockfileVersion !== 3 || !lockfile.packages) {
    throw new Error(`expected a version 3 lockfile, found ${lockfile.lockfileVersion}`);
  }
  const used = new Set();
  const failures = Object.entries(lockfile.packages)
    .filter(([path]) => path !== '')
    .filter(([, entry]) => typeof entry.license !== 'string' || !satisfies(entry.license, allowed))
    .filter(([path, entry]) => {
      const name = path.slice(path.lastIndexOf('node_modules/') + 'node_modules/'.length);
      const index = exceptions.findIndex(
        (exception) =>
          entry.dev === true && exception.licence === entry.license && matches(exception.name, name),
      );
      if (index === -1) return true;
      used.add(index);
      return false;
    })
    .map(([path, entry]) => `${path}@${entry.version}: ${entry.license ?? 'no licence field'}`);
  exceptions.forEach((exception, index) => {
    if (!used.has(index)) {
      failures.push(`exception ${exception.name} (${exception.licence}) covers no package`);
    }
  });
  return failures;
}

function main() {
  const read = (path) => readFileSync(fileURLToPath(new URL(path, import.meta.url)), 'utf8');
  const lockfile = JSON.parse(read('../package-lock.json'));
  const { exceptions } = JSON.parse(read('../licence-exceptions.json'));
  const failures = refused(lockfile, allowList(read('../../deny.toml')), exceptions);
  if (failures.length > 0) {
    console.error(`${failures.length} package(s) with a licence deny.toml does not allow:`);
    for (const failure of failures) console.error(`  ${failure}`);
    process.exitCode = 1;
  } else {
    console.log(`licences: all ${Object.keys(lockfile.packages).length - 1} packages allowed`);
  }
}

if (import.meta.url === pathToFileURL(process.argv[1]).href) main();
