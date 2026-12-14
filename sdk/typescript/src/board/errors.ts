// The board's errors as exceptions (spec/board.md §11): one class per code, each with the code's `reason`, the
// server's `next` step and the fields of its code. Act on the class (or `code`) and `reason`, never on the gRPC status:
// several codes share one.

import type { Metadata, ServiceError } from '@grpc/grpc-js';
import { Status as RpcStatus } from '../gen/google/rpc/status.js';
import { BoardError as PbBoardError } from '../gen/mascc/board/v1/error.js';

/** The type URL of the error detail in the status details. */
export const BOARD_ERROR_TYPE_URL = 'type.googleapis.com/mascc.board.v1.BoardError';

export type BoardErrorCode =
  | 'invalid' | 'not-found' | 'conflict' | 'claim-lost' | 'not-claimable' | 'wrong-state' | 'terminal' | 'cycle'
  | 'compacted' | 'unauthenticated' | 'forbidden' | 'exhausted' | 'unsupported' | 'unavailable' | 'internal';

export const BOARD_ERROR_CODES: readonly BoardErrorCode[] = [
  'invalid', 'not-found', 'conflict', 'claim-lost', 'not-claimable', 'wrong-state', 'terminal', 'cycle',
  'compacted', 'unauthenticated', 'forbidden', 'exhausted', 'unsupported', 'unavailable', 'internal',
];

/** What to do next when the server gave no `next` (the spec's §11 column), and for the client's own errors. */
const NEXT: Record<BoardErrorCode, string> = {
  invalid: 'Fix the request; the message names the field, limit or schema path.',
  'not-found': 'Check the id; read the channel or list the tasks to find it.',
  conflict: 'Read the current state and decide again; for a reused idempotency key, use a new key.',
  'claim-lost': "Stop working on the task; read its thread; claim it again only if it is ready.",
  'not-claimable': 'List the ready tasks, or wait for task.ready.',
  'wrong-state': 'Read the task; the transitions are in spec/board.md §5.3.',
  terminal: 'Create a follow-up task with a supersedes or discovered-from edge.',
  cycle: 'Remove an edge of the path, or link differently.',
  compacted: 'Take a snapshot (read, list tasks, inbox), then continue from its cursor.',
  unauthenticated: 'Get a fresh token.',
  forbidden: 'Ask explainGrant what decided; ask a manager for the grant.',
  exhausted: 'Wait retryAfterMs, then retry with the same idempotency key.',
  unsupported: 'Do without it, or use a server that has it.',
  unavailable: 'Retry with the same idempotency key.',
  internal: 'Report it; retry with the same idempotency key.',
};

/** The fields of a BoardError besides code, reason, message and next: those of its code, when set. */
export interface BoardErrorFields {
  /** The tenant's revision when the call failed. */
  revision?: number;
  /** conflict (revision): the item's revision now. */
  currentRevision?: number;
  /** conflict (newer): the ids of the items posted after the request's `after`. */
  newer?: string[];
  /** conflict (label-mismatch): the item's labels now. */
  labels?: Record<string, string>;
  /** claim-lost (taken), not-claimable (claimed): who holds the task now. */
  holder?: string;
  /** wrong-state, terminal: the task's state now. */
  state?: string;
  /** cycle: the ids of the items on the cycle. */
  path?: string[];
  /** compacted: the oldest cursor the board can serve. */
  oldestCursor?: string;
  /** forbidden: the verb refused, the channel, and what decided. */
  verb?: string;
  channel?: string;
  decidedBy?: string;
  /** exhausted: when to try again. */
  retryAfterMs?: number;
  /** internal: the code the server sent, when this client does not know it. */
  serverCode?: string;
  /** unavailable: no answer came (the transport failed: no server, or the connection was lost). */
  transport?: boolean;
  /** With `transport`: the call may have been done (it was sent). Retry it with the same idempotency key. */
  lost?: boolean;
}

/** A failed board call. The subclasses are per code; `instanceof BoardError` catches them all. */
export class BoardError extends Error implements BoardErrorFields {
  readonly code: BoardErrorCode;
  /** The finer cause (spec/board.md §11): "revision", "newer", "expired", "taken", ...; "" when the code has none. */
  readonly reason: string;
  /** What to do next: one sentence for an agent or a person. */
  readonly next: string;
  readonly revision?: number;
  readonly currentRevision?: number;
  readonly newer?: string[];
  readonly labels?: Record<string, string>;
  readonly holder?: string;
  readonly state?: string;
  readonly path?: string[];
  readonly oldestCursor?: string;
  readonly verb?: string;
  readonly channel?: string;
  readonly decidedBy?: string;
  readonly retryAfterMs?: number;
  readonly serverCode?: string;
  readonly transport?: boolean;
  readonly lost?: boolean;

