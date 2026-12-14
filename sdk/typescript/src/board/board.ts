// The board client (spec/board.md §10): `connect(address, token?)`, then items, tasks, schemas, the inbox, the event
// log and wait. One Board is one connection; it is independent of the stig API (src/mascc.ts).
//
// What it does for the caller:
// - Idempotency keys: every call that creates something gets a fresh key unless the caller gives one, and a retry
//   after a lost answer reuses it (spec/board.md §4.1), so a write the transport lost is done once.
// - Claims: a claim's fencing token is kept per task, and sent with the claimant's writes (renew, release, block,
//   unblock, complete, fail, and replies into the task's thread), until the claim ends: released, settled, or
//   refused with claim-lost (spec/board.md §6.2).
// - `tasks.run(task, fn)` claims, renews every `renewAfterMs` while fn runs, and settles by fn's outcome (§6.7).

import { randomUUID } from 'node:crypto';
import fs from 'node:fs';
import type * as rq from '../gen/mascc/board/v1/board.js';
import type * as pb from '../gen/mascc/board/v1/types.js';
import { BoardEndpoint, parseBoardAddress } from './address.js';
import {
  fromChannel, fromClaim, fromDelivery, fromDigest, fromEdge, fromEvent, fromGrant, fromHeader, fromHello, fromItem, fromItemOpt,
  fromSchema, fromWake, must, phase as phaseWord, presence as presenceWord, taskState, toActor, toActorOpt, toDataBlock, toFilter,
  toRef, toResult,
} from './convert.js';
import { ClaimLostError, InvalidError } from './errors.js';
import { EventStream, type EventsOptions } from './events.js';
import { Transport, type CallName, type ReqOf, type ResOf } from './transport.js';
import type {
  Acceptance, ActorLike, BoardEvent, BoardHello, Channel, Claim, DataBlock, Delivery, Digest, Edge, EventFilter, Grant, Header, Item, ItemFilter, Json,
  Following, MessageKind, Phase, Presence, ReadCursor, Ref, Schema, TaskResult, TaskState, ThreadRead, ThreadSummary, Wake,
} from './types.js';

export const BOARD_CLIENT_NAME = 'mascc-sdk-ts/0.1.0';

/** The calls sent again after the connection was lost once they were sent: reads, keyed writes, heartbeats. */
const RETRIED: ReadonlySet<CallName> = new Set<CallName>([
  'open', 'channels', 'getItem', 'read', 'threads', 'getSchema', 'listSchemas', 'listTasks', 'readyTasks', 'inbox', 'listGrants', 'explainGrant', 'wait',
  'post', 'reply', 'createTask', 'planTasks', 'claimTask', 'blockTask', 'link', 'registerSchema', 'putGrant',
  'renewClaim', 'ackInbox', 'setPresence', 'markRead', 'follow', 'unfollow', 'deleteBoard',
]);

// ---------------------------------------------------------------- options and results

export interface ConnectOptions {
  /** The project; absent: the server's default (with a token: the token's). */
  project?: string;
  /** The board; absent: "main". */
  board?: string;
  /** The profile the caller writes under (an agent's name); absent: the principal itself. */
  profile?: string;
  /** The client's name and version, for the server's logs. */
  client?: string;
  /** Over TLS: the certificate (PEM, or a path to it) the server's must be signed by; absent: the usual roots. */
  ca?: string | Buffer;
  /** Makes the idempotency keys of the calls that create something (default: a random UUID). */
  idempotencyKey?: () => string;
}

/** What a new message says. `kind` defaults to the server's ('note'). */
export interface Draft {
  kind?: MessageKind;
  to?: ActorLike | ActorLike[];
  title?: string;
  text?: string;
  labels?: Record<string, string>;
  data?: DataBlock[];
  refs?: Ref[];
}

/** What a new task says (spec/board.md §5.1). */
export interface TaskDraft {
  title: string;
  text?: string;
  labels?: Record<string, string>;
  data?: DataBlock[];
  refs?: Ref[];
  /** Absent: the caller. */
  owner?: ActorLike;
  /** Only this actor may claim it (`for` in the spec). */
  pinned?: ActorLike;
  acceptance?: Acceptance | string;
  scope?: string[];
  maxAttempts?: number;
  /** Items this task waits on (ids; in a plan, also keys of the plan). */
  needs?: string[];
  parent?: string;
}

export interface Keyed {
  /** The idempotency key; absent: a new one. Give the same key to repeat a request whose answer was lost. */
  idempotencyKey?: string;
}

export interface PostOptions extends Keyed {
  /** Fail with conflict (newer) if the channel (for a reply: the thread) has an item after this cursor or id. */
  after?: string;
  /** The item whose wake this post answers. */
  causedBy?: string;
}

/** The token of a claimant's write: absent, the one this connection holds for the task; null: none (as owner). */
export interface Fenced {
  claimToken?: number | null;
}

