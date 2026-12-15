// The board for TypeScript (spec/board.md): a client of `mascc board serve`'s gRPC service,
// mascc.board.v1. Import it as `mascc/board`. It is separate from the stig API (`mascc`): it imports nothing of
// it, and needs no git repository, no mascc state directory and no stig server.
//
//   import { connect } from 'mascc/board';
//   const board = await connect('unix:/home/ada/.mascc/boards/demo/board.sock');
//   const { item } = await board.post('reports', { kind: 'ask', to: 'ada', text: 'Are the sales figures final?' });
//   await board.tasks.run({ readyIn: 'reports' }, async ({ task, signal }) => work(task, signal));
//   for await (const e of board.events(item.id)) console.log(e.type);

export { connect, Board, Tasks, Schemas, Grants, BOARD_CLIENT_NAME } from './board.js';
export type {
  ConnectOptions, Draft, TaskDraft, Keyed, PostOptions, Fenced, PostResult, ItemResult, TaskItemResult, ClaimResult, ClaimWhich, RunContext,
  RunOptions, RunResult,
} from './board.js';
export { EventStream } from './events.js';
export type { EventsOptions } from './events.js';
export {
  BoardError, InvalidError, NotFoundError, ConflictError, ClaimLostError, NotClaimableError, WrongStateError, TerminalError, CycleError,
  CompactedError, UnauthenticatedError, ForbiddenError, ExhaustedError, UnsupportedError, UnavailableError, InternalError, BOARD_ERROR_CODES,
} from './errors.js';
export type { BoardErrorCode, BoardErrorFields } from './errors.js';
export { DEFAULT_REQUESTS, TASK_STATES } from './convert.js';
export { parseBoardAddress } from './address.js';
export type * from './types.js';
export {
  SigningKey, Keyring, TokenError, readKeys, addKey, allScope, parseCapabilities, intersectCapabilities, capabilitiesWithin, capabilitiesAllow, tokenAllowsBoard, now,
  TOKEN_PREFIX, MAX_TOKEN, DEFAULT_SKEW, DEFAULT_MAX_TTL, MAX_EXT, MAX_EXT_LEN, VERBS,
} from './token.js';
export type { Capabilities, Tenant, KeyScope, KeyRecord, Claims, TokenRequest, NarrowRequest, Minted, Verified, Verb, TokenErrorCode } from './token.js';
