/**
 * nativeFrames.ts
 *
 * The parts of native mode that are pure: how an agent's stdout becomes
 * frames, how the bridge's few control frames are told apart from the ACP
 * frames it never reads, and what is kept so a dropped connection can resume
 * without losing or repeating anything.
 */

export const BRIDGE_SUBPROTOCOL = "agentrq.bridge.1";
/** The same frames, with a server that can take a running turn over from another connection. */
export const TAKEOVER_SUBPROTOCOL = "agentrq.bridge.2";
/** A server picks the first one offered that it knows, so the newest leads. */
export const BRIDGE_SUBPROTOCOLS = [TAKEOVER_SUBPROTOCOL, BRIDGE_SUBPROTOCOL];
/** Names the turn a prompt starts, in the prompt's `_meta`. The agent never sees it. */
export const TURN_META = "agentrq.com/turn";
/** Tells AgentRQ that what follows is live, no longer the replay of a turn it took over. */
export const CAUGHT_UP = '{"jsonrpc":"2.0","method":"agentrq/caughtUp"}';
/** AgentRQ knows the prompt of a turn it took over by this id. */
export const TAKEN_PROMPT_ID = 0;
export const JOURNAL_MAX_BYTES = 16 * 1024 * 1024;
/** How many commands left running are named, and how much of each is shown. */
const MAX_COMMANDS_TOLD = 5;
const MAX_COMMAND_SHOWN = 300;
/** What may wait behind a replay: a turn's journal, and as much again said since. */
export const REPLAY_BACKLOG_MAX_BYTES = 2 * JOURNAL_MAX_BYTES;
export const CONTROL_PREFIX = '{"agentrqBridge":';
export const REPLAY_MAX_FRAMES = 1024;
export const REPLAY_MAX_BYTES = 8 * 1024 * 1024;
export const MAX_LINE_BYTES = 16 * 1024 * 1024;
/** What an `exit` report carries of the agent's stderr: its last lines, within a size cap. */
export const STDERR_TAIL_LINES = 40;
export const STDERR_TAIL_BYTES = 8 * 1024;

export interface Control {
  agentrqBridge: string;
  connectionId?: string;
  resumed?: boolean;
  received?: number;
  graceSeconds?: number;
  lines?: string[];
  /** The agent's exit code on `exit`; the error's name on `error`. */
  code?: number | string | null;
  signal?: string | null;
  reason?: string;
  error?: string;
  message?: string;
  /** `turn`: the running turn on offer, with none of these when there is none. */
  taskId?: string;
  sessionId?: string;
  turn?: string;
  session?: SessionInfo;
  /** `turn`, from AgentRQ: whether it took the turn over. */
  accepted?: boolean;
}

/** What the agent said of a session when it opened it, kept up to date. */
export interface SessionInfo {
  modes?: unknown;
  configOptions?: unknown;
}

/** A control frame is recognised by its first bytes alone; ACP frames are never parsed. */
export function isControl(frame: string): boolean {
  return frame.startsWith(CONTROL_PREFIX);
}

export function encodeControl(c: Control): string {
  const { agentrqBridge, ...rest } = c;
  return JSON.stringify({ agentrqBridge, ...rest });
}

export function decodeControl(frame: string): Control | undefined {
  try {
    const c = JSON.parse(frame) as Control;
    return typeof c?.agentrqBridge === "string" ? c : undefined;
  } catch {
    return undefined;
  }
}

/**
 * Turns stdout chunks into complete lines; the agent speaks newline-delimited
 * JSON. A line that grows past `maxLength` before its newline arrives is
 * dropped whole, and `onOversize` is told, rather than held in memory for ever.
 */
export class LineSplitter {
  private rest = "";
  private skipping = false;

  constructor(
    private readonly maxLength = Infinity,
    private readonly onOversize: () => void = () => {},
  ) {}

  push(chunk: string): string[] {
    if (this.skipping) {
      const nl = chunk.indexOf("\n");
      if (nl === -1) {
        return [];
      }
      this.skipping = false;
      chunk = chunk.slice(nl + 1);
      this.rest = "";
    }
    const parts = (this.rest + chunk).split("\n");
    this.rest = parts.pop()!;
    const out: string[] = [];
    for (const raw of parts) {
      const line = raw.endsWith("\r") ? raw.slice(0, -1) : raw;
      if (line.length === 0) continue;
      if (Buffer.byteLength(line) > this.maxLength) {
        this.onOversize();
        continue;
      }
      out.push(line);
    }
    if (Buffer.byteLength(this.rest) > this.maxLength) {
      this.rest = "";
      this.skipping = true;
      this.onOversize();
    }
    return out;
  }
}

