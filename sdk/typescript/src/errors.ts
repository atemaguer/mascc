// Errors (spec/sdk.md "MasccError codes", spec/grpc.md "Errors"). src/wire.ts makes them of a failed call's detail.

/** The codes of spec/sdk.md: what the SDK operations fail with. */
export type SdkErrorCode =
  | 'not-a-repository'
  | 'not-enabled'
  | 'not-a-workspace'
  | 'no-target'
  | 'no-transaction'
  | 'closed'
  | 'uncommitted-off'
  | 'unsupported'
  | 'workspace-broken';

/**
 * The codes of `mascc serve`'s errors (spec/grpc.md "Errors"), and `connection`, this client's own code: no server
 * answers, or the connection dropped while a call that writes was in flight (it is not retried: it may have been done).
 */
export type ProtocolErrorCode = 'conflict' | 'lease-expired' | 'compacted' | 'invalid' | 'policy' | 'internal' | 'connection' | 'unauthenticated' | 'forbidden';

export type ErrorCode = SdkErrorCode | ProtocolErrorCode;

/** Every code above, as the contract spells it. */
export const ERROR_CODES: readonly ErrorCode[] = [
  'not-a-repository', 'not-enabled', 'not-a-workspace', 'no-target', 'no-transaction', 'closed', 'uncommitted-off', 'unsupported', 'workspace-broken',
  'conflict', 'lease-expired', 'compacted', 'invalid', 'policy', 'internal', 'connection', 'unauthenticated', 'forbidden',
];

/**
 * An error the harness can act on: `code` says which. A code this client does not know (from a newer server) is kept
 * as it came. Fields the server adds to an error are kept in `data`, and the known ones are also properties:
 * `conflict` has `target`, `targetTip` and `revision` (the current values); `compacted` has `compactRevision`.
 */
export class MasccError extends Error {
  readonly code: ErrorCode | (string & {});
  /** The other fields of the server's error (besides `code` and `message`): `revision`, and those of its code. */
  readonly data: Record<string, unknown>;
  /** `conflict`: the target branch. */
  readonly target?: string;
  /** `conflict`: the target's tip now (null: the branch does not exist). */
  readonly targetTip?: string | null;
  /** `conflict`: the store's revision now. */
  readonly revision?: number;
  /** `compacted`: the lowest revision a watch can start from. */
  readonly compactRevision?: number;

  constructor(code: ErrorCode | (string & {}), message: string, data: Record<string, unknown> = {}) {
    super(message);
    this.name = 'MasccError';
    this.code = code;
    this.data = data;
    if (typeof data.target === 'string') this.target = data.target;
    if (typeof data.targetTip === 'string' || data.targetTip === null) this.targetTip = data.targetTip;
    if (typeof data.revision === 'number') this.revision = data.revision;
    if (typeof data.compactRevision === 'number') this.compactRevision = data.compactRevision;
  }
}

/** An invalid policy (a policy file, or the `policy` given to `open`): code `policy`; the message names the file and key. */
export class PolicyError extends MasccError {
  constructor(message: string, data: Record<string, unknown> = {}) {
    super('policy', message, data);
    this.name = 'PolicyError';
  }
}

export function connectionError(message: string): MasccError {
  return new MasccError('connection', message);
}

export function closedError(): MasccError {
  return new MasccError('closed', 'this mascc instance is closed');
}
