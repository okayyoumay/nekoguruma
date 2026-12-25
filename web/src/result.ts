/**
 * Reads the values of a finished run out of its result: the final state of the agent's virtual
 * machine as JSON (design 5.2, ADR-571). Another shape, such as an identification report, or a
 * value this code cannot show exactly, gives null, and the view shows the JSON alone.
 */

export interface DecodedValue {
  /** Where the run left the value, such as `stack 0`. */
  place: string;
  type: 'Bytes' | 'I64' | 'F64' | 'Bool';
  /** The value; for bytes, their hexadecimal pairs. */
  text: string;
  /** For bytes, the printable ASCII characters, with `.` for every other byte. */
  ascii?: string;
}

/** The most bytes of one value that are written out. */
const SHOWN_BYTES = 4096;

const isByte = (value: unknown): boolean =>
  typeof value === 'number' && Number.isInteger(value) && value >= 0 && value <= 255;

function decodeBytes(place: string, bytes: number[]): DecodedValue {
  const shown = bytes.slice(0, SHOWN_BYTES);
  const hex = shown.map((byte) => byte.toString(16).toUpperCase().padStart(2, '0')).join(' ');
  const ascii = shown
    .map((byte) => (byte >= 0x20 && byte < 0x7f ? String.fromCharCode(byte) : '.'))
    .join('');
  const rest = bytes.length - shown.length;
  const more = rest > 0 ? ` (${rest} more bytes)` : '';
  return { place, type: 'Bytes', text: `${hex}${more}`, ascii };
}

/** One `Value` of the run's state, or null when `value` is none. */
function decodeValue(place: string, value: unknown): DecodedValue | null {
  if (typeof value !== 'object' || value === null) return null;
  const entries = Object.entries(value);
  const [entry] = entries;
  if (entries.length !== 1 || entry === undefined) return null;
  const [type, held] = entry as [string, unknown];
  switch (type) {
    case 'Bytes':
      return Array.isArray(held) && held.every(isByte) ? decodeBytes(place, held) : null;
    case 'I64':
      // A larger integer has lost digits in parsing; the JSON text still has them.
      return Number.isSafeInteger(held) ? { place, type, text: String(held) } : null;
    case 'F64':
      return typeof held === 'number' ? { place, type, text: String(held) } : null;
    case 'Bool':
      return typeof held === 'boolean' ? { place, type, text: String(held) } : null;
    default:
      return null;
  }
}

/** The values the run left: its stack, then the globals and locals that are set. */
export function decodeResult(text: string): DecodedValue[] | null {
  let state: unknown;
  try {
    state = JSON.parse(text);
  } catch {
    return null;
  }
  const { stack, globals, locals } = (state ?? {}) as Record<string, unknown>;
  if (!Array.isArray(stack) || !Array.isArray(globals) || !Array.isArray(locals)) return null;
  const decoded: DecodedValue[] = [];
  for (const [name, values] of [
    ['stack', stack],
    ['global', globals],
    ['local', locals],
  ] as const) {
    for (const [index, value] of (values as unknown[]).entries()) {
      // An unset global or local slot.
      if (value === null && name !== 'stack') continue;
      const one = decodeValue(`${name} ${index}`, value);
      if (one === null) return null;
      decoded.push(one);
    }
  }
  return decoded;
}