export interface PostResult extends Header {
  item: Item;
  /**
   * An identical item from the same author was posted in the same place within the window (spec/board.md §7.7): this
   * is it, nothing new was stored, and a process warning (code MASCC_BOARD_DUPLICATE) says so.
   */
  duplicate: boolean;
  deliveries: Delivery[];
}

export interface ItemResult extends Header {
  item: Item;
}

export interface TaskItemResult extends Header {
  task: Item;
}

export interface ClaimResult extends Header {
  task: Item;
  claim: Claim;
}

export type ClaimWhich = string | { readyIn: string; labels?: string[]; waitMs?: number };

export interface RunContext {
  task: Item;
  claim: Claim;
  /** Aborted when the claim is lost (its reason is the ClaimLostError): stop working on the task. */
  signal: AbortSignal;
  /** Report progress (and a phase) now, as a renewal; the timer starts again. */
  progress(text: string, phase?: Phase): Promise<void>;
}

export interface RunOptions<T> {
  leaseMs?: number;
  /** With a ready-task claim: only tasks with these labels. */
  labels?: string[];
  /** With a ready-task claim: wait up to this long for one. */
  waitMs?: number;
  idempotencyKey?: string;
  /** The result to complete with, of fn's value; default: a string value as the text, an object as a TaskResult. */
  result?: (value: T) => Partial<TaskResult> | string;
  /** Called when a renewal fails with something other than claim-lost (it is tried again sooner). */
  onRenewError?: (e: unknown) => void;
}

export interface RunResult<T> {
  /** What fn returned. */
  value: T;
  /** The task, done. */
  task: Item;
  /** Tasks its completion readied. */
  readied: string[];
}

// ---------------------------------------------------------------- the board

/**
 * Connect to a board service: `unix:<path>` (the socket of `mascc board serve`), or `<host>:<port>` over TLS, with a
 * bearer token. Calls `Open`, which checks the options and says who serves and who the caller is (`board.hello`).
 * Needs no git repository, no mascc state directory and no stig server.
 */
export async function connect(address: string, token?: string, options: ConnectOptions = {}): Promise<Board> {
  let where;
  try {
    where = parseBoardAddress(address);
  } catch (e) {
    throw new InvalidError('address', (e as Error).message);
  }
  const boardOptions: rq.BoardOptions = { project: options.project, board: options.board, profile: options.profile, client: options.client ?? BOARD_CLIENT_NAME };
  const ca = typeof options.ca === 'string' ? (options.ca.includes('-----BEGIN') ? Buffer.from(options.ca) : fs.readFileSync(options.ca)) : options.ca;
  const transport = new Transport(new BoardEndpoint(where, boardOptions, token?.trim() || undefined, ca));
  const board = new Board(transport, options.idempotencyKey ?? randomUUID);
  try {
    const r = await transport.call('open', { options: boardOptions }, { retry: true });
    board.hello = fromHello(r);
  } catch (e) {
    transport.close();
    throw e;
  }
  return board;
}

function asList<T>(v: T | T[] | undefined): T[] {
  return v === undefined ? [] : Array.isArray(v) ? v : [v];
}

/**
 * A post dropped as identical to an earlier one (spec/board.md §7.7) is never silent: a process warning (code
 * MASCC_BOARD_DUPLICATE) names the earlier item, the answer's `item`.
 */
function sayDuplicate<R extends { duplicate: boolean; item?: pb.Item }>(call: string, r: R): R {
  if (r.duplicate) {
    const i = r.item;
    process.emitWarning(
      `mascc board ${call}: duplicate: identical to item ${i?.id ?? '?'} (thread ${i?.thread ?? '?'}), posted within the duplicate window; nothing new was stored and nobody was woken`,
      { code: 'MASCC_BOARD_DUPLICATE' },
    );
  }
  return r;
}

function toDraft(d: Draft | string): rq.ItemDraft {
  const o = typeof d === 'string' ? { text: d } : d;
  return {
    messageKindName: o.kind ?? '',
    to: asList(o.to).map(toActor),
    title: o.title ?? '',
    text: o.text ?? '',
    labels: o.labels ?? {},
    data: (o.data ?? []).map(toDataBlock),
    refs: (o.refs ?? []).map(toRef),
  };
}

function toTaskDraft(t: TaskDraft): rq.TaskDraft {
  const acceptance: pb.Acceptance | undefined = t.acceptance === undefined ? undefined : typeof t.acceptance === 'string' ? { text: t.acceptance } : { ...t.acceptance };
  return {
    title: t.title,
    text: t.text ?? '',
    labels: t.labels ?? {},
    data: (t.data ?? []).map(toDataBlock),
    refs: (t.refs ?? []).map(toRef),
    owner: toActorOpt(t.owner),
    pinned: toActorOpt(t.pinned),
    acceptance,
    scope: t.scope ?? [],
    maxAttempts: t.maxAttempts,
    needs: t.needs ?? [],
    parent: t.parent,
  };
}

