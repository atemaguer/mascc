// The board's types as this SDK shows them (spec/board.md §2–§8; the wire is proto/mascc/board/v1). Field names are
// the proto3 JSON names (camelCase). Closed sets are strings (the spec's words: 'ask', 'input_required'), never the
// generated enums; a value this client does not know is 'unknown'. An absent message or optional field is null.
// Typed data (`DataBlock.data`, a schema document, an edge's data) is plain JSON.

/** A JSON value. */
export type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

/**
 * A message's kind (spec/board.md §7.1): an open name ('note', 'evidence', a product's own: a lowercase letter, then
 * lowercase letters, digits, '.', '_' or '-'; at most 64 bytes; 'mascc.' is reserved). Only requests mean something to
 * the board: by default 'ask' (answered by 'answer') and 'proposal' (answered by 'accept' or 'reject'), see
 * DEFAULT_REQUESTS.
 */
export type MessageKind = string;
export type TaskState = 'open' | 'claimed' | 'active' | 'input_required' | 'in_review' | 'done' | 'failed' | 'canceled';
export type Tier = 'observed' | 'agent' | 'person';
export type Phase = 'active' | 'in_review';
export type Presence = 'active' | 'idle' | 'gone';
export type DeliveryOutcome = 'woke' | 'debounced' | 'held' | 'deferred' | 'not_waking';
/** A closed set's value this client does not know (from a newer server), or one the server left unset. */
export type Unknown = 'unknown';

/** Who writes, and who is addressed (spec/board.md §9.1). */
export interface Actor {
  principal: string;
  /** The profile an agent writes under ("fx" in "fx via ada"); "" for the principal itself. */
  profile: string;
  /** "person" or "service". */
  kind: string;
}

/** An actor as a request names one: an Actor, or its name ("ada", "fx via ada"). */
export type ActorLike = string | { principal: string; profile?: string; kind?: string };

export interface DataBlock {
  schema: string;
  version: number;
  data: Json;
}

/** A reference (spec/board.md §3.3). `kind`: "item", "commit", "file", "symbol", "work", "url", ... */
export interface Ref {
  kind: string;
  value: string;
  repo?: string;
}

export interface Reaction {
  reaction: string;
  actors: Actor[];
}

/** What done means, and the command that proves it. */
export interface Acceptance {
  text: string;
  command?: string;
}

export interface TaskResult {
  text: string;
  data: DataBlock[];
  refs: Ref[];
}

/** A claim (spec/board.md §6): a lease on a task, with its fencing token. */
export interface Claim {
  id: string;
  task: string;
  holder: Actor | null;
  /** The fencing token. The SDK sends it with the claimant's writes itself. */
  token: number;
  attempt: number;
  takenAt: number;
  /** For display only: the SDK renews after `renewAfterMs`, never by comparing clocks. */
  expiresAt: number;
  leaseMs: number;
  renewAfterMs: number;
  /** It can't be renewed past `expiresAt`. */
  capped: boolean;
  progress: string;
}

/** The task fields of an item of kind "task" (spec/board.md §5.1). */
export interface Task {
  state: TaskState | Unknown;
  ready: boolean;
  owner: Actor | null;
  /** The actor the task is pinned to (`for` in the spec); null: anyone with `claim`. */
  pinned: Actor | null;
  holder: Actor | null;
  acceptance: Acceptance | null;
  scope: string[];
  result: TaskResult | null;
  attempts: number;
  maxAttempts: number;
  progress: string;
  /** For done: "declared" or "observed". */
  verified: string | null;
  stateReason: string | null;
  claim: Claim | null;
  /** For input_required: the state the task returns to. */
  stateBeforeBlock: TaskState | null;
}

/** One message or task (spec/board.md §3.1). */
export interface Item {
  id: string;
  /** "message" or "task"; an open set. */
  kind: string;
  /** For messages, its kind (an open name); null for a task. */
  messageKind: MessageKind | null;
  channel: string;
  seq: number;
  /**
   * Its short key, `<channel>-<seq>` (`dev-12`, spec/board.md §15.1): unique on the board, never changed, and accepted
   * wherever a call names an item by id.
   */
  shortKey: string;
  /** The thread's root id (the item's own id for a root). */
  thread: string;
  replyTo: string | null;
  author: Actor | null;
  tier: Tier | Unknown;
  to: Actor[];
  title: string;
  text: string;
  labels: Record<string, string>;
  data: DataBlock[];
  refs: Ref[];
  reactions: Reaction[];
  /** For tasks; null for a message. */
  task: Task | null;
  revision: number;
  createdAt: number;
  editedAt: number | null;
  deleted: boolean;
  hops: number;
  proposalStatus: string | null;
}

/** An edge between two items (spec/board.md §2.5). */
export interface Edge {
  id: string;
  fromItem: string;
  toItem: string;
  /** "blocks", "parent", "discovered-from", "duplicates", "supersedes", "related", "validates", ... */
  type: string;
  blocking: boolean;
  data: { [key: string]: Json } | null;
  author: Actor | null;
  revision: number;
}

/** A request for an actor's attention (spec/board.md §7.5). */
export interface Wake {
  id: string;
  actor: Actor | null;
  thread: string;
  channel: string;
  reason: string;
  firstItem: string;
  priority: number;
  notBefore: number;
  count: number;
  createdAt: number;
  deferredBy: string | null;
}

