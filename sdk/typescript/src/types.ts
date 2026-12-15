// The public types (spec/sdk.md; the Rust SDK's crates/stig/sdk/src/types.rs and their JSON forms). Every result type
// has the fields of `mascc serve`'s answers with their wire names (the proto3 JSON names, camelCase); src/wire.ts makes
// them of the mascc.v1 messages. A field a newer server adds is ignored (never an error) until the generated code is
// made again from the newer proto/.

/** A 1-based, inclusive line range: [start, end]. */
export type Lines = [start: number, end: number];

export type Severity = 'high' | 'medium' | 'low' | 'info';

// ---------------------------------------------------------------- options

/** A policy object: the shape of `.mascc/policy.json`, whole or in part (`version` may be left out). */
export type PolicyInput = Record<string, unknown>;

export interface OpenOptions {
  /** Put on top of the policy files (or used alone with `policyFiles: false`). Validated by `open`. */
  policy?: PolicyInput;
  /** Read `.mascc/policy.json` and the local policy. Default true. */
  policyFiles?: boolean;
  /** Enable mascc for the repository if it isn't yet (runs `mascc setup --no-hooks`). Default true. */
  create?: boolean;
  /** Ignored: invalidations are pushed by the server (watch), not polled. Kept so that older code still compiles. */
  pollMs?: number;
  /** The mascc program. Default: the environment variable `MASCC_BIN`, else `mascc` on the PATH. */
  mascc?: string;
  /** Start `mascc serve` when no server answers. Default true. With false, `open` fails (code `connection`) instead. */
  autoStart?: boolean;
  /** How long to wait for a server this client started to answer, in ms. Default 5000. */
  startTimeoutMs?: number;
  /**
   * The TTL in seconds of the server lease each session of this Mascc gets at `begin`, kept alive while the Mascc is
   * open and revoked by `close`. Default 60. 0 (or null): no automatic leases.
   */
  leaseTtl?: number | null;
  /** The environment of the mascc processes this client starts. Default: this process's. */
  env?: NodeJS.ProcessEnv;
  /**
   * A coordinator on another machine: `<host>:<port>`, over TCP with TLS. Default: `MASCC_SERVER`, else the one a clone
   * joined with `mascc workspace join` names. With one, every call goes there, the store of this machine is not used,
   * and no server is ever started.
   */
  server?: string;
  /** The bearer token for `server`. Default: `MASCC_TOKEN`, else the joined clone's. */
  token?: string;
  /** The certificate file (PEM) the server's certificate must be signed by. Default: `MASCC_CA`, else the joined clone's. */
  ca?: string;
  /**
   * Only the warnings that match (the policy's `signals` fields, spec/policy.md): the server filters its `invalidate`
   * events and `invalidations()` by path glob, name and kind before it sends anything.
   */
  signals?: WarningFilter;
}

/**
 * What a listener wants to hear about: a warning matches when it matches every list that is not empty. `paths`:
 * workspace-relative globs (as in path rules); `names`: words or symbols, any case; `kinds`: finding ids and notice kinds.
 */
export interface WarningFilter {
  paths?: string[];
  names?: string[];
  kinds?: string[];
}

/** Options of `Transaction.invalidations`. */
export interface InvalidationsOptions {
  /** Only these (default: `open`'s `signals`); the coordinator keeps the others queued. */
  filter?: WarningFilter;
  /** Also the warnings held at the `digest` delivery level (a boundary of this listener's), and at `silent`. */
  digest?: boolean;
  silent?: boolean;
}

/**
 * A workspace: an isolated copy of the repository where one piece of work happens, of a kind (e.g. `git-worktree`).
 * Only its kind knows where it is; mascc names it by its id.
 */
export interface Workspace {
  /** Stable and unique across machines; never a path: `ws-` and 16 hexadecimal digits. */
  id: string;
  /** The repository it is a copy of (the key of the repository's state directory). */
  repository: string;
  /** Its kind: `git-worktree` (the only kind in this version). */
  kind: string;
  /** The machine (or sandbox) it is on. */
  machine: string;
  /** Where it is, in its kind's terms: for `git-worktree`, its root directory (absolute). */
  locator: string;
}