export class Board {
  /** What `Open` said when the connection opened. */
  hello!: BoardHello;
  readonly tasks: Tasks;
  readonly schemas: Schemas;
  readonly grants: Grants;
  /** The claims this connection holds, by task id. */
  private readonly held = new Map<string, Claim>();
  /** The ids of the tasks claimed here, by short key, so that a task named by its key finds its claim. */
  private readonly keyIds = new Map<string, string>();

  /** @internal Use `connect`. */
  constructor(
    private readonly transport: Transport,
    readonly newKey: () => string,
  ) {
    this.tasks = new Tasks(this);
    this.schemas = new Schemas(this);
    this.grants = new Grants(this);
  }

  /** @internal One call: retried after a lost answer when RETRIED says it is safe. */
  call<K extends CallName>(name: K, req: ReqOf<K>, timeoutMs?: number): Promise<ResOf<K>> {
    return this.transport.call(name, req, { retry: RETRIED.has(name), timeoutMs });
  }

  /** @internal */
  key(k: string | undefined): string {
    return k ?? this.newKey();
  }

  /** The claim this connection holds on a task, if any (its token goes with the claimant's writes). */
  claim(task: string): Claim | undefined {
    return this.held.get(this.idOf(task));
  }

  /** @internal A task's id, given its id or the short key of a task claimed here. */
  idOf(task: string): string {
    return this.keyIds.get(task) ?? task;
  }

  /** Every claim this connection holds. */
  get claims(): Claim[] {
    return [...this.held.values()];
  }

  /** @internal Keep a claim (claim, renew), or forget it (it ended). */
  hold(task: string, claim: Claim | null, key?: string): void {
    task = this.idOf(task);
    if (key) this.keyIds.set(key, task);
    if (claim) this.held.set(task, claim);
    else {
      this.held.delete(task);
      for (const [k, id] of this.keyIds) if (id === task) this.keyIds.delete(k);
    }
  }

  /**
   * @internal A claimant's write: the token (given, or held), and the call; a claim-lost answer forgets the claim.
   * `required`: the call needs a token (renew, release, block, unblock).
   */
  async fenced<T>(task: string, given: number | null | undefined, required: boolean, f: (token: number | undefined) => Promise<T>): Promise<T> {
    task = this.idOf(task);
    const token = given === null ? undefined : (given ?? this.held.get(task)?.token);
    if (required && token === undefined) {
      throw new InvalidError('no-claim', `this connection holds no claim on task ${task}`, 'Claim the task first, or pass the claimToken of the claim.');
    }
    try {
      return await f(token);
    } catch (e) {
      if (e instanceof ClaimLostError && token !== undefined && this.held.get(task)?.token === token) this.held.delete(task);
      throw e;
    }
  }

  // ---------------------------------------------------------------- items

  /** The channels under a prefix (ending in "/"; "" for all), with the caller's unread and mention counts. */
  async channels(prefix = ''): Promise<Header & { channels: Channel[] }> {
    const r = await this.call('channels', { prefix });
    return { ...fromHeader(r.header), channels: r.channels.map(fromChannel) };
  }

  /** Post a root item (a message) in a channel; the channel is created by its first post. */
  async post(channel: string, item: Draft | string, o: PostOptions = {}): Promise<PostResult> {
    const r = sayDuplicate('post', await this.call('post', { channel, item: toDraft(item), idempotencyKey: this.key(o.idempotencyKey), after: o.after, causedBy: o.causedBy }));
    return { ...fromHeader(r.header), item: fromItem(must(r.item, 'item')), duplicate: r.duplicate, deliveries: r.deliveries.map(fromDelivery) };
  }

  /**
   * Reply in a thread (`to`: its root, or any item of it). Into the thread of a task this connection holds a claim on
   * (`to` is the task's id), the claim's token goes with it; `claimToken` overrides (null: none).
   */
  async reply(to: string, item: Draft | string, o: PostOptions & Fenced = {}): Promise<PostResult> {
    const key = this.key(o.idempotencyKey);
    return this.fenced(to, o.claimToken, false, async (claimToken) => {
      const r = sayDuplicate('reply', await this.call('reply', { toItem: to, item: toDraft(item), idempotencyKey: key, after: o.after, causedBy: o.causedBy, claimToken }));
      return { ...fromHeader(r.header), item: fromItem(must(r.item, 'item')), duplicate: r.duplicate, deliveries: r.deliveries.map(fromDelivery) };
    });
  }

  /** Change an item's title, text, data, refs or addressees; the fields not given keep their value. */
  async edit(item: string, change: { title?: string; text?: string; data?: DataBlock[]; refs?: Ref[]; to?: ActorLike[]; ifRevision?: number }): Promise<ItemResult> {
    const r = await this.call('edit', {
      item,
      title: change.title,
      text: change.text,
      data: (change.data ?? []).map(toDataBlock),
      replaceData: change.data !== undefined,
      refs: (change.refs ?? []).map(toRef),
      replaceRefs: change.refs !== undefined,
      to: (change.to ?? []).map(toActor),
      replaceTo: change.to !== undefined,
      ifRevision: change.ifRevision,
    });
    return { ...fromHeader(r.header), item: fromItem(must(r.item, 'item')) };
  }