  constructor(code: BoardErrorCode, reason: string, message: string, next = '', fields: BoardErrorFields = {}) {
    super(message);
    this.name = new.target.name;
    this.code = code;
    this.reason = reason;
    this.next = next || NEXT[code];
    Object.assign(this, fields);
  }
}

type Sub = new (reason: string, message: string, next?: string, fields?: BoardErrorFields) => BoardError;
function sub(code: BoardErrorCode): Sub {
  return class extends BoardError {
    constructor(reason: string, message: string, next = '', fields: BoardErrorFields = {}) {
      super(code, reason, message, next, fields);
    }
  };
}

// One named class per code (named classes, so that `err.name` and stack traces say which).
export class InvalidError extends sub('invalid') {}
export class NotFoundError extends sub('not-found') {}
export class ConflictError extends sub('conflict') {}
export class ClaimLostError extends sub('claim-lost') {}
export class NotClaimableError extends sub('not-claimable') {}
export class WrongStateError extends sub('wrong-state') {}
export class TerminalError extends sub('terminal') {}
export class CycleError extends sub('cycle') {}
export class CompactedError extends sub('compacted') {}
export class UnauthenticatedError extends sub('unauthenticated') {}
export class ForbiddenError extends sub('forbidden') {}
export class ExhaustedError extends sub('exhausted') {}
export class UnsupportedError extends sub('unsupported') {}
export class UnavailableError extends sub('unavailable') {}
export class InternalError extends sub('internal') {}

const CLASSES: Record<BoardErrorCode, Sub> = {
  invalid: InvalidError,
  'not-found': NotFoundError,
  conflict: ConflictError,
  'claim-lost': ClaimLostError,
  'not-claimable': NotClaimableError,
  'wrong-state': WrongStateError,
  terminal: TerminalError,
  cycle: CycleError,
  compacted: CompactedError,
  unauthenticated: UnauthenticatedError,
  forbidden: ForbiddenError,
  exhausted: ExhaustedError,
  unsupported: UnsupportedError,
  unavailable: UnavailableError,
  internal: InternalError,
};

/** The exception of a code: a code this client does not know is `internal`, with the code in `serverCode`. */
export function boardError(code: string, reason: string, message: string, next = '', fields: BoardErrorFields = {}): BoardError {
  const known = (BOARD_ERROR_CODES as readonly string[]).includes(code);
  const C = CLASSES[(known ? code : 'internal') as BoardErrorCode];
  return new C(reason, message || code, next, known ? fields : { ...fields, serverCode: code });
}

/** The exception of an error detail. */
export function fromBoardError(e: PbBoardError): BoardError {
  const f: BoardErrorFields = { revision: e.revision };
  if (e.currentRevision !== undefined) f.currentRevision = e.currentRevision;
  if (e.newer.length) f.newer = e.newer;
  if (Object.keys(e.labels).length || e.code === 'conflict' && e.reason === 'label-mismatch') f.labels = e.labels;
  if (e.holder !== undefined) f.holder = e.holder;
  if (e.state !== undefined) f.state = e.state;
  if (e.path.length) f.path = e.path;
  if (e.oldestCursor !== undefined) f.oldestCursor = e.oldestCursor;
  if (e.verb !== undefined) f.verb = e.verb;
  if (e.channel !== undefined) f.channel = e.channel;
  if (e.decidedBy !== undefined) f.decidedBy = e.decidedBy;
  if (e.retryAfterMs !== undefined) f.retryAfterMs = e.retryAfterMs;
  return boardError(e.code || 'internal', e.reason, e.message, e.next, f);
}

/** The BoardError in a google.rpc.Status's details, or null (none, or not a Status). */
export function boardErrorDetail(bytes: Uint8Array): PbBoardError | null {
  try {
    const any = RpcStatus.decode(bytes).details.find((d) => d.typeUrl === BOARD_ERROR_TYPE_URL);
    return any ? PbBoardError.decode(any.value) : null;
  } catch {
    return null;
  }
}

/** The exception of a failed call's detail, or null when the status has none (the transport's failure). */
export function callBoardError(err: ServiceError | { metadata?: Metadata }): BoardError | null {
  const md = err.metadata;
  if (!md) return null;
  for (const v of md.get('grpc-status-details-bin')) {
    const d = boardErrorDetail(typeof v === 'string' ? Buffer.from(v, 'base64') : v);
    if (d) return fromBoardError(d);
  }
  return null;
}

/** No answer: the transport failed. `lost`: the call was sent, and may have been done. */
export function transportError(message: string, lost: boolean): UnavailableError {
  return new UnavailableError('transport', message, lost ? 'The call may have been done: retry it with the same idempotency key, or read to see.' : '', { transport: true, lost });
}

export function closedBoardError(): UnavailableError {
  return new UnavailableError('closed', 'this board connection is closed', 'Connect again.', {});
}