/**
 * The frames sent to the server that it has not acknowledged, oldest first.
 * The same rules as the server's ring: an ack trims the head, a resume replays
 * what is past the server's count, and overflow means no resume is possible.
 */
export class ReplayRing {
  private frames: string[] = [];
  private head = 0;
  private first = 1;
  private bytes = 0;
  private total = 0;
  private broken = false;

  /** Every frame pushed since the last reset. */
  get sent(): number {
    return this.total;
  }

  /** False once the ring has overflowed: what it lost cannot be replayed. */
  get resumable(): boolean {
    return !this.broken;
  }

  push(f: string): void {
    this.total++;
    if (this.broken) return;
    this.frames.push(f);
    this.bytes += Buffer.byteLength(f);
    if (this.frames.length - this.head > REPLAY_MAX_FRAMES || this.bytes > REPLAY_MAX_BYTES) this.lose();
  }

  /** Gives the frames up: the connection cannot be resumed any more. */
  lose(): void {
    this.broken = true;
    this.frames = [];
    this.head = 0;
    this.bytes = 0;
  }

  /** Whether half the ring is still free with this frame in it, for a sender that can wait. */
  hasRoom(f: string): boolean {
    const waiting = this.frames.length - this.head;
    return waiting === 0 || (waiting < REPLAY_MAX_FRAMES / 2 && this.bytes + Buffer.byteLength(f) <= REPLAY_MAX_BYTES / 2);
  }

  ack(received: number): void {
    if (received > this.total) return;
    while (this.head < this.frames.length && this.first <= received) {
      this.bytes -= Buffer.byteLength(this.frames[this.head++]);
      this.first++;
    }
    // Compact once the dead head is the bigger half, so trimming stays O(1) amortised.
    if (this.head > 0 && this.head * 2 >= this.frames.length) {
      this.frames = this.frames.slice(this.head);
      this.head = 0;
    }
  }

  after(received: number): string[] | undefined {
    if (this.broken || received < 0 || received > this.total || received + 1 < this.first) {
      return undefined;
    }
    return this.frames.slice(this.head + received + 1 - this.first);
  }

  reset(): void {
    this.frames = [];
    this.head = 0;
    this.first = 1;
    this.bytes = 0;
    this.total = 0;
    this.broken = false;
  }
}

/**
 * What the agent has said in the turn it is running, oldest first, so that a
 * new AgentRQ connection can be told all of it. Past the size cap it is
 * dropped whole: a turn with a gap is not one to hand over.
 */
export class TurnJournal {
  private entries: { line: string; request?: string | number }[] = [];
  /** Kept past the limit, so a turn too long to hand over still has its requests closed. */
  private readonly requests = new Set<string | number>();
  private bytes = 0;
  private broken = false;

  constructor(private readonly maxBytes = JOURNAL_MAX_BYTES) {}

  get complete(): boolean {
    return !this.broken;
  }

  /** `request` is the id of a line that is a request of the agent's. */
  push(line: string, request?: string | number): void {
    if (request !== undefined) this.requests.add(request);
    if (this.broken) return;
    this.bytes += Buffer.byteLength(line);
    if (this.bytes > this.maxBytes) {
      this.broken = true;
      this.entries = [];
      return;
    }
    this.entries.push({ line, request });
  }

  /** Whether the turn is where the agent made this request. */
  asked(request: string | number): boolean {
    return this.requests.has(request);
  }

  /** The turn so far, with only the requests that are still `open`. */
  lines(open: (request: string | number) => boolean): string[] {
    return this.entries.filter((e) => e.request === undefined || open(e.request)).map((e) => e.line);
  }
}

/** Where the bridge connects: AgentRQ's ACP v1 endpoint, on the host .mcp.json names. */
export function nativeEndpoint(mcpUrl: string, override?: string): string {
  if (override) {
    new URL(override);
    return override;
  }
  const u = new URL(mcpUrl);
  u.protocol = ["https:", "wss:"].includes(u.protocol) ? "wss:" : "ws:";
  u.pathname = "/api/acp/v1";
  u.search = "";
  u.hash = "";
  return u.toString();
}