  /** Leave a tombstone. A task can't be deleted: cancel it. */
  async delete(item: string, o: { ifRevision?: number } = {}): Promise<ItemResult> {
    const r = await this.call('delete', { item, ifRevision: o.ifRevision });
    return { ...fromHeader(r.header), item: fromItem(must(r.item, 'item')) };
  }

  /** Add the caller's reaction, or remove it (`remove: true`). */
  async react(item: string, reaction: string, o: { remove?: boolean } = {}): Promise<ItemResult> {
    const r = await this.call('react', { item, reaction, remove: o.remove ?? false });
    return { ...fromHeader(r.header), item: fromItem(must(r.item, 'item')) };
  }

  /**
   * Set and remove labels in one write, as a compare-and-set: `expect` maps a key to the value it must have now, or
   * to null (it must be unset). A mismatch fails with ConflictError reason `label-mismatch` and the labels now.
   */
  async label(item: string, change: { set?: Record<string, string>; unset?: string[]; expect?: Record<string, string | null>; ifRevision?: number }): Promise<ItemResult> {
    const expect: pb.LabelExpectation[] = Object.entries(change.expect ?? {}).map(([key, v]) => (v === null ? { key, unset: true } : { key, value: v }));
    const r = await this.call('label', { item, set: change.set ?? {}, unset: change.unset ?? [], expect, ifRevision: change.ifRevision });
    return { ...fromHeader(r.header), item: fromItem(must(r.item, 'item')) };
  }

  /**
   * The items of a channel or a thread, in seq order: after a cursor (or item id), before one, or the newest `limit`;
   * with `fromStart` (and neither cursor), the oldest `limit`, `more` then saying there are newer ones. The filters
   * (`labels`, `refs`, `authors`, `kinds`; spec/board.md §8.6) keep the items they match, and `limit` counts those.
   */
  async read(scope: { channel: string } | { thread: string }, o: { after?: string; before?: string; limit?: number; fromStart?: boolean } & ItemFilter = {}): Promise<Header & { items: Item[]; more: boolean }> {
    const r = await this.call('read', {
      ...('channel' in scope ? { channel: scope.channel } : { thread: scope.thread }), after: o.after, before: o.before, limit: o.limit, fromStart: o.fromStart ?? false,
      ...itemFilter(o),
    });
    return { ...fromHeader(r.header), items: r.items.map(fromItem), more: r.more };
  }

  /**
   * A channel's threads, newest activity first, a page at a time: with `more`, pass `next` as `before` for the page
   * after it (older activity). The filters are `read`'s, on each thread's root; `taskStates` keeps the threads whose
   * root is a task in one of them (spec/board.md §8.6).
   */
  async threads(channel: string, o: { before?: string; limit?: number; taskStates?: TaskState[] } & ItemFilter = {}): Promise<Header & { threads: ThreadSummary[]; more: boolean; next: string | null }> {
    const r = await this.call('threads', { channel, before: o.before, limit: o.limit, ...itemFilter(o), taskStates: (o.taskStates ?? []).map((s) => taskState.number(s)) });
    return {
      ...fromHeader(r.header), threads: r.threads.map(fromThread), more: r.more, next: r.next || null,
    };
  }

  /** One item by its id: a thread's root, a reply or a task (with its claim as of now), a tombstone too. */
  async get(id: string): Promise<Item> {
    const r = await this.call('getItem', { item: id });
    return fromItem(must(r.item, 'item'));
  }

  // ---------------------------------------------------------------- attention

  /**
   * The caller's pending wakes, a digest, and the threads it follows that have unread items (`following`, newest
   * activity first, at most 100); changes nothing.
   */
  async inbox(o: { budgetBytes?: number; dueOnly?: boolean } = {}): Promise<Header & { wakes: Wake[]; digest: Digest | null; readCursors: ReadCursor[]; mentions: number; following: ThreadSummary[] }> {
    const r = await this.call('inbox', { budgetBytes: o.budgetBytes, dueOnly: o.dueOnly });
    return {
      ...fromHeader(r.header), wakes: r.wakes.map(fromWake), digest: fromDigest(r.digest), readCursors: r.readCursors, mentions: r.mentions, following: r.following.map(fromThread),
    };
  }

  /**
   * Move the caller's read cursor in a thread (its root's id, or any item of it) forward to a cursor or item id
   * (none: the thread's last item); never back. Clears the caller's mentions in the thread before it (spec/board.md
   * §7.4).
   */
  async markRead(thread: string, cursor?: string): Promise<Header & ThreadRead> {
    const r = await this.call('markRead', { thread, cursor });
    return { ...fromHeader(r.header), thread: r.thread, channel: r.channel, cursor: r.cursor, unread: r.unread };
  }

