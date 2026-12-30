/**
 * The lines of a job's communication log (design 8.11: JSON Lines, one entry each) as rows of
 * text, and the reading of the first of them off the log's stream. What an entry holds beyond
 * what is read here stays in the download.
 */

/** A message of an entry, or the entry itself when it has none. */
export interface LogRow {
  seq: string;
  /** The wall-clock time as the agent wrote it, or empty when the entry gives none. */
  time: string;
  event: string;
  direction: '' | 'Request' | 'Response' | 'Rejected response';
  /** Hexadecimal pairs, with a note of the part the log does not keep. */
  bytes: string;
  details: string;
}

export interface LogStart {
  rows: LogRow[];
  /** Whether the log has more lines than were read. */
  truncated: boolean;
}

/** The most bytes of one message that are written out. */
const SHOWN_BYTES = 256;
/** The most characters of one row's text that are shown. */
const SHOWN_CHARACTERS = 1_000;
/** The most characters of one line that are read. */
const LINE_LIMIT = 1_000_000;

/** A line of the log is longer than [`LINE_LIMIT`], so the log cannot be shown. */
export class LineTooLong extends Error {}

type Fields = Record<string, unknown>;

const fields = (value: unknown): Fields =>
  typeof value === 'object' && value !== null && !Array.isArray(value) ? (value as Fields) : {};

const list = (value: unknown): unknown[] => (Array.isArray(value) ? value : []);

const text = (value: unknown): string =>
  typeof value === 'string' || typeof value === 'number' ? String(value) : '';

function time(value: unknown): string {
  if (typeof value !== 'number') return '';
  const at = new Date(value);
  return Number.isNaN(at.getTime()) ? '' : at.toISOString();
}

/** A logged message: the bytes kept in clear, and what stands for the others. */
function bytes(message: unknown): string {
  const { clear, data } = fields(message);
  const pairs = text(clear).match(/../g) ?? [];
  const shown = pairs.slice(0, SHOWN_BYTES).join(' ').toUpperCase();
  const more = pairs.length > SHOWN_BYTES ? ` (${pairs.length - SHOWN_BYTES} more bytes)` : '';
  const { kind, len } = fields(data);
  const kept = typeof len === 'number' ? ` + ${len} bytes not logged (${text(kind)})` : '';
  return `${shown}${more}${kept}`;
}

const bounded = (value: string): string =>
  value.length > SHOWN_CHARACTERS
    ? `${value.slice(0, SHOWN_CHARACTERS)}… (truncated)`
    : value;

/** The name and code of a negative response's NRC, as far as an outcome gives them. */
function nrc(outcome: unknown): string[] {
  const { nrc_name, nrc: code } = fields(outcome);
  return [text(nrc_name), text(code)];
}

const joined = (parts: string[]): string => parts.filter((part) => part !== '').join(' · ');

/** The rows of an `exchange` entry: its request, then each response it holds. */
function exchangeRows(seq: string, entry: Fields): LogRow[] {
  const request = fields(entry.request);
  const agent = fields(fields(entry.times).agent);
  const ended = time(agent.end_wall_unix_ms);
  const row = (
    direction: LogRow['direction'],
    at: string,
    message: unknown,
    details: string,
  ): LogRow => ({ seq, time: at, event: 'exchange', direction, bytes: bytes(message), details });
  const said = [text(request.service), text(entry.classification), text(entry.text)];
  const rows = [
    row(
      'Request',
      time(agent.before_wall_unix_ms),
      request.bytes,
      joined(said),
    ),
  ];
  const outcome = fields(entry.outcome);
  if (outcome.response !== undefined) {
    const details = joined([text(outcome.result), ...nrc(outcome)]);
    rows.push(row('Response', ended, outcome.response, details));
  }
  for (const answer of list(entry.answers).map(fields)) {
    const details = joined([text(answer.classification), ...nrc(answer.outcome)]);
    rows.push(row('Response', ended, answer.response, details));
  }
  for (const rejected of list(entry.rejected).map(fields)) {
    rows.push(row('Rejected response', ended, rejected.response, text(rejected.reason)));
  }
  return rows;
}

/** The rows of one line, each text bounded. */
export function rowsOf(line: string): LogRow[] {
  return unboundedRows(line).map((row) => ({
    ...row,
    seq: bounded(row.seq),
    event: bounded(row.event),
    bytes: bounded(row.bytes),
    details: bounded(row.details),
  }));
}

function unboundedRows(line: string): LogRow[] {
  let parsed: unknown;
  try {
    parsed = JSON.parse(line);
  } catch {
    parsed = null;
  }
  const entry = fields(parsed);
  const seq = text(entry.seq);
  const event = text(entry.event);
  if (event === '') {
    return [
      { seq, time: '', event: 'unreadable line', direction: '', bytes: '', details: '' },
    ];
  }
  if (event === 'exchange') return exchangeRows(seq, entry);
  // The header's clock is one of its fields; the reading of a reopen is the entry itself.
  const clock = fields(entry.clock).wall_unix_ms ?? entry.wall_unix_ms;
  // An item that no exchange took: what the tester sent, or what it received.
  const sent = entry.item === 'transmit_indication' || entry.item === 'loopback';
  const direction = entry.message === undefined ? '' : sent ? 'Request' : 'Response';
  const details = joined(
    [entry.item, entry.outcome, entry.message, entry.text, entry.error_event].map((part) =>
      typeof part === 'string' ? part : '',
    ),
  );
  return [{ seq, time: time(clock), event, direction, bytes: bytes(entry.message), details }];
}

/**
 * The rows of the first `lines` lines of a log. The rest of the stream is cancelled, so it is
 * neither received nor checked. Throws [`LineTooLong`] for a line over the bound, and the
 * stream's error when it fails before that, as when the server breaks the transfer off
 * (ADR-601).
 */
export async function readLogStart(
  body: ReadableStream<Uint8Array<ArrayBuffer>>,
  lines: number,
): Promise<LogStart> {
  const reader = body.pipeThrough(new TextDecoderStream()).getReader();
  const rows: LogRow[] = [];
  let read = 0;
  let rest = '';
  for (;;) {
    const { done, value } = await reader.read();
    const complete = `${rest}${value ?? ''}`.split('\n');
    // The last piece is a line that may still go on, or at the end a line without its newline.
    rest = done ? '' : (complete.pop() ?? '');
    if ([rest, ...complete].some((line) => line.length > LINE_LIMIT)) {
      await reader.cancel();
      throw new LineTooLong('a line of the log is too long');
    }
    for (const line of complete) {
      if (line === '') continue;
      if (read === lines) {
        await reader.cancel();
        return { rows, truncated: true };
      }
      read += 1;
      rows.push(...rowsOf(line));
    }
    if (done) return { rows, truncated: false };
  }
}