export interface BeginOptions {
  /**
   * The workspace this transaction happens in: a `Workspace`, a workspace id (`ws-` and 16 hexadecimal digits), or
   * any other string as a path to a directory inside a `git-worktree` workspace (relative to the current directory).
   */
  workspace: Workspace | string;
  /** The agent's name in other agents' warnings, e.g. 'planner-3'. Default: inferred from the session. */
  agent?: string;
  /** Your task id: a task keeps its identity (and its landing priority) across retries in new work. */
  task?: string;
  /** Your session id. Default: one per workspace (`sha1("sdk:" + the workspace's locator)`, first 16 hex digits). */
  session?: string;
  /**
   * The person this session works for, as your harness names them (local mode; ignored over TCP). Sessions of one
   * owner in one workspace are one party, and other users' warnings name the owner (spec/sdk.md, `begin`).
   */
  owner?: string;
}

export interface ValidateOptions {
  /** The integration branch. Default: the branch the workspace was created from. */
  target?: string;
  /** Also compare with other workspaces' work that hasn't landed. */
  live?: boolean;
}

/** `commit`'s compare-and-swap (spec/grpc.md): land only if the target's tip and the store's revision are still these. */
export interface Expect {
  targetTip?: string;
  revision?: number;
}

export interface LandOptions {
  /** The integration branch. Default: the branch the workspace was created from. */
  target?: string;
  /** Skip the conflict check (the checks still run). */
  force?: boolean;
  /** Validate, build the merge and run the checks, but don't land (`would-land`). */
  dryRun?: boolean;
  /** Checks for this work: they must pass now (and, with landing.accumulate, for every later landing). */
  accept?: string[];
  /** Tries when another landing moves the target meanwhile. Default 3. Ignored with `expect` (one attempt, from the expected tip). */
  maxAttempts?: number;
  /** Never defer: reject instead of waiting for other work to land. */
  noDefer?: boolean;
  /** Compare-and-swap: fails with code `conflict` (and the current values) if the target or the store moved. */
  expect?: Expect;
}

export interface PrepareOptions {
  target?: string;
}

export interface AbortOptions {
  reason?: string;
  /** Keep the task's landing reservation: the task will be done again. */
  redo?: boolean;
  /** The old spelling of `redo: true` is `release: false`. */
  release?: boolean;
}

/** Only 'read-uncommitted' is supported for now: other values fail with code `unsupported`. */
export interface ReadOptions {
  isolation: 'read-uncommitted' | (string & {});
}

// ---------------------------------------------------------------- observations

/** The agent read a file (or part of it). */
export interface ReadObservation {
  kind: 'read';
  /** Relative to the transaction's workspace, or absolute. */
  path: string;
  /** The lines it saw, in the coordinates of the version it read. Default: the whole file. */
  lines?: Lines;
  /** The text it read. Default: the file as it is on disk now. */
  content?: string;
  /** Git blob id of the version it read. Default: computed from `content`. */
  versionBefore?: string;
}

/** The agent changed a file. Give `before` when you can: it tells mascc which lines and symbols changed. */
export interface WriteObservation {
  kind: 'write';
  path: string;
  /** The text before the write; null if the write created the file. */
  before?: string | null;
  /** The text after the write; null if the write deleted the file. Default: the file as it is on disk now. */
  after?: string | null;
  /** The new lines (after the write). Default: computed from `before` and `after`. */
  lines?: Lines;
  /** The lines the write replaced (before it). Default: computed from `before` and `after`. */
  oldLines?: Lines;
  versionBefore?: string;
  versionAfter?: string;
  /** The tool call that made the change, e.g. { name: 'Edit', input: { file_path, old_string, new_string } }. */
  tool?: { name: string; input: Record<string, unknown> };
}