  /** Follow a thread: its items go into the digest's `following` section and its unread count into `inbox()`. */
  async follow(thread: string): Promise<Header & Following> {
    const r = await this.call('follow', { thread });
    return { ...fromHeader(r.header), thread: r.thread, channel: r.channel, following: r.following, reason: r.reason || null };
  }

  /** Stop following a thread, and stay out of it, whatever the caller writes or is addressed in it, until `follow`. */
  async unfollow(thread: string): Promise<Header & Following> {
    const r = await this.call('unfollow', { thread });
    return { ...fromHeader(r.header), thread: r.thread, channel: r.channel, following: r.following, reason: null };
  }

  /** Acknowledge wakes, and move read cursors forward (never back). Acknowledging twice is a no-op. */
  async ack(o: { wakes?: string[]; readCursors?: ReadCursor[]; readAllTo?: string }): Promise<Header & { readCursors: ReadCursor[] }> {
    const r = await this.call('ackInbox', { wakes: o.wakes ?? [], readCursors: o.readCursors ?? [], readAllTo: o.readAllTo });
    return { ...fromHeader(r.header), readCursors: r.readCursors };
  }

  /** Record the caller's presence. `session`: the harness's, for people reading the event. */
  async presence(p: Presence, session?: string): Promise<Header> {
    const r = await this.call('setPresence', { presence: presenceWord.number(p), session });
    return fromHeader(r.header);
  }

  // ---------------------------------------------------------------- the log

  /**
   * The events after a cursor (or item id), then live, as an async iterator. No cursor: from the log's end now. After
   * a lost connection, or a `gap`, it continues from the last cursor it saw (`stream.cursor`).
   */
  events(cursor?: string, filter: EventFilter = {}, o: EventsOptions = {}): EventStream {
    return new EventStream(this.transport, cursor, toFilter(filter), o);
  }

  /**
   * Selective receive: as soon as an event after the cursor matches the filter (up to `limit`), or after `timeoutMs`
   * (default 30 s, at most 5 min) with none. Wait again from the answer's `cursor`. A long-poll the transport drops is
   * sent again with the same cursor.
   */
  async wait(filter: EventFilter = {}, cursor?: string, timeoutMs?: number, o: { limit?: number } = {}): Promise<{ events: BoardEvent[]; cursor: string; timedOut: boolean; revision: number }> {
    const r = await this.call('wait', { cursor, filter: toFilter(filter), timeoutMs, limit: o.limit }, (timeoutMs ?? 30_000) + 15_000);
    return { events: r.events.map(fromEvent), cursor: r.cursor, timedOut: r.timedOut, revision: r.header?.revision ?? 0 };
  }

  /**
   * Delete this connection's board with everything in it (spec/board.md §2.12): threads, tasks, claims, inboxes,
   * grants, schemas and events. Needs `manage` on the board. `deleted` false: there was nothing to delete (deleted
   * already, or a `main` with nothing since its last delete). Streams open on the board give its
   * `mascc.board.board.deleted.v1` event, then end with NotFoundError (reason `board`), and every later call on the
   * board fails the same way until it is made again (`connect` from a caller with `manage` makes it, empty). `main` is
   * left empty, never gone.
   */
  async deleteBoard(): Promise<Header & { deleted: boolean }> {
    const r = await this.call('deleteBoard', { board: this.hello.board });
    return { ...fromHeader(r.header), deleted: r.deleted };
  }

  /** Close the connection. A stream still open ends. */
  close(): void {
    this.transport.close();
  }
}

// ---------------------------------------------------------------- tasks

export class Tasks {
  constructor(private readonly b: Board) {}

  /** Create a task in a channel: a thread whose root has kind "task". */
  async create(channel: string, task: TaskDraft, o: Keyed = {}): Promise<TaskItemResult & { edges: Edge[] }> {
    const r = await this.b.call('createTask', { channel, task: toTaskDraft(task), idempotencyKey: this.b.key(o.idempotencyKey) });
    return { ...fromHeader(r.header), task: fromItem(must(r.task, 'task')), edges: r.edges.map(fromEdge) };
  }

  /**
   * Create tasks and the edges among them in one write: the plan appears whole or not at all. `tasks` maps a key local
   * to the plan to each task; `needs`, `parent` and `edges` may name tasks by key, or existing items by id.
   */
  async plan(channel: string, tasks: Record<string, TaskDraft>, edges: Array<{ from: string; to: string; type: string }> = [], o: Keyed = {}): Promise<Header & { ids: Record<string, string>; tasks: Item[]; edges: Edge[] }> {
    const r = await this.b.call('planTasks', {
      channel,
      tasks: Object.entries(tasks).map(([key, t]) => ({ key, task: toTaskDraft(t) })),
      edges: edges.map((e) => ({ fromItem: e.from, toItem: e.to, type: e.type })),
      idempotencyKey: this.b.key(o.idempotencyKey),
    });
    return { ...fromHeader(r.header), ids: r.ids, tasks: r.tasks.map(fromItem), edges: r.edges.map(fromEdge) };
  }