/** An address as a message may show it: without the parts that can sign someone in. */
export function shownAddress(url: string): string {
  return url.replace(/[?#].*$/s, "").replace(/^([^/]*\/\/)?[^/]*@/, "$1");
}

/** The same endpoint over plain HTTP, for the preflight GET. */
export function preflightUrl(endpoint: string): string {
  const u = new URL(endpoint);
  if (u.protocol === "wss:") u.protocol = "https:";
  else if (u.protocol === "ws:") u.protocol = "http:";
  return u.toString();
}

/** The workspace token, from the URL's ?token= (as agentrqd writes it) or a header. */
export function tokenFrom(server: { url?: string; headers?: Record<string, string> }): string | undefined {
  const t = server.url && URL.canParse(server.url) ? new URL(server.url).searchParams.get("token") : null;
  if (t) return t;
  const auth = Object.entries(server.headers ?? {}).find(([k]) => k.toLowerCase() === "authorization")?.[1];
  return auth?.startsWith("Bearer ") ? auth.slice("Bearer ".length) : undefined;
}

export interface NativeHeaderOptions {
  token: string;
  bridgeVersion: string;
  cwd: string;
  platform: string;
  agentId?: string;
  modelId?: string;
  effort?: string;
  /** The session mode AgentRQ sets on each new session. */
  modeId?: string;
  permissionTimeoutMinutes?: number;
  authMethodId?: string;
  resume?: { connectionId: string; received: number };
  /** Stable for the life of one agent process, so AgentRQ can tell a kept agent from a new one. */
  agentInstance?: string;
  /** The session agentrqd started this gateway as: AgentRQ ends the connection when agentrqd says the session has. */
  machineSession?: string;
}

/** Where agentrqd names that session. The agent does not inherit it: a gateway it starts is not that session. */
export const MACHINE_SESSION_ENV = "AGENTRQ_MACHINE_SESSION";

/**
 * The working directory as a header can carry it.
 *
 * Header values are bytes, and the built-in WebSocket refuses anything past
 * Latin-1 outright (a CJK path threw) and sends Latin-1 itself as the wrong
 * bytes. So everything outside printable ASCII is percent-encoded as UTF-8,
 * and so is `%` itself. An ASCII path is sent unchanged, and an encoded one
 * still starts the way it did, so it still reads as absolute. The agent never
 * sees this value: see `prepareSessionRequest`.
 */
export function headerSafeCwd(cwd: string): string {
  return cwd.replace(/[^\x20-\x24\x26-\x7e]+/gu, (run) => encodeURIComponent(run));
}

/** As much of an agent's name as AgentRQ takes. */
const AGENT_NAME_MAX = 128;

/**
 * The agent's name as a header can carry it, or undefined when it is too long
 * for AgentRQ, which only shows it. Plain ASCII stays as it is.
 */
function headerSafeAgent(name: string): string | undefined {
  const safe = /[^\x20-\x7e]/.test(name) ? headerSafeCwd(name) : name;
  return safe.length <= AGENT_NAME_MAX ? safe : undefined;
}

export function upgradeHeaders(o: NativeHeaderOptions): Record<string, string> {
  const h: Record<string, string> = {
    Authorization: `Bearer ${o.token}`,
    "X-AgentRQ-Bridge-Version": o.bridgeVersion,
    "X-AgentRQ-Cwd": headerSafeCwd(o.cwd),
    "X-AgentRQ-Platform": o.platform,
  };
  const agent = o.agentId && headerSafeAgent(o.agentId);
  if (agent) h["X-AgentRQ-Agent"] = agent;
  if (o.modelId) h["X-AgentRQ-Agent-Model"] = o.modelId;
  if (o.effort) h["X-AgentRQ-Agent-Effort"] = o.effort;
  if (o.modeId) h["X-AgentRQ-Agent-Mode"] = o.modeId;
  if (o.permissionTimeoutMinutes !== undefined) h["X-AgentRQ-Permission-Timeout"] = String(o.permissionTimeoutMinutes);
  if (o.authMethodId) h["X-AgentRQ-Auth-Method"] = o.authMethodId;
  if (o.agentInstance) h["X-AgentRQ-Agent-Instance"] = o.agentInstance;
  if (o.machineSession) h["X-AgentRQ-Machine-Session"] = o.machineSession;
  if (o.resume) h["X-AgentRQ-Resume"] = `${o.resume.connectionId}:${o.resume.received}`;
  return h;
}

/** Keeps `commands`, by tool call id, as a session update tells of a command's start or end. */
export function noteCommand(commands: Map<string, string>, update: Record<string, unknown>): void {
  if (update.sessionUpdate !== "tool_call" && update.sessionUpdate !== "tool_call_update") return;
  if (typeof update.toolCallId !== "string") return;
  if (update.status === "completed" || update.status === "failed") {
    commands.delete(update.toolCallId);
  } else if (update.status === "in_progress") {
    const command = (update.rawInput as { command?: unknown } | null | undefined)?.command;
    const ran = update.kind === "execute" && typeof command === "string" ? command : "";
    // A command that reads or searches is shown as that, without the command itself.
    if (!ran && update.name !== "exec_command") return;
    const shown = (typeof update.title === "string" && update.title) || ran;
    if (shown) commands.set(update.toolCallId, shown);
  }
}

/** What the person is told of commands a stopped turn left running, undefined when there is nothing to tell. */
export function commandsLeftNote(result: unknown, commands: ReadonlyMap<string, string>): string | undefined {
  if ((result as { stopReason?: unknown } | undefined)?.stopReason !== "cancelled" || commands.size === 0) return undefined;
  const shown = [...commands.values()].slice(0, MAX_COMMANDS_TOLD).map((c) => {
    const text = c.length > MAX_COMMAND_SHOWN ? `${c.slice(0, MAX_COMMAND_SHOWN)}…` : c;
    // A fence longer than any run of backticks in the command, so that it cannot end the block.
    const fence = "`".repeat(Math.max(3, ...[...text.matchAll(/`+/g)].map((m) => m[0].length + 1)));
    return `${fence}\n${text}\n${fence}`;
  });
  const more = commands.size - shown.length;
  // Only that no end was reported is known: one that ended just as the turn did may be told of too.
  const what = commands.size === 1 ? "this command ended. It" : "these commands ended. They";
  return `\n\n⚠️ The turn was stopped, but the agent did not say that ${what} may still be running on the machine:\n\n${shown.join("\n\n")}${more > 0 ? `\n\nand ${more} more` : ""}`;
}

/** Reconnect delay: one second doubling to half a minute, with ±20% jitter so many bridges do not reconnect in step. */
export function backoffMs(attempt: number, random: () => number = Math.random): number {
  const base = Math.min(1000 * 2 ** attempt, 30_000);
  return Math.round(base * (0.8 + 0.4 * random()));
}

/**
 * What the preflight's answer says about trying again.
 *
 * `never`: AgentRQ itself refuses this gateway, and will go on refusing it.
 * `unsure`: AgentRQ says the token has no access to the workspace. A deleted
 * workspace is answered so, but so is a lookup that failed in a server that is
 * starting or being upgraded, so it counts only once it has lasted.
 * `later`: everything else — a server or a proxy that is down, busy, or not
 * the server at all yet.
 */
export interface Verdict {
  kind: "ok" | "never" | "unsure" | "later";
  /** What to tell the operator. */
  message: string;
  /** What the operator can do about a refusal. */
  advice?: string;
}

/** As much of an answer's body as a log line needs: a proxy answers a page. */
const BODY_SHOWN = 200;

export function preflightVerdict(url: string, status: number, authenticate: string, body: string): Verdict {
  if (status === 426) return { kind: "ok", message: "" };
  const shown = body.replace(/\s+/g, " ").trim();
  const said = shown ? `: ${shown.length > BODY_SHOWN ? `${shown.slice(0, BODY_SHOWN)}…` : shown}` : "";
  // AgentRQ's own refusals, told by their words: a proxy, a firewall or a
  // locked licence answers 401 or 403 too, and those pass.
  const badToken = status === 401 && (authenticate.includes('realm="agentrq"') || shown === "not a workspace access token");
  const refused = `AgentRQ refused the workspace token (HTTP ${status})${said}`;
  if (badToken) return { kind: "never", message: refused, advice: "put the workspace's current token in .mcp.json" };
  if (status === 403 && shown === "workspace is archived") {
    return { kind: "never", message: refused, advice: "unarchive the workspace" };
  }
  if (status === 403 && shown.includes("from another region")) {
    return { kind: "never", message: refused, advice: "point .mcp.json (or --acp-url) at the URL it names" };
  }
  if (status === 403 && shown === "no access to this workspace") {
    return {
      kind: "unsure",
      message: refused,
      advice: "check that the workspace exists and that .mcp.json has its current token",
    };
  }
  if (status === 404) {
    return {
      kind: "later",
      message: `${url} answers HTTP 404: this AgentRQ server does not offer ACP v1 (update the server), or a proxy has no server to send to yet`,
    };
  }
  // A sign-in wall (401, 403, 407 or a redirect), a locked licence or a rate
  // limit is not about the upgrade.
  const signIn = (status >= 300 && status < 400) || [401, 403, 407].includes(status);
  const hint = status < 500 && status !== 429 && !signIn ? ". A proxy in front of AgentRQ must pass Upgrade for /api/acp/" : "";
  return { kind: "later", message: `${url} answers HTTP ${status} instead of offering a WebSocket upgrade${said}${hint}` };
}

/** Respawn delay for an agent that exited: two seconds doubling to a minute. */
export function respawnDelayMs(exitsInWindow: number): number {
  return Math.min(2000 * 2 ** Math.max(0, exitsInWindow - 1), 60_000);
}

/** The agent's last stderr lines, newest kept, within the `exit` report's caps. */
export function stderrTail(lines: string[]): string[] {
  const kept = lines.slice(-STDERR_TAIL_LINES);
  let bytes = kept.reduce((n, l) => n + Buffer.byteLength(l), 0);
  let start = 0;
  while (start < kept.length && bytes > STDERR_TAIL_BYTES) {
    bytes -= Buffer.byteLength(kept[start++]);
  }
  return start > 0 ? kept.slice(start) : kept;
}

/** The JSON-RPC fields the bridge looks at, when a frame is one. */
export interface RpcShape {
  id?: string | number;
  method?: string;
  params?: Record<string, unknown>;
  result?: unknown;
  error?: { code?: number; message?: string };
  isResponse: boolean;
}

/**
 * Reads the envelope of an ACP frame, or undefined when it is not a JSON-RPC
 * object. The bridge reads only the envelope, and only for what it has to do
 * itself: keeping the working directory its own, and keeping an agent across a
 * new AgentRQ connection.
 */
export function rpcShape(frame: string): RpcShape | undefined {
  let m: any;
  try {
    m = JSON.parse(frame);
  } catch {
    return undefined;
  }
  if (!m || typeof m !== "object" || Array.isArray(m)) return undefined;
  const id = typeof m.id === "string" || typeof m.id === "number" ? m.id : undefined;
  const method = typeof m.method === "string" ? m.method : undefined;
  const params = m.params && typeof m.params === "object" && !Array.isArray(m.params) ? m.params : undefined;
  const error = m.error && typeof m.error === "object" && !Array.isArray(m.error) ? m.error : undefined;
  return { id, method, params, result: m.result, error, isResponse: method === undefined && id !== undefined };
}

/** What may be a number that a double cannot hold: 16 digits or more, an exponent, or minus zero. */
const LONG_NUMBER = /\d(?:\.?\d){15}|\d[eE]|-0(?!\d)/;

/**
 * Parses a frame that is changed and written again. A number that a double
 * would change is kept as it was written: AgentRQ and the agent may know more
 * of numbers than JavaScript does.
 */
export function parseExact(frame: string): any {
  if (!LONG_NUMBER.test(frame)) return JSON.parse(frame);
  const { rawJSON } = JSON as unknown as { rawJSON(text: string): unknown };
  const keep = (_key: string, value: unknown, context?: { source?: string }) =>
    typeof value === "number" && String(value) !== context!.source ? rawJSON(context!.source!) : value;
  try {
    return JSON.parse(frame, keep as (key: string, value: unknown) => unknown);
  } catch {
    // Nested too deep to look at every value, which plain parsing does not mind.
    return JSON.parse(frame);
  }
}

/** The requests that open a session and carry the directory a session runs in. */
export const SESSION_OPEN_METHODS: ReadonlySet<string> = new Set([
  "session/new",
  "session/load",
  "session/resume",
  "session/fork",
]);

/**
 * Fills in a request that opens a session with what only this process knows.
 *
 * The working directory is this process's own: the agent runs here, so that is
 * where it works — not a server's idea of it, not the header's ASCII-safe
 * spelling of it, and present even when AgentRQ sends none.
 *
 * The MCP servers are the ones from .mcp.json, ahead of whatever AgentRQ
 * offers; a server of AgentRQ's with the same name as one of them is left out,
 * so the agent is not handed one workspace twice.
 */
export function prepareSessionRequest(
  frame: string,
  cwd: string,
  servers: readonly unknown[] = [],
  adapt: (theirs: unknown[]) => unknown[] = (theirs) => theirs,
): string {
  if (!frame.includes("session/")) return frame;
  const shape = rpcShape(frame);
  if (!shape?.method || !SESSION_OPEN_METHODS.has(shape.method) || !shape.params) return frame;
  const m = parseExact(frame);
  m.params.cwd = cwd;
  const ours = new Set(servers.map((s) => (s as { name?: unknown }).name));
  const theirs: unknown[] = Array.isArray(m.params.mcpServers) ? m.params.mcpServers : [];
  const kept = adapt(theirs.filter((s) => !ours.has((s as { name?: unknown })?.name)));
  if (servers.length > 0 || kept.length !== theirs.length || kept.some((s, i) => s !== theirs[i])) m.params.mcpServers = [...servers, ...kept];
  return JSON.stringify(m);
}

/** What answers an agent's request that AgentRQ will now never answer. */
export function abandonedAnswer(id: string | number, method: string): string {
  if (method === "session/request_permission") {
    return JSON.stringify({ jsonrpc: "2.0", id, result: { outcome: { outcome: "cancelled" } } });
  }
  if (method === "elicitation/create") {
    return JSON.stringify({ jsonrpc: "2.0", id, result: { action: "cancel" } });
  }
  return JSON.stringify({
    jsonrpc: "2.0",
    id,
    error: { code: -32603, message: "AgentRQ reconnected before answering" },
  });
}

const TASK_HEADER_PREFIX =
  /^\s*(?:\[(?:Task|Reply to task|Response to task)\s+([A-Za-z0-9_-]+)\]|\[Task reassigned to agent\]\s+([A-Za-z0-9_-]+))\s*/i;

/**
 * The AgentRQ task a prompt is for, from the header AgentRQ starts every task
 * message with: `[Task <id>]`, `[Reply to task <id>]`, `[Response to task
 * <id>]` or `[Task reassigned to agent] <id>`. Only a header at the very start
 * counts, so text that merely mentions a task is never taken for one.
 */
export function taskIdOf(prompt: unknown): string | undefined {
  const first = Array.isArray(prompt) ? prompt[0] : undefined;
  const text = first && typeof first === "object" && typeof first.text === "string" ? first.text : "";
  const m = TASK_HEADER_PREFIX.exec(text);
  return m?.[1] ?? m?.[2];
}

/**
 * Extracts the human-readable text of a `session/prompt` request's `prompt`
 * array, stripping a leading `[Task <id>]` header if present so `announceTask`
 * does not repeat the task id twice.
 */
export function promptTextOf(prompt: unknown): string {
  if (!Array.isArray(prompt)) return "";
  const parts: string[] = [];
  for (const item of prompt) {
    if (item && typeof item === "object" && typeof item.text === "string") {
      parts.push(item.text);
    }
  }
  const combined = parts.join("\n").trim();
  const stripped = combined.replace(TASK_HEADER_PREFIX, "").trim();
  return stripped || combined;
}

/** The turn AgentRQ says a prompt starts, and the prompt without that note. */
export function takeTurnMeta(frame: string): { frame: string; taskId?: string; turn?: string } {
  if (!frame.includes(TURN_META)) return { frame };
  const m = parseExact(frame);
  const meta = m.params?._meta;
  const note = meta?.[TURN_META];
  if (note === undefined) return { frame };
  delete meta[TURN_META];
  if (Object.keys(meta).length === 0) delete m.params._meta;
  const named = typeof note?.taskId === "string" && typeof note?.turn === "string";
  return { frame: JSON.stringify(m), ...(named ? { taskId: note.taskId, turn: note.turn } : {}) };
}

/** The frame with its `params.sessionId` replaced. */
export function withSessionId(frame: string, sessionId: string): string {
  const m = parseExact(frame);
  m.params.sessionId = sessionId;
  return JSON.stringify(m);
}

/** The frame with its `params.requestId` replaced. */
export function withRequestId(frame: string, requestId: string | number): string {
  const m = parseExact(frame);
  m.params.requestId = requestId;
  return JSON.stringify(m);
}