/** The agent searched (grep, glob): at landing, mascc checks the search would still find the same files. */
export interface SearchObservation {
  kind: 'search';
  /** A regular expression (grep), or a glob pattern when `glob` is true. */
  pattern: string;
  /** The files it found, relative to the workspace or absolute. */
  matches: string[];
  /** Where it searched. Default: the whole workspace. */
  path?: string;
  glob?: boolean;
}

export type Observation = ReadObservation | WriteObservation | SearchObservation;

/** What `observe` answered: the workspace's open transaction, and the automatic sync's result if one ran. */
export interface ObserveResult {
  txn: number | null;
  sync?: SyncResult;
}

// ---------------------------------------------------------------- invalidations

export interface Source {
  agent: string | null;
  /** Where the other work is: its workspace's locator (for `git-worktree`, its root directory). */
  workspace: string | null;
}

/** What an invalidation invalidates: one read or call of the transaction, with the two versions. */
export interface InvalidatedRead {
  path: string;
  symbol: string | null;
  /** 'read' (it read the file) or 'call' (its code calls the changed symbol, in `usePath`). */
  via: 'read' | 'call' | (string & {});
  lines: Lines | null;
  usePath?: string;
  /** Git blob id of the version this transaction read (null: not recorded). */
  versionRead: string | null;
  /** Git blob id of the new version, or the target commit that has it. */
  versionNow: string | null;
}

/** An invalidation: another transaction changed code this one read or calls. */
export interface Warning {
  /** Usually 'stale_read' or 'ww'; also the notification kinds 'checkpoint', 'landing', 'refresh'. */
  kind: string;
  severity: Severity | (string & {});
  /** Workspace-relative path of the file concerned. */
  path: string | null;
  /** The changed symbol that matters most, e.g. 'parse' or 'Cart.total'. */
  symbol?: string;
  /** What changed about it: 'signature', 'returns', 'body' or 'exports'. */
  facet?: string;
  from: Source;
  /** The sentence the agent reads. */
  text: string;
  /** False for warnings recorded but judged unable to affect the work. */
  relevant: boolean;
  /** Milliseconds since the epoch. */
  createdAt: number;
  read?: InvalidatedRead;
  /** The store revision it was delivered at. */
  asOf?: number;
  /** What a diff cannot tell; absent for a warning about this work's own state. */
  envelope?: Envelope;
  /** The hunks of the change that concern this work (a warning judged by names). */
  hunks: Hunk[];
  /** How many more hunks the change has. */
  moreHunks: number;
  /** 'interrupt', 'digest' or 'silent' (the policy's `signals.delivery`); '' when not known. */
  delivery: string;
}

/** One hunk of another work's change. */
export interface Hunk {
  path: string;
  /** '@@ -5,1 +5,1 @@'. */
  header: string;
  /** ' ' unchanged, '-' removed, '+' added. */
  lines: string[];
}

/** One of this work's reads or written lines that a change touches. */
export interface Touch {
  path: string;
  lines: Lines | null;
  /** 'read', 'wrote', 'calls'; matched by name only: 'uses', 'read-uses', 'removes'. */
  how: string;
  word: string | null;
}

/** What a warning carries besides its text and its diff. */
export interface Envelope {
  /**
   * `user` is set when it is another user than this work's. `host`: the host that continues the other work now (absent
   * for a released work); `work`: its global id `<host>:<id>`, the same on every host whose store has it (a work of
   * another host: `host` is not this one's). Data only: no text names them.
   */
  who: { agent: string | null; user: string | null; workspace: string | null; branch: string | null; host?: string; work?: string };
  why: { task: string | null; commitMessage: string | null };
  /** 'uncommitted', 'committed', 'landed' or 'dropped'. */
  state: string | null;
  /** The other agent is still working on it. */
  active: boolean | null;
  whyYou: Touch[];
  /** Before or after this work's read and write, by store revision; `relation`: 'after-write', 'before-write', 'after-read', 'before-read' or 'none'. */
  order: { change: number | null; read: number | null; write: number | null; relation: string } | null;
  /** Already merged into this work's workspace. */
  merged: boolean | null;
  /** A landing of this work now would be rejected for it. */
  blocksLanding: boolean | null;
  todo: string | null;
  /** News of another branch: the target the work is not on yet (`committed on feature/x, not on main`). */
  notOn: string | null;
}