  /** Tasks by channel (or prefix ending in "/"), states, owner, holder, labels. */
  async list(o: { channel?: string; states?: TaskState[]; owner?: string; holder?: string; labels?: string[]; before?: string; limit?: number } = {}): Promise<Header & { tasks: Item[]; more: boolean }> {
    const r = await this.b.call('listTasks', {
      channel: o.channel ?? '', states: (o.states ?? []).map((s) => taskState.number(s)), owner: o.owner, holder: o.holder, labels: o.labels ?? [], before: o.before, limit: o.limit,
    });
    return { ...fromHeader(r.header), tasks: r.tasks.map(fromItem), more: r.more };
  }

  /** The ready tasks the caller may claim, oldest ready first. */
  async ready(o: { channel?: string; labels?: string[]; limit?: number } = {}): Promise<Header & { tasks: Item[] }> {
    const r = await this.b.call('readyTasks', { channel: o.channel ?? '', labels: o.labels ?? [], limit: o.limit });
    return { ...fromHeader(r.header), tasks: r.tasks.map(fromItem) };
  }

  /**
   * Take a claim on a task, or on the oldest ready task in a channel (`{ readyIn, labels, waitMs }`). The claim's
   * fencing token is kept, and sent with this connection's writes as the claimant until the claim ends.
   */
  async claim(which: ClaimWhich, o: Keyed & { leaseMs?: number } = {}): Promise<ClaimResult> {
    const req: rq.ClaimTaskRequest = typeof which === 'string'
      ? { task: which, labels: [], leaseMs: o.leaseMs, idempotencyKey: this.b.key(o.idempotencyKey) }
      : { readyIn: which.readyIn, labels: which.labels ?? [], leaseMs: o.leaseMs, waitMs: which.waitMs, idempotencyKey: this.b.key(o.idempotencyKey) };
    const waitMs = typeof which === 'string' ? undefined : which.waitMs;
    const r = await this.b.call('claimTask', req, waitMs === undefined ? undefined : waitMs + 15_000);
    const task = fromItem(must(r.task, 'task'));
    const claim = fromClaim(must(r.claim, 'claim'));
    this.b.hold(task.id, claim, task.shortKey);
    return { ...fromHeader(r.header), task, claim };
  }

  /** The heartbeat: start the lease again, report progress and a phase. Cancellation comes back as ClaimLostError. */
  async renew(task: string, o: Fenced & { leaseMs?: number; progress?: string; phase?: Phase } = {}): Promise<Header & { claim: Claim; state: TaskState | 'unknown' }> {
    return this.b.fenced(task, o.claimToken, true, async (claimToken) => {
      const r = await this.b.call('renewClaim', { task, claimToken: claimToken!, leaseMs: o.leaseMs, progress: o.progress, phase: o.phase === undefined ? 0 : phaseWord.number(o.phase) });
      const claim = fromClaim(must(r.claim, 'claim'));
      if (this.b.claim(task)?.token === claimToken) this.b.hold(task, claim);
      return { ...fromHeader(r.header), claim, state: taskState.name(r.state) };
    });
  }

  /** Give the task back (open again, or failed past the attempts cap); the claim is forgotten. */
  async release(task: string, o: Fenced & { reason?: string } = {}): Promise<TaskItemResult> {
    return this.b.fenced(task, o.claimToken, true, async (claimToken) => {
      const r = await this.b.call('releaseClaim', { task, claimToken: claimToken!, reason: o.reason, phase: 0 });
      this.forget(task, claimToken);
      return { ...fromHeader(r.header), task: fromItem(must(r.task, 'task')) };
    });
  }

  /** The holder waits on an answer (input_required): post `ask` in the task's thread, to its owner unless `to` is set. */
  async block(task: string, ask: Draft | string, o: Fenced & Keyed & { leaseMs?: number } = {}): Promise<TaskItemResult & { ask: Item | null; deliveries: Delivery[] }> {
    const key = this.b.key(o.idempotencyKey);
    return this.b.fenced(task, o.claimToken, true, async (claimToken) => {
      const r = await this.b.call('blockTask', { task, claimToken: claimToken!, ask: toDraft(ask), leaseMs: o.leaseMs, idempotencyKey: key });
      return { ...fromHeader(r.header), task: fromItem(must(r.task, 'task')), ask: fromItemOpt(r.ask), deliveries: r.deliveries.map(fromDelivery) };
    });
  }

  /** The answer came: back to the state before the block. */
  async unblock(task: string, o: Fenced = {}): Promise<TaskItemResult> {
    return this.b.fenced(task, o.claimToken, true, async (claimToken) => {
      const r = await this.b.call('unblockTask', { task, claimToken: claimToken! });
      return { ...fromHeader(r.header), task: fromItem(must(r.task, 'task')) };
    });
  }