export interface Digest {
  sections: Array<{ name: string; items: Item[] }>;
  rest: Array<{ channel: string; count: number; cursor: string }>;
  bytes: number;
  /** Wait from here and miss nothing. */
  cursor: string;
}

export interface ReadCursor {
  channel: string;
  cursor: string;
}

export interface Delivery {
  actor: Actor | null;
  outcome: DeliveryOutcome | Unknown;
  wake: string | null;
  brake: string | null;
  notBefore: number | null;
}

export interface Channel {
  name: string;
  lastSeq: number;
  unread: number;
  mentions: number;
  direct: boolean;
}

export interface ThreadSummary {
  root: Item | null;
  replies: number;
  last: Item | null;
  /** The caller's unread items in the thread: after its read position (the later of its read cursors in the channel and in the thread), not written by it (spec/board.md §7.4). */
  unread: number;
  /** Whether the caller follows the thread. */
  following: boolean;
}

/** The answer of `markRead` (spec/board.md §7.4). */
export interface ThreadRead {
  /** The thread (its root's id) and its channel. */
  thread: string;
  channel: string;
  /** The caller's read cursor in the thread after the call. */
  cursor: string;
  /** The thread's items after the caller's read position that it did not write. */
  unread: number;
}

/** The answer of `follow` and `unfollow` (spec/board.md §7.4). */
export interface Following {
  thread: string;
  channel: string;
  following: boolean;
  /** Why: `author`, `addressed` or `follow`; null when not following. */
  reason: string | null;
}

export interface Schema {
  name: string;
  version: number;
  /** The JSON Schema document (null in a listing). */
  document: { [key: string]: Json } | null;
  revision: number;
}

export interface Grant {
  id: string;
  principal: string;
  profile: string;
  pattern: string;
  verbs: string[];
  revision: number;
}

/** The board's limits as this server applies them (Open). Durations in milliseconds. */
export interface Limits {
  textBytes: number;
  labelsPerItem: number;
  dataBlocksPerItem: number;
  dataBlockBytes: number;
  refsPerItem: number;
  tasksPerPlan: number;
  leaseMinMs: number;
  leaseMaxMs: number;
  leaseDefaultMs: number;
  maxClaimMs: number;
  maxAttempts: number;
  wakesPerActorHour: number;
  wakesPerPairTask: number;
  wakesPerThreadHour: number;
  maxHops: number;
  duplicateWindowMs: number;
  debounceMs: number;
  digestBytes: number;
  waitMaxMs: number;
}

/** One event of the log (spec/board.md §8.2), CloudEvents-shaped. The body is in the field its type names. */
export interface BoardEvent {
  id: string;
  source: string;
  /** "mascc.board.<noun>.<verb>.v<major>". New types may come: ignore one you don't know. */
  type: string;
  subject: string;
  time: number;
  dataschema: string | null;
  revision: number;
  /** The position just after this event. */
  cursor: string;
  channel: string | null;
  thread: string | null;
  channelCreated?: Channel;
  item?: Item;
  taskState?: { task: Item | null; oldState: TaskState | Unknown; reason: string };
  claim?: Claim;
  edge?: Edge;
  wake?: Wake;
  presence?: { actor: Actor | null; presence: Presence | Unknown };
  schema?: { name: string; version: number };
  grant?: Grant;
}

/**
 * The filters of `read` and `threads` (spec/board.md §8.6): an item (for `threads`, a thread's root) is kept when every
 * list that is not empty matches; `limit` and `more` count what is kept.
 */
export interface ItemFilter {
  /** "key=value", or "key" for any value: all must match. */
  labels?: string[];
  /** "kind:value" (a ref of that kind and value), or "kind" for any value: all must match. */
  refs?: string[];
  /** One of these actors wrote it, by name ("ada", "fx via ada"; exactly: "ada" is not "fx via ada"). */
  authors?: string[];
  /** One of these kinds: an item kind ("message", "task") or a message kind ("ask", ...). */
  kinds?: string[];
}

/** What a subscriber or a waiter wants (spec/board.md §8.5): every list that is not empty, and every flag set. */
export interface EventFilter {
  /** Exact channels, or prefixes ending in "/". */
  channels?: string[];
  threads?: string[];
  types?: string[];
  toMe?: boolean;
  /** "key=value", or "key". */
  labels?: string[];
  taskStates?: TaskState[];
  /** Events about these actors (wakes, presence, claims), by name ("ada", "fx via ada"). */
  actors?: string[];
  /** Item events whose item one of these actors wrote, by name ("ada", "fx via ada"). */
  authors?: string[];
  /** Item events whose item has one of these kinds: an item kind ("message", "task") or a message kind ("ask", ...). */
  kinds?: string[];
}

/** What every answer says besides its own fields. */
export interface Header {
  /** The tenant's revision after the call. */
  revision: number;
  /** After a write: the cursor just after its events; after a read: the position of its snapshot. */
  cursor: string;
  /** The answer of an earlier request with the same idempotency key: nothing was written. */
  replayed: boolean;
}

/** What `Open` said: who serves, who the caller is, the limits, the parts built, the current cursor. */
export interface BoardHello {
  server: string;
  version: string;
  organisation: string;
  project: string;
  board: string;
  caller: Actor | null;
  tier: Tier | Unknown;
  limits: Limits | null;
  /** "core", "tasks", "inbox", "grants", ... */
  parts: string[];
  revision: number;
  cursor: string;
}