/**
 * One delivery: the warnings, most severe first, as an array (the old TypeScript SDK's shape). `more`: how many are
 * left for the next delivery; `asOf` (not enumerable): the store revision they were computed at. On the wire this is
 * `{ warnings, more, asOf }`.
 */
/**
 * `noCommands`: the agent's harness runs mascc (`automation.lander: harness`): the texts name no mascc command, and
 * `format()` adds none.
 */
export type Warnings = Warning[] & { more: number; asOf?: number; held?: string; noCommands?: boolean };

// ---------------------------------------------------------------- leases

/** A transaction's store lease: `active`, `expired` (locks and reservation released; still open and landable), or `none`. */
export interface Lease {
  state: 'active' | 'expired' | 'none';
  /** When it expires, or expired (ms since the epoch); null: no lease yet. */
  expiresAt: number | null;
  /** The store revision of its last renewal. */
  renewedAt: number | null;
}

/** A server lease (spec/grpc.md "Leases"): `LeaseGrant`'s answer. */
export interface ServerLease {
  lease: number;
  ttl: number;
  session: string;
}

/** `LeaseRevoke`'s answer: the transactions it expired. */
export interface LeaseRevoked {
  lease: number;
  expired: number[];
}

/** The server's `Status`. */
export interface ServerStatus {
  server: string;
  /** The server's version (`<major>.<minor>.<patch>`). */
  version: string;
  pid: number;
  store: string;
  /** Open connections on the server's socket (the same as `grpcConnections`). */
  connections: number;
  hooks: number;
  watches: number;
  events: number;
  compactRevision: number;
  leases: { lease: number; session: string; ttl: number; left: number }[];
  /** Calls served. */
  grpcCalls: number;
  /** Open connections on the server's socket (the same as `connections`). */
  grpcConnections: number;
  revision: number;
}

// ---------------------------------------------------------------- uncommitted reads

export interface PeerWork {
  txnId: number | null;
  /** Its workspace's locator. */
  workspace: string;
  branch: string | null;
  /** "alice (workspace wt-a, branch a)". */
  who: string;
}

export interface Green {
  at: number;
  command: string | null;
  afterLastChange: boolean;
}

export interface PeerVersion {
  work: PeerWork;
  green: Green | null;
  path: string;
  symbol: string | null;
  renamedFrom?: string;
  /** 'uncommitted', 'committed, not landed', or null. */
  state: string | null;
  changedAt: number | null;
  /** null: they deleted the file (or removed the symbol). */
  text: string | null;
  lines: Lines | null;
  fileText: string | null;
  version: string | null;
}

/** What `read()` found; `text` is what `mascc diff --uncommitted <target>` prints. */
export interface UncommittedRead {
  target: string;
  kind: 'path' | 'symbol';
  path: string | null;
  peers: PeerVersion[];
  text: string;
}

// ---------------------------------------------------------------- sync

export type SyncSkipReason = 'not_clean' | 'in_progress_op' | 'budget' | 'policy' | 'no_change' | 'not_relevant' | 'failed';

export interface LandedWork {
  txnId: number;
  agent: string;
  files: string[];
}

export interface AdaptItem {
  symbol: string;
  path: string;
  change: string;
  now: { sig: string; returns: string | null } | null;
  sites: { at: string; old: boolean | null }[];
  callers?: { path: string; line: number; text: string }[];
}

export interface SyncMerged {
  result: 'merged';
  target: string;
  from: string;
  head: string;
  tip: string;
  fastForward: boolean;
  files: string[];
  landed: LandedWork[];
  adapt: AdaptItem[];
  text: string;
  ms: number;
}

export interface SyncSkipped {
  result: 'skipped';
  reason: SyncSkipReason;
  target: string | null;
  files: string[];
  detail: string;
  text: string | null;
  ms: number;
}

export type SyncResult = SyncMerged | SyncSkipped;

// ---------------------------------------------------------------- findings and landings