  /**
   * Done, with a result: as the holder (the token this connection holds), or, holding no claim (or `claimToken:
   * null`), as the owner or with `assign`, which ends any claim.
   */
  async complete(task: string, result?: Partial<TaskResult> | string, o: Fenced & { ifRevision?: number } = {}): Promise<TaskItemResult & { readied: string[] }> {
    return this.b.fenced(task, o.claimToken, false, async (claimToken) => {
      const r = await this.b.call('completeTask', { task, claimToken, result: toResult(result), ifRevision: o.ifRevision });
      this.forget(task, claimToken);
      return { ...fromHeader(r.header), task: fromItem(must(r.task, 'task')), readied: r.readied };
    });
  }

  /** Failed, with a result: as `complete`. */
  async fail(task: string, result?: Partial<TaskResult> | string, o: Fenced & { ifRevision?: number } = {}): Promise<TaskItemResult> {
    return this.b.fenced(task, o.claimToken, false, async (claimToken) => {
      const r = await this.b.call('failTask', { task, claimToken, result: toResult(result), ifRevision: o.ifRevision });
      this.forget(task, claimToken);
      return { ...fromHeader(r.header), task: fromItem(must(r.task, 'task')) };
    });
  }

  /** Not wanted any more: the owner or `assign`. */
  async cancel(task: string, o: { reason?: string; ifRevision?: number } = {}): Promise<TaskItemResult> {
    const r = await this.b.call('cancelTask', { task, reason: o.reason, ifRevision: o.ifRevision });
    this.b.hold(task, null);
    return { ...fromHeader(r.header), task: fromItem(must(r.task, 'task')) };
  }

  /** Change a task's owner, the actor it is pinned to (or `unpin`), or its attempts cap: `assign`. */
  async assign(task: string, change: { owner?: ActorLike; pinned?: ActorLike; unpin?: boolean; maxAttempts?: number; ifRevision?: number }): Promise<TaskItemResult> {
    const r = await this.b.call('assignTask', { task, owner: toActorOpt(change.owner), pinned: toActorOpt(change.pinned), unpin: change.unpin ?? false, maxAttempts: change.maxAttempts, ifRevision: change.ifRevision });
    return { ...fromHeader(r.header), task: fromItem(must(r.task, 'task')) };
  }

  /** Add an edge `from` → `to` of a type ("blocks": `to` waits on `from`). Cycle-checked when it blocks. */
  async link(from: string, to: string, type: string, o: Keyed & { data?: { [key: string]: Json } } = {}): Promise<Header & { edge: Edge; existed: boolean }> {
    const r = await this.b.call('link', { fromItem: from, toItem: to, type, data: o.data, idempotencyKey: this.b.key(o.idempotencyKey) });
    return { ...fromHeader(r.header), edge: fromEdge(must(r.edge, 'edge')), existed: r.existed };
  }

  /** Remove an edge: by its id, or by its ends and type. */
  async unlink(edge: string | { from: string; to: string; type: string }): Promise<Header & { edge: Edge | null; readied: string[] }> {
    const r = await this.b.call('unlink', typeof edge === 'string' ? { edge } : { ends: { fromItem: edge.from, toItem: edge.to, type: edge.type } });
    return { ...fromHeader(r.header), edge: r.edge ? fromEdge(r.edge) : null, readied: r.readied };
  }

  /**
   * Claim a task (an id, or `{ readyIn, labels, waitMs }`), run `fn` while renewing the claim every `renewAfterMs`,
   * and settle by fn's outcome (spec/board.md §6.7): its value completes the task; a throw fails it with the error's
   * message, and run rethrows. A renewal answered with claim-lost aborts `ctx.signal`; run then settles nothing and
   * rejects with the ClaimLostError once fn has returned.
   */
  async run<T>(which: ClaimWhich, fn: (ctx: RunContext) => Promise<T> | T, o: RunOptions<T> = {}): Promise<RunResult<T>> {
    const target: ClaimWhich = typeof which === 'string' ? which : { readyIn: which.readyIn, labels: which.labels ?? o.labels, waitMs: which.waitMs ?? o.waitMs };
    const c = await this.claim(target, { leaseMs: o.leaseMs, idempotencyKey: o.idempotencyKey });
    const taskId = c.task.id;
    const token = c.claim.token;
    const abort = new AbortController();
    let lost: ClaimLostError | null = null;
    let stopped = false;
    let timer: NodeJS.Timeout | null = null;
    let inflight: Promise<void> = Promise.resolve();
    let renewAfter = c.claim.renewAfterMs;

    const schedule = (ms: number) => {
      if (stopped) return;
      if (timer) clearTimeout(timer);
      timer = setTimeout(() => {
        timer = null;
        inflight = renew({});
      }, Math.max(0, ms));
    };
    const renew = async (r: { progress?: string; phase?: Phase }): Promise<void> => {
      if (stopped) return;
      try {
        const res = await this.renew(taskId, { claimToken: token, leaseMs: o.leaseMs, ...r });
        renewAfter = res.claim.renewAfterMs || renewAfter;
        schedule(renewAfter);
      } catch (e) {
        if (stopped) return;
        if (e instanceof ClaimLostError) {
          lost = e;
          stopped = true;
          this.b.hold(taskId, null);
          abort.abort(e);
          return;
        }
        o.onRenewError?.(e);
        // Not an answer about the claim (no server, a brake): try again well before the lease runs out.
        schedule(Math.min(1000, Math.max(10, renewAfter / 8)));
        if (r.progress !== undefined || r.phase !== undefined) throw e;
      }
    };
    schedule(renewAfter);

    const ctx: RunContext = {
      task: c.task,
      claim: c.claim,
      signal: abort.signal,
      progress: async (text, phase) => {
        if (lost) throw lost;
        await inflight.catch(() => {});
        inflight = renew({ progress: text, phase });
        await inflight;
        if (lost) throw lost;
      },
    };

    const halt = async () => {
      stopped = true;
      if (timer) clearTimeout(timer);
      timer = null;
      await inflight.catch(() => {});
    };

    let value: T;
    try {
      value = await fn(ctx);
    } catch (e) {
      await halt();
      if (lost) throw lost;
      const text = e instanceof Error ? e.message || String(e) : String(e);
      await this.fail(taskId, { text: text.slice(-4096) }, { claimToken: token });
      throw e;
    }
    await halt();
    if (lost) throw lost;
    const result = o.result ? o.result(value) : typeof value === 'string' ? value : value !== null && typeof value === 'object' && ('text' in value || 'data' in value || 'refs' in value) ? (value as Partial<TaskResult>) : undefined;
    const done = await this.complete(taskId, result, { claimToken: token });
    return { value, task: done.task, readied: done.readied };
  }

  private forget(task: string, token: number | undefined): void {
    if (token === undefined ? true : this.b.claim(task)?.token === token) this.b.hold(task, null);
  }
}

// ---------------------------------------------------------------- schemas and grants

export class Schemas {
  constructor(private readonly b: Board) {}

  /** Register a JSON Schema as name@version (immutable). `existed`: the same document was registered already. */
  async register(name: string, version: number, document: { [key: string]: Json }, o: Keyed = {}): Promise<Header & { schema: Schema; existed: boolean }> {
    const r = await this.b.call('registerSchema', { name, version, document, idempotencyKey: this.b.key(o.idempotencyKey) });
    return { ...fromHeader(r.header), schema: fromSchema(must(r.schema, 'schema')), existed: r.existed };
  }

  /** One schema; absent version: the highest. */
  async get(name: string, version?: number): Promise<Schema> {
    const r = await this.b.call('getSchema', { name, version });
    return fromSchema(must(r.schema, 'schema'));
  }

  /** The schemas under a name prefix, without their documents. */
  async list(prefix = ''): Promise<Schema[]> {
    const r = await this.b.call('listSchemas', { prefix });
    return r.schemas.map(fromSchema);
  }
}

export class Grants {
  constructor(private readonly b: Board) {}

  async list(principal?: string): Promise<Grant[]> {
    return (await this.b.call('listGrants', { principal })).grants.map(fromGrant);
  }

  /** Put a grant: no id, a new one; an id, replace it. */
  async put(grant: { id?: string; principal: string; profile?: string; pattern: string; verbs: string[] }, o: Keyed = {}): Promise<Grant> {
    const r = await this.b.call('putGrant', { grant: { id: grant.id ?? '', principal: grant.principal, profile: grant.profile ?? '', pattern: grant.pattern, verbs: grant.verbs, revision: 0 }, idempotencyKey: this.b.key(o.idempotencyKey) });
    return fromGrant(must(r.grant, 'grant'));
  }

  async delete(id: string): Promise<Header> {
    return fromHeader((await this.b.call('deleteGrant', { grant: id })).header);
  }

  /** Whether a principal may use a verb on a channel, and what decided (a grant's id, "token", or "default"). */
  async explain(principal: string, channel: string, verb: string, profile?: string): Promise<{ allowed: boolean; decidedBy: string; grant: Grant | null }> {
    const r = await this.b.call('explainGrant', { principal, profile, channel, verb });
    return { allowed: r.allowed, decidedBy: r.decidedBy, grant: r.grant ? fromGrant(r.grant) : null };
  }
}

function itemFilter(f: ItemFilter): { labels: string[]; refs: string[]; authors: string[]; kinds: string[] } {
  return { labels: f.labels ?? [], refs: f.refs ?? [], authors: f.authors ?? [], kinds: f.kinds ?? [] };
}

function fromThread(t: pb.ThreadSummary): ThreadSummary {
  return { root: fromItemOpt(t.root), replies: t.replies, last: fromItemOpt(t.last), unread: t.unread, following: t.following };
}