export interface FindingOther {
  commits?: string[];
  txnId?: number;
  sessionId?: string;
  /** Where the other work is: its workspace's locator. */
  workspace?: string;
}

/** A finding (spec/findings.md), without `callIds`. */
export interface Finding {
  kind: string;
  severity: Severity | (string & {});
  txnId: number;
  path: string | null;
  lines: Lines | null;
  otherLines: Lines | null;
  /** 'lines' | 'symbol' | 'file' | 'unknown'. */
  precision: string;
  live: boolean;
  other: FindingOther | null;
  message: string;
  symbols?: string[];
  defPath?: string;
  callers?: { path: string; line: number; text: string }[];
  direction?: string;
  violation?: string;
  /** 'error' | 'warn', when a policy was applied. */
  level?: string;
  diff?: string[];
}

export interface CheckRun {
  command: string;
  /** 'markers' | 'setup' | 'policy' | 'accumulated' | 'accept'. */
  source: string;
  ok: boolean;
  code: number | null;
  ms: number;
  timedOut?: boolean;
  output: string;
}

export type LandOutcome = 'landed' | 'rejected' | 'would-land' | 'deferred' | 'partial';

/** What `commit()` did (`mascc land`'s result). A rejection is a result, not an error. */
export interface LandResult {
  txnId: number;
  branch: string | null;
  target: string;
  result: LandOutcome;
  reason: string | null;
  /**
   * One sentence a harness can show a person as it is: what happened, and for work that did not land, the main
   * reason (the most severe blocking finding, else the first failed check, else `reason`), with how many more.
   */
  summary: string;
  blocking: Finding[];
  belowThreshold: number;
  checks: CheckRun[];
  attempts: number;
  targetTip: string | null;
  candidate: string | null;
  notified: number;
  resolved: string[];
  waitsFor: number[];
  reserved: string[];
  landedCheckpoints: string[];
  held: { commit: string; subject: string; why: string }[];
  validatedAt: string[];
  readVersion?: { linesChecked: number; uses: number };
  adopted?: string;
  foreignBase?: unknown;
  prepared?: { base: string | null; moved: boolean };
  unrecorded?: string[];
  /** `false`: no hook and no observation saw this work; judged from its diff alone, stale reads not checked. */
  readsRecorded?: false;
  /**
   * The work had landed already, so nothing was done now and `result` is `landed`: who landed it (`commit()`, `mascc
   * land`, or `mascc's automatic landing (automation.landing: on-turn)`), when (epoch ms) and as which commit. A
   * `commit()` sent again after its connection was lost, a second caller, or mascc's own landing at the end of a turn
   * (spec/sdk.md "Landing work twice").
   */
  alreadyLanded?: AlreadyLanded;
}

/** Who landed work that a later landing found landed already, when, and as which commit. */
export interface AlreadyLanded {
  by: string;
  at: number | null;
  commit: string | null;
}

/** What `prepare()` decided. */
export interface PrepareResult {
  txnId: number;
  prepared: boolean;
  target: string;
  /**
   * One sentence to show a person as it is, as `commit()`'s `summary`: "The changes are ready to land in main
   * (validated; its checks run when it lands)." or "The changes are not ready to land in main: <the main reason>."
   */
  summary: string;
  /** The target commit it was validated against. */
  base: string | null;
  blocking: Finding[];
  findings: Finding[];
  /** The store's revision after preparing: with `base`, what `commit({ expect })` compares. */
  revision: number;
  /** `false`: no hook and no observation saw this work; judged from its diff alone, stale reads not checked. */
  readsRecorded?: false;
}

/** What `abort()` did. */
export interface AbortResult {
  txnId: number;
  /** Its task's reservation was released. */
  released: boolean;
  /** The open transactions that read its unlanded changes, warned. */
  readersWarned: number[];
}

// ---------------------------------------------------------------- watch events

/** A watch event (spec/grpc.md "Watch"), flat: the fields of its kind beside `event`. `invalidate` events have the fields below. */
export interface WatchEvent {
  watch: string;
  revision: number;
  event: string;
  txn?: number;
  session?: string;
  [field: string]: unknown;
}

/**
 * `hook(payload, options)`: who the event is for. Each becomes the identity variable the hook would read from its
 * environment (`MASCC_AGENT`, `MASCC_OWNER`, `MASCC_TASK`, `MASCC_WORKSPACE`, `MASCC_SYNC`; the harness is
 * `hook --agent <harness>`): one server runs the hooks of every agent, user and workspace of the repository.
 */
export interface HookOptions {
  /** The agent's name in other agents' warnings (`MASCC_AGENT`). */
  agent?: string;
  /** The person the session works for (`MASCC_OWNER`): sessions of one owner in one workspace are one party. */
  owner?: string;
  /** The task (`MASCC_TASK`). */
  task?: string;
  /** The workspace, by id (`MASCC_WORKSPACE`), when the payload's `cwd` does not say it. */
  workspace?: string;
  /** `automation.sync` for this event (`MASCC_SYNC`). */
  sync?: 'off' | 'advise' | 'auto';
  /** The harness the payload comes from (`mascc hook --agent`): `claude-code` (default) or `codex`. */
  harness?: 'claude-code' | 'codex';
  /** The hook's working directory (absolute). Default: the payload's `cwd`, else this process's. */
  cwd?: string;
}

/** What a hook event answered: what `mascc hook` would print, and its exit code. */
export interface HookResult {
  exit: number;
  stdout: string;
  stderr: string;
  /** `stdout` as JSON (the harness's hook output: `hookSpecificOutput.additionalContext`, a deny), or null. */
  output: Record<string, unknown> | null;
}

/**
 * What `reloadPolicy()` found: the repository's policy files read now, compared with the policy mascc last recorded
 * (spec/sdk.md `reloadPolicy`).
 */
export interface PolicyReload {
  /** This call found and recorded a change (a `policy` event at `revision`); false when nothing changed, or when the server's tick saw it first. */
  changed: boolean;
  /** What changed, two levels deep (`profile`, `signals.events`, `automation.landing`, `isolation` ...). */
  keys: string[];
  /** Of these, what applies at once (to work in progress too), and what to new work only (the isolation level, where new workspaces go). */
  atOnce: string[];
  newWork: string[];
  /** One sentence: what changed and when it applies, or that nothing did. */
  summary: string;
  /** The profile in force: `awareness` or `isolation`. */
  profile: string;
  /** The effective policy, as `mascc policy show --json` prints it. */
  policy: Record<string, unknown>;
  /** The changed keys' values before and after. */
  before: Record<string, unknown>;
  after: Record<string, unknown>;
  /** The store's revision after the call. */
  revision: number;
}

/** Whom `state()` asks about, and how (spec/grpc.md "State"). */
export interface StateOptions {
  /**
   * The work: its transaction id (`'12'`), its workspace (id or name), its branch or its task. Absent: every open work
   * (at the outer level: every branch with a summary).
   */
  work?: string;
  /** `inner` (from the store and the workspaces) or `outer` (a branch, from refs and branch summaries). Absent: inner when the store has the work, else outer. */
  level?: 'inner' | 'outer';
  /** The user to ask for (signals.events: another user's open work comes without `ahead` and `fits`): a local harness may name one; over TCP it is the token's user. */
  as?: string;
}

/** A commit's author. */
export interface StateAuthor {
  name: string | null;
  email: string | null;
}

/** The work a state is of: at the inner level a transaction (as an event's `work`), at the outer level a branch. */
export type StateWork = InnerStateWork | OuterStateWork;

export interface InnerStateWork {
  txn: number | null;
  session: string | null;
  /** The session's label, else its harness. */
  agent: string | null;
  /** The user who owns the work. */
  owner: string;
  /** The workspace's id, and its name. */
  workspace: string;
  workspaceName: string | null;
  branch: string | null;
  task: string | null;
}

export interface OuterStateWork {
  branch: string;
  author: StateAuthor | null;
  /** The branch was published (pushed) with a summary. */
  published: boolean;
  summary: string | null;
}

/**
 * The landing a commit of the target came from, if mascc landed it: inner level `{txn, work, who, sentence}`, outer
 * level `{branch, who, sentence}`. `sentence`: "The changes landed in main.".
 */
export interface CommitLanding {
  txn?: number;
  /** Inner level: the work that landed it. */
  work?: InnerStateWork;
  /** Outer level: the branch that landed. */
  branch?: string;
  who: string | null;
  sentence: string;
  [field: string]: unknown;
}

/** A commit the work is behind (on the target) or ahead (its own). */
export interface StateCommit {
  commit: string;
  author: StateAuthor;
  subject: string;
  /** Commit time, in milliseconds since the epoch. */
  time: number;
  /** The landing it came from, null when it did not come from one. */
  landing: CommitLanding | null;
}

/** What the target has that the work lacks. */
export interface StateBehind {
  count: number;
  /** Who made those commits (the works, or authors, that landed them). */
  by: string[];
  commits: StateCommit[];
}

/** What the work has that the target lacks: its commits, the files they change, and its uncommitted files. */
export interface StateAhead {
  count: number;
  commits: StateCommit[];
  fileCount: number;
  files: string[];
  /** null: no uncommitted changes, or not known (`unknown` names `uncommitted`). */
  uncommitted: { fileCount: number; files: string[] } | null;
}

/** A unit (a file, its lines, its symbols) that syncing the target in would touch on both sides. */
export interface FitUnit {
  path: string;
  lines: Array<[number, number]>;
  whole?: true;
  symbols?: string[];
  names?: string[];
}

/** Whether syncing the target in would fit: `clean`, else the units both sides change; `at`: the commits it was worked out at. */
export interface StateFits {
  clean: boolean;
  units: FitUnit[];
  at: { work: string; target: string };
}

/** Where the work's landing stands. */
export interface StateLanding {
  status: 'none' | 'in-progress' | 'landed' | 'rejected' | 'deferred' | 'partial' | (string & {});
  by?: string;
  since?: number;
  commit?: string | null;
  at?: number | null;
  sentence?: string | null;
  findings?: unknown[];
  target?: string;
  [field: string]: unknown;
}

/**
 * Who lands the work: at the inner level mascc (`{by: 'mascc', when, else, policy}`) or the agent or harness
 * (`{by, when: 'manual', policy}`); at the outer level its owner (`{by: 'owner', who, how}`).
 */
export interface StateLander {
  by: 'mascc' | 'agent' | 'harness' | 'owner';
  when?: string;
  else?: string;
  policy?: unknown;
  who?: StateAuthor | null;
  how?: string;
  [field: string]: unknown;
}

/** As of when: the store's revision (inner), or the refs read and when they were fetched (outer; ms, null: never). */
export interface StateAsOf {
  revision?: number;
  refs?: Record<string, string | null>;
  fetchedAt?: number | null;
}

/**
 * Where one work stands against its target (spec/grpc.md "State"), as `mascc state --json` prints it
 * and as the `state` event carries it: behind, ahead, whether syncing the target in would fit, the landing, who lands,
 * as of when. What the level cannot know is named in `unknown` (`uncommitted`; `fits.uncommitted`: `fits` is of the
 * committed tip only; `landingAttempts` at the outer level; `fits` ...).
 */
export interface WorkState {
  level: 'inner' | 'outer';
  work: StateWork;
  /** The transaction's: `open`, `committed`, `aborted`; null at the outer level. */
  status: string | null;
  target: string | null;
  /** The work's commit, and the target's. */
  head: string | null;
  targetTip: string | null;
  behind: StateBehind | null;
  /** null when left out (`private`). */
  ahead: StateAhead | null;
  /** null: not worked out, or left out (`private`). */
  fits: StateFits | null;
  landing: StateLanding;
  lander: StateLander;
  asOf: StateAsOf;
  unknown: string[];
  /** Present when `ahead` and `fits` were left out: another user's open work, private under signals.events owners. */
  private?: string[];
  [field: string]: unknown;
}
