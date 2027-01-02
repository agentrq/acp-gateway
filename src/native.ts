/**
 * native.ts
 *
 * The ACP v1 bridge: AgentRQ speaks ACP itself, and this process moves lines.
 * Each line the agent writes becomes one WebSocket text frame and each frame
 * becomes one line on the agent's stdin. Besides the bridge's own control
 * frames, recognised by their prefix, it reads only the JSON-RPC envelope: to
 * give sessions this process's working directory, and to keep the agent — with
 * each task's session, and the turn it is running — across a new AgentRQ
 * connection.
 */
import { spawn as nodeSpawn, type ChildProcess } from "node:child_process";
import { randomUUID } from "node:crypto";
import { subscribe, unsubscribe } from "node:diagnostics_channel";
import type * as acp from "@agentclientprotocol/sdk";
import type { McpServerConfig } from "./config.js";
import { bridgeAcpServers, mapMcpServers } from "./mcpServers.js";
import { tokenStorePath } from "./mcpOAuth.js";
import {
  BRIDGE_SUBPROTOCOLS,
  CAUGHT_UP,
  LineSplitter,
  MAX_LINE_BYTES,
  ReplayRing,
  SESSION_OPEN_METHODS,
  STDERR_TAIL_LINES,
  TAKEN_PROMPT_ID,
  TAKEOVER_SUBPROTOCOL,
  TurnJournal,
  REPLAY_BACKLOG_MAX_BYTES,
  abandonedAnswer,
  backoffMs,
  commandsLeftNote,
  decodeControl,
  encodeControl,
  isControl,
  parseExact,
  noteCommand,
  preflightUrl,
  preflightVerdict,
  promptTextOf,
  respawnDelayMs,
  prepareSessionRequest,
  rpcShape,
  stderrTail,
  takeTurnMeta,
  taskIdOf,
  withRequestId,
  withSessionId,
  upgradeHeaders,
  MACHINE_SESSION_ENV,
  type Control,
  type RpcShape,
  type SessionInfo,
} from "./nativeFrames.js";
import { shownAddress, withoutAddress } from "./address.js";
import {
  findLoopbackRedirect,
  relayLoopbackRedirect,
  type AbortableAsker,
} from "./auth.js";
import { needsShell, spawnArgsFor, spawnTarget, terminateAgentProcess } from "./index.js";
import { AGENT_STDERR_TAIL_LENGTH, announceFinished, announceTask, debug, isVerbose } from "./log.js";
import { pkg } from "./version.js";

/** Close codes after which reconnecting cannot help: version mismatch, a terminal login, policy. */
const FATAL_CLOSES: ReadonlySet<number> = new Set([4002, 4003, 1008]);
/** Error codes the server sends before such a close. */
const FATAL_ERRORS: ReadonlySet<string> = new Set([
  "version_mismatch",
  "auth_required",
  "unauthorized",
  "workspace_archived",
]);
const ACK_EVERY = 64;
/** An agent that asks for a login again within this long of one is not logged in again. */
const LOGIN_RETRY_MS = 5 * 60_000;
/** How long an agent may take to go before its login starts all the same. */
const PARTING_MS = 2000;
const ACK_INTERVAL_MS = 1000;
const RESPAWN_LIMIT = 5;
const RESPAWN_WINDOW_MS = 5 * 60_000;
/** Closes in a row without a welcome before the preflight is asked before each try. */
const PREFLIGHT_AFTER_CLOSES = 5;
const PREFLIGHT_TIMEOUT_MS = 15_000;
/** How long "no access to this workspace" has to be the answer before it is believed. */
const NO_ACCESS_GIVE_UP_MS = 10 * 60_000;
/**
 * A longer gap between two such answers counts for nothing: it is longer than
 * the slowest try, so the machine slept or its clock was set forward.
 */
const NO_ACCESS_MAX_GAP_MS = 2 * 60_000;
/** How long a socket has to be welcomed in; without this a silent server holds it for minutes. */
const HANDSHAKE_TIMEOUT_MS = 30_000;
/** AgentRQ pings every 25 s: after three of those unheard the connection is dead. */
const SILENCE_MS = 75_000;
/**
 * A socket not pinged yet is given longer: a frame too large to arrive in time
 * is resumed once, and the replay comes ahead of any ping.
 */
const UNPINGED_SILENCE_MS = 5 * 60_000;
/** Where Node's WebSocket says that a ping arrived. */
const PING_CHANNEL = "undici:websocket:ping";
const SESSION_OPEN_WARN_MS = 15_000;
const HIGH_WATER = 8 * 1024 * 1024;
const LOW_WATER = 1024 * 1024;
const DRAIN_POLL_MS = 50;
const WS_OPEN = 1;
const MAX_TOOL_CALL_TITLES = 1024;
/** Session updates of which a new connection needs only the last. */
const LATEST_UPDATES: ReadonlySet<string> = new Set(["available_commands_update", "usage_update"]);
/** Session updates an offer describes the outcome of, so a journal has no use for them. */
const SESSION_UPDATES: ReadonlySet<string> = new Set(["current_mode_update", "config_option_update"]);
/**
 * How codex-acp names itself. It closes every command it ends with the turn, and
 * leaves open only one it lost sight of, which then runs on. Other agents may leave
 * any call open when they are stopped, so of them an open one says nothing.
 */
const CODEX_ACP = "@agentclientprotocol/codex-acp";
const SESSION_SET_METHODS: ReadonlySet<string> = new Set(["session/set_mode", "session/set_config_option"]);

/** Which `session/update` a frame is, "" for any other frame. */
const updateKind = (shape: RpcShape): string =>
  shape.method === "session/update"
    ? String((shape.params?.update as { sessionUpdate?: unknown } | undefined)?.sessionUpdate ?? "")
    : "";

/** The part of a WebSocket the bridge uses; the built-in one in production, a fake in tests. */
export interface BridgeSocket {
  /** The subprotocol the server picked, once open. */
  readonly protocol?: string;
  readonly readyState: number;
  readonly bufferedAmount: number;
  send(data: string): void;
  close(code?: number, reason?: string): void;
  onopen: ((ev: any) => void) | null;
  onmessage: ((ev: { data: unknown }) => void) | null;
  onclose: ((ev: { code: number; reason: string }) => void) | null;
  onerror: ((ev: any) => void) | null;
}

export type BridgeSocketCtor = new (
  url: string,
  init: { protocols: string[]; headers: Record<string, string> },
) => BridgeSocket;

export interface NativeOptions {
  acpCmdArgs: string[];
  env?: Record<string, string>;
  endpoint: string;
  token: string;
  agentId?: string;
  modelId?: string;
  effort?: string;
  modeId?: string;
  permissionTimeoutMinutes?: number;
  authMethodId?: string;
  cwd: string;
  WebSocketImpl?: BridgeSocketCtor;
  spawnImpl?: typeof nodeSpawn;
  fetchImpl?: typeof fetch;
  now?: () => number;
  random?: () => number;
  /**
   * Runs the agent's own login at this terminal, for an agent AgentRQ cannot
   * log in itself. Left out when there is no terminal: the bridge then stops
   * with AgentRQ's instructions instead.
   */
  login?: () => Promise<void>;
  /** Reads a line at the terminal until aborted, for relaying a loopback OAuth redirect. */
  askUntil?: AbortableAsker;
  /** Whether the terminal can be used right now; without it, it can. */
  inForeground?: () => boolean;
  /** The servers from .mcp.json, handed to every session the agent opens. */
  mcpServers?: McpServerConfig[];
  /** `process.versions.node`, for the Node 22 check. */
  nodeVersion?: string;
  exit?: (code: number) => void;
}

/**
 * The turn AgentRQ named in its last prompt. It outlives its answer, until the
 * next prompt: the connection may be lost before AgentRQ has filed that.
 */
interface Turn {
  id: string;
  taskId: string;
  /** The agent's own id for the session, and for the prompt. */
  sessionId: string;
  agentPromptId: string | number;
  promptId: string;
  journal: TurnJournal;
  /** The agent's answer to the prompt, as it sent it. */
  answer?: string;
  /** Codex's commands that have started and not ended, by tool call id: how each is shown. */
  commands: Map<string, string>;
}

interface Agent {
  child: ChildProcess;
  /** Sent as X-AgentRQ-Agent-Instance, so AgentRQ can tell this process from its replacement. */
  instance: string;
  /** The agent's answer to its one `initialize`, which a later AgentRQ connection is given instead. */
  initResult?: unknown;
  /** Set once this process is replaced or stopped: what it says after that is ignored. */
  replaced: boolean;
  ended: boolean;
  stderr: string[];
}

/** Whether this Node can run native mode: a built-in WebSocket that takes headers. */
export function nativeSupported(
  WS: unknown,
  nodeVersion: string = process.versions.node,
): boolean {
  return typeof WS === "function" && Number(nodeVersion.replace(/^v/, "").split(".")[0]) >= 22;
}

/**
 * Runs the bridge until it is told to stop. Resolves once it has stopped, after
 * handing its exit code to `exit`.
 */
export async function runNative(o: NativeOptions): Promise<void> {
  const exit: (code: number) => void = o.exit ?? process.exit.bind(process);
  const WS = o.WebSocketImpl ?? ((globalThis as { WebSocket?: unknown }).WebSocket as BridgeSocketCtor | undefined);
  if (!nativeSupported(WS, o.nodeVersion)) {
    console.error(
      "[acp-gateway] acp-gateway needs Node 22 or newer",
    );
    exit(1);
    return;
  }
  const Socket = WS as BridgeSocketCtor;
  const spawn = o.spawnImpl ?? nodeSpawn;
  const fetchImpl = o.fetchImpl ?? fetch;
  const now = o.now ?? Date.now;
  const random = o.random ?? Math.random;

  let resolveDone!: () => void;
  const done = new Promise<void>((resolve) => (resolveDone = resolve));

  const ring = new ReplayRing();
  /** ACP frames received from AgentRQ on this logical connection. */
  let received = 0;
  let unacked = 0;
  let connectionId: string | undefined;
  /** The last connection there was, which `connectionId` forgets once it cannot be resumed. */
  let lastConnectionId: string | undefined;
  let socket: BridgeSocket | undefined;
  /** True between the welcome and the close: until then agent lines only go into the ring. */
  let ready = false;
  /** The agent has not yet been bound to a server connection: a fresh welcome need not restart it. */
  let agentFresh = true;
  let attempt = 0;
  let closesWithoutWelcome = 0;
  /**
   * How long AgentRQ has answered "no access to this workspace" and nothing
   * else, and when it last did.
   */
  let noAccess: { lasted: number; at: number } | undefined;
  /** Whether the last preflight passed with the socket already failing. */
  let getPassed = false;
  /** What was last said of why AgentRQ cannot be reached, so it is said once. */
  let outage: string | undefined;
  /**
   * Of the current socket: whether it was welcomed, the wait for that, whether
   * the server has pinged it, and when it was last heard from.
   */
  let welcomed = false;
  let handshake: ReturnType<typeof setTimeout> | undefined;
  let pinged = false;
  let heardAt = 0;
  /** The message of a fatal error frame, waiting for the close that follows it. */
  let fatal: string | undefined;
  /** An `auth_required` this terminal can answer, waiting for the close that follows it. */
  let loginNeeded = false;
  let lastLogin: number | undefined;
  let stopped = false;
  /** Bumped when the agent exits: a reconnect scheduled before that must not run. */
  let generation = 0;
  let agent: Agent;
  /**
   * How many times the running agent has been kept across a new AgentRQ
   * connection. From the first time on, AgentRQ's request ids are sent on as
   * `"<epoch>:<id>"`, so an answer the agent gives to a request of an earlier
   * connection can never be taken for the answer to a new one.
   */
  let epoch = 0;
  /** The id the agent sees → the id AgentRQ sent, for requests of this epoch. */
  const requestIds = new Map<string, string | number>();
  /** AgentRQ's `initialize`, sent on to the agent and not yet answered. */
  let initRequestId: string | number | undefined;
  /** The active connection's `initialize` id waiting on an earlier connection's in-flight `initialize`. */
  let pendingInitServerId: string | number | undefined;
  /** Agent-side request id → agent session id for in-flight `session/close` or `session/delete`. */
  const closingSessions = new Map<string, string>();
  /** Agent-side request id → task id for in-flight `session/prompt` requests. */
  const promptTasks = new Map<string, string | undefined>();
  /** Agent-side request id → method id for in-flight `authenticate` requests from AgentRQ. */
  const authRequests = new Map<string, string>();
  /** Agent-side request id → tracking state for in-flight `session/new`, `session/load`, `session/resume`, `session/fork`. */
  const sessionOpenRequests = new Map<
    string,
    { method: string; startedAt: number; stalled: boolean; sawStderr: boolean; timer: ReturnType<typeof setTimeout> }
  >();
  /** The line the agent has not finished on stderr, which may name a sign-in. */
  let authStderrBuf = "";
  /**
   * A browser sign-in the agent waits for, with the requests that were open
   * meanwhile: it is over with the last of them. AgentRQ may have forgotten
   * them, with the connection they came on. `asking` ends the question for the
   * browser's address; once that is `over`, a page shown again is asked about again.
   */
  let browser: { redirect: string; requests: Set<string>; asking?: AbortController; over?: boolean } | undefined;
  let sessionStderrBuf = "";
  let sessionStderrStreaming = false;
  /** Tool call id → human-readable title remembered from `session/update` notifications. */
  const toolCallTitles = new Map<string, string>();
  /** The agent's requests AgentRQ has not answered, by id: method. */
  const agentRequests = new Map<string | number, string>();
  /** Sessions AgentRQ has used on this connection, cancelled when the agent is kept past it. */
  const sessionsInUse = new Set<string>();
  /**
   * Each task's session in the running agent. A connection that comes after the
   * agent was kept opens a new session for a task; its prompts are sent to this
   * one instead, so the task's conversation carries on.
   */
  const taskSessions = new Map<string, string>();
  /** For this connection: AgentRQ's session id → the agent's, where they differ. */
  const toAgentSession = new Map<string, string>();
  /** The same, the other way round. */
  const toServerSession = new Map<string, string>();
  let turn: Turn | undefined;
  /**
   * Set while AgentRQ has the running turn on offer and has not said whether it
   * takes it. The turn's lines are only journalled meanwhile; `held` has the
   * its mode and config changes, which the offer itself was too early for, `after`
   * what the agent said once its turn was over, and `from` the connection the
   * turn was on.
   */
  let offering: { turn: Turn; held: string[]; after: TurnJournal; from?: string } | undefined;
  /**
   * What is left of a replay, and all that came since: sent as AgentRQ
   * acknowledges what went before, so that `ring` can still resume the connection.
   */
  let replaying: string[] | undefined;
  /** The bytes in `replaying`. */
  let backlog = 0;
  /** What each open session of the agent's looks like, by the agent's id for it. */
  const sessions = new Map<string, SessionInfo>();
  /** By session, the last word on what only the last word matters of. */
  const latest = new Map<string, Map<string, string>>();
  /** Agent-side request id → the request, where its answer changes `sessions`. */
  const sessionRequests = new Map<string, { method: string; params: Record<string, unknown> }>();
  const exits: number[] = [];
  const timers = new Set<ReturnType<typeof setTimeout>>();
  let drainPoll: ReturnType<typeof setInterval> | undefined;

  const clearAuthWatch = () => {
    authRequests.clear();
    authStderrBuf = "";
  };

  const stopRelaying = () => {
    browser?.asking?.abort();
    browser = undefined;
  };

  /** This request is over, and with the last of them the browser's sign-in. */
  const browserDone = (key: string) => {
    if (browser?.requests.delete(key) && browser.requests.size === 0) stopRelaying();
  };

  /** Looks for a browser sign-in in what the agent says while it signs in or opens a session. */
  const watchForBrowser = (chunk: string) => {
    if (authRequests.size === 0 && sessionOpenRequests.size === 0 && !browser) return;
    const lines = (authStderrBuf + chunk).split("\n");
    authStderrBuf = lines.pop()!.slice(-AGENT_STDERR_TAIL_LENGTH);
    // The latest is the one that is waited for.
    const redirect = lines.reverse().map(findLoopbackRedirect).find(Boolean);
    if (!redirect) return;
    const known = redirect.href === browser?.redirect && !browser.over;
    if (!known) {
      const requests = browser?.requests ?? new Set([...authRequests.keys(), ...sessionOpenRequests.keys()]);
      stopRelaying();
      const atTerminal = (o.login !== undefined || o.askUntil !== undefined) && (o.inForeground?.() ?? true);
      browser = { redirect: redirect.href, requests, asking: atTerminal ? new AbortController() : undefined };
    }
    const current = browser!;
    // A page that goes back to the same place may still be a new one.
    if (authRequests.size === 0 && !(known && (isVerbose() || sessionStderrStreaming))) {
      if (!isVerbose() && !sessionStderrStreaming) {
        sessionStderrStreaming = sessionOpenRequests.size > 0;
        flushSessionStderr();
      }
      const hint = current.asking
        ? "[auth] The agent started browser sign-in during session setup; waiting for sign-in..."
        : "[auth] The agent started browser sign-in during session setup, but no interactive terminal is attached; run `acp-gateway --login` to re-authenticate.";
      console.error(hint);
      sendControl({ agentrqBridge: "stderr", lines: [hint] });
    }
    if (!known && current.asking) {
      void relayLoopbackRedirect(redirect, current.asking.signal, o.askUntil).then(() => (current.over = true));
    }
  };

  const clearSessionOpenWatch = () => {
    for (const entry of sessionOpenRequests.values()) {
      clearTimeout(entry.timer);
      timers.delete(entry.timer);
    }
    sessionOpenRequests.clear();
    sessionStderrBuf = "";
    sessionStderrStreaming = false;
  };

  const finishSessionOpen = (key: string) => {
    const entry = sessionOpenRequests.get(key);
    if (!entry) return undefined;
    sessionOpenRequests.delete(key);
    clearTimeout(entry.timer);
    timers.delete(entry.timer);
    return entry;
  };

  const tidySessionOpenWatch = () => {
    if (sessionOpenRequests.size > 0) return;
    sessionStderrBuf = "";
    sessionStderrStreaming = false;
    if (authRequests.size === 0) clearAuthWatch();
  };

  const flushSessionStderr = () => {
    if (!sessionStderrBuf) return;
    process.stderr.write(sessionStderrBuf);
    if (!sessionStderrBuf.endsWith("\n")) process.stderr.write("\n");
    const lines = sessionStderrBuf
      .split("\n")
      .map((l) => l.replace(/\r$/, ""))
      .filter((l) => l.length > 0);
    if (lines.length > 0) sendControl({ agentrqBridge: "stderr", lines });
    sessionStderrBuf = "";
  };

  const clearDrainPoll = () => {
    if (drainPoll !== undefined) {
      clearInterval(drainPoll);
      drainPoll = undefined;
    }
  };

  const later = (fn: () => void, ms: number) => {
    const t = setTimeout(() => {
      timers.delete(t);
      fn();
    }, ms);
    timers.add(t);
    return t;
  };

  const cancel = (t: ReturnType<typeof setTimeout>) => {
    clearTimeout(t);
    timers.delete(t);
  };

  const onPing = () => {
    if (!ready) return;
    pinged = true;
    heardAt = now();
  };
  subscribe(PING_CHANNEL, onPing);

  const sayOutage = (key: string, message: string) => {
    if (key === outage) return;
    outage = key;
    console.error(`[acp-gateway] ${message}. Trying again until AgentRQ answers.`);
  };

  const stop = (code: number) => {
    if (stopped) return;
    stopped = true;
    stopRelaying();
    clearAuthWatch();
    clearSessionOpenWatch();
    for (const t of timers) clearTimeout(t);
    timers.clear();
    clearInterval(ackTimer);
    unsubscribe(PING_CHANNEL, onPing);
    clearDrainPoll();
    for (const [signal, handler] of signalHandlers) process.off(signal, handler);
    const s = socket;
    socket = undefined;
    if (s && s.readyState === WS_OPEN) {
      if (code === 0) {
        try {
          s.send(encodeControl({ agentrqBridge: "bye" }));
        } catch {
          // Socket might have closed concurrently
        }
      }
      try {
        s.close(1000);
      } catch {
        // Ignore close error on terminating socket
      }
    }
    if (agent) {
      agent.replaced = true;
      if (!agent.ended) terminateAgentProcess(agent.child);
    }
    exit(code);
    resolveDone();
  };

  // Preflight: a plain GET answers what a failed upgrade cannot tell the
  // built-in WebSocket — whether the endpoint is there and the token good.
  // False once it has stopped the bridge, which only a refusal that will not
  // pass does: a server that is down, starting or behind a failing proxy is
  // the socket's to go on trying.
  const preflight = async (): Promise<boolean> => {
    const url = preflightUrl(o.endpoint);
    const shown = shownAddress(url);
    let res: Response;
    try {
      res = await fetchImpl(url, {
        headers: { Authorization: `Bearer ${o.token}` },
        redirect: "manual",
        signal: AbortSignal.timeout(PREFLIGHT_TIMEOUT_MS),
      });
    } catch (err) {
      noAccess = undefined;
      getPassed = false;
      const cause = (err as { cause?: { code?: string } }).cause?.code;
      const why = cause ?? withoutAddress(err instanceof Error ? err.message : String(err), url);
      if (!stopped) sayOutage(`unreachable ${why}`, `AgentRQ cannot be reached at ${shown} (${why})`);
      return true;
    }
    const body = await res.text().catch(() => "");
    if (stopped) return false;
    const verdict = preflightVerdict(shown, res.status, res.headers?.get("www-authenticate") ?? "", body);
    if (verdict.kind !== "unsure") noAccess = undefined;
    if (verdict.kind === "ok") {
      // A socket failed after the last GET passed too: nothing else would say
      // so. The first pass alone is how an outage that has just ended looks.
      if (getPassed) {
        sayOutage(
          "not accepted",
          `AgentRQ answers at ${shown} but no WebSocket comes up: a proxy may not pass Upgrade for /api/acp/, or the workspace has too many agents connected`,
        );
      }
      getPassed = closesWithoutWelcome >= PREFLIGHT_AFTER_CLOSES;
      return true;
    }
    getPassed = false;
    if (verdict.kind === "later") {
      sayOutage(`HTTP ${res.status}`, verdict.message);
      return true;
    }
    if (verdict.kind === "unsure") {
      const at = now();
      const gap = noAccess ? at - noAccess.at : 0;
      noAccess = { lasted: (noAccess?.lasted ?? 0) + (gap > 0 && gap <= NO_ACCESS_MAX_GAP_MS ? gap : 0), at };
      if (noAccess.lasted < NO_ACCESS_GIVE_UP_MS) {
        sayOutage(
          "no access",
          `${verdict.message}. A server that is starting can say so too, so this is given ${NO_ACCESS_GIVE_UP_MS / 60_000} minutes`,
        );
        return true;
      }
    }
    console.error(`[acp-gateway] ${verdict.message}. Giving up: ${verdict.advice}, then start acp-gateway again.`);
    stop(1);
    return false;
  };

  const startAgent = (): Agent => {
    const [cmd, ...args] = o.acpCmdArgs;
    const target = spawnTarget(cmd);
    debug(`[native] Spawning agent: ${target} ${args.join(" ")}`);
    const child = spawn(...spawnArgsFor(target, args), {
      stdio: ["pipe", "pipe", "pipe"],
      env: { ...process.env, ...o.env, [MACHINE_SESSION_ENV]: undefined },
      shell: needsShell(target),
      cwd: o.cwd,
    });
    const a: Agent = { child, instance: randomUUID(), replaced: false, ended: false, stderr: [] };
    ring.reset();
    replaying = undefined;
    received = 0;
    unacked = 0;
    agentFresh = true;
    stopRelaying();
    epoch = 0;
    requestIds.clear();
    initRequestId = undefined;
    pendingInitServerId = undefined;
    closingSessions.clear();
    promptTasks.clear();
    clearAuthWatch();
    clearSessionOpenWatch();
    toolCallTitles.clear();
    agentRequests.clear();
    sessionsInUse.clear();
    taskSessions.clear();
    toAgentSession.clear();
    toServerSession.clear();
    turn = undefined;
    offering = undefined;
    sessions.clear();
    latest.clear();
    sessionRequests.clear();

    const lines = new LineSplitter(MAX_LINE_BYTES, () => dropLine("a line over 16 MiB", true));
    child.stdout?.setEncoding("utf8");
    child.stdout?.on("data", (chunk: string) => {
      if (a.replaced) return;
      for (const line of lines.push(chunk)) onAgentLine(line);
    });
    let partial = "";
    child.stderr?.setEncoding("utf8");
    child.stderr?.on("data", (chunk: string) => {
      if (a.replaced) return;
      if (isVerbose() || authRequests.size > 0 || sessionStderrStreaming) {
        process.stderr.write(chunk);
      } else if (sessionOpenRequests.size > 0 || browser) {
        sessionStderrBuf += chunk;
      }
      for (const entry of sessionOpenRequests.values()) entry.sawStderr = true;
      // It shows all that was kept, so only the rest is cut.
      watchForBrowser(chunk);
      sessionStderrBuf = sessionStderrBuf.slice(-AGENT_STDERR_TAIL_LENGTH);
      const parts = (partial + chunk).split("\n");
      partial = parts.pop() ?? "";
      a.stderr.push(...parts.map((l) => l.replace(/\r$/, "")));
      if (a.stderr.length > STDERR_TAIL_LINES) a.stderr.splice(0, a.stderr.length - STDERR_TAIL_LINES);
    });
    // EPIPE when the agent dies mid-write: its exit is what matters.
    child.stdin?.on("error", (err: Error) => debug(`[native] Agent stdin error: ${err.message}`));
    const ended = (code: number | null, signal: string | null) => {
      if (a.ended) return;
      a.ended = true;
      if (partial) a.stderr.push(partial);
      if (a.replaced) return;
      onAgentExit(a, code, signal);
    };
    child.on("error", (err: Error) => {
      console.error(`[acp-gateway] The agent could not run: ${err.message}`);
      ended(null, null);
    });
    child.on("exit", ended);
    return a;
  };

  const restartAgent = (reason: string) => {
    console.error(`[acp-gateway] Restarting the agent: ${reason}`);
    clearDrainPoll();
    agent.replaced = true;
    if (!agent.ended) terminateAgentProcess(agent.child);
    agent = startAgent();
  };

  const sendControl = (c: Control) => {
    if (socket?.readyState === WS_OPEN) {
      try {
        socket.send(encodeControl(c));
      } catch (err) {
        debug(`[native] Socket sendControl error: ${err instanceof Error ? err.message : err}`);
      }
    }
  };

  const dropLine = (what: string, report = false) => {
    console.error(`[acp-gateway] Dropped ${what} from the agent.`);
    if (report) sendControl({ agentrqBridge: "stderr", lines: [`acp-gateway dropped ${what} from the agent`] });
  };

  const send = (frame: string) => {
    const s = socket!;
    try {
      s.send(frame);
    } catch (err) {
      debug(`[native] Socket send error: ${err instanceof Error ? err.message : err}`);
      return;
    }
    if (s.bufferedAmount > HIGH_WATER && drainPoll === undefined) {
      agent.child.stdout?.pause();
      drainPoll = setInterval(() => {
        if ((socket?.bufferedAmount ?? 0) >= LOW_WATER) return;
        clearDrainPoll();
        agent.child.stdout?.resume();
      }, DRAIN_POLL_MS);
    }
  };

  /** .mcp.json's servers, as far as the agent's own answer to `initialize` lets it take them. */
  const agentCapabilities = () =>
    (agent.initResult as { agentCapabilities?: acp.AgentCapabilities } | undefined)?.agentCapabilities;
  const agentName = () => (agent.initResult as { agentInfo?: { name?: unknown } } | undefined)?.agentInfo?.name;
  const sessionMcpServers = () =>
    mapMcpServers(o.mcpServers ?? [], agentCapabilities(), { tokenStore: tokenStorePath() });
  /** AgentRQ's own servers in a session request, under the same transport rule. */
  const adaptTheirs = (theirs: unknown[]) => bridgeAcpServers(theirs, agentCapabilities());

  const toServer = (line: string) => {
    if (replaying) {
      replaying.push(line);
      backlog += Buffer.byteLength(line);
      if (backlog <= REPLAY_BACKLOG_MAX_BYTES) return;
      // AgentRQ does not keep up, or is away. A new connection is told the turn
      // anew, from the journal, if that still has all of it.
      console.error("[acp-gateway] Too much waits behind the turn AgentRQ is being told; starting a new connection.");
      replaying = undefined;
      ring.lose();
      if (ready) {
        connectionId = undefined;
        reconnectNow();
      }
      return;
    }
    ring.push(line);
    if (ready) send(line);
  };

  /** Sends on what a replay still has waiting, as far as there is room. */
  const replayOn = () => {
    const lines = replaying ?? [];
    replaying = undefined;
    let sent = 0;
    while (sent < lines.length && ring.hasRoom(lines[sent])) toServer(lines[sent++]);
    if (sent < lines.length) replaying = lines.slice(sent);
    backlog = (replaying ?? []).reduce((n, l) => n + Buffer.byteLength(l), 0);
  };

  const onAgentLine = (line: string) => {
    if (isControl(line)) return dropLine("a line that looks like a bridge control frame");
    const shape = rpcShape(line);
    if (shape?.method?.startsWith("agentrq/")) return dropLine(`a line that claims to be the gateway's own (${shape.method})`);
    const raw = line;
    line = forServer(line, shape);
    noteSession(raw, shape);
    if (shape?.method === "session/update") {
      const update = shape.params?.update as Record<string, unknown> | undefined;
      if (
        (update?.sessionUpdate === "tool_call" || update?.sessionUpdate === "tool_call_update") &&
        typeof update.toolCallId === "string" &&
        typeof update.title === "string" &&
        update.title
      ) {
        toolCallTitles.delete(update.toolCallId);
        toolCallTitles.set(update.toolCallId, update.title);
        if (toolCallTitles.size > MAX_TOOL_CALL_TITLES) {
          toolCallTitles.delete(toolCallTitles.keys().next().value!);
        }
      }
      if (update && turn && turn.answer === undefined && shape.params?.sessionId === turn.sessionId) {
        noteCommand(turn.commands, update);
      }
    }
    if (shape?.method === "$/cancel_request" && shape.params?.requestId !== undefined) {
      const withdrawn = shape.params.requestId as string | number;
      agentRequests.delete(withdrawn);
      // AgentRQ has not been told of the request, and now will not be.
      if (offering && (offering.turn.journal.asked(withdrawn) || offering.after.asked(withdrawn))) return;
    } else if (shape?.method !== undefined && shape.id !== undefined) {
      agentRequests.set(shape.id, shape.method);
      if (shape.method === "session/request_permission") {
        const tc = shape.params?.toolCall as { toolCallId?: string; title?: string; name?: string } | undefined;
        const toolCallId = typeof tc?.toolCallId === "string" ? tc.toolCallId : undefined;
        // Codex may show a command as a search and name the command itself only here.
        if (tc && turn && turn.answer === undefined && shape.params?.sessionId === turn.sessionId) {
          noteCommand(turn.commands, { ...tc, sessionUpdate: "tool_call", status: "in_progress" });
        }
        const rawTitle =
          (typeof tc?.title === "string" && tc.title) ||
          (typeof tc?.name === "string" && tc.name) ||
          (toolCallId ? toolCallTitles.get(toolCallId) : undefined) ||
          "Unknown Tool";
        console.error(`🔐 ACP Permission requested: ${rawTitle}${toolCallId ? ` (ID: ${toolCallId})` : ""}`);
        console.error("⌛ Waiting for human approval in the agentrq dashboard...");
      } else if (shape.method === "elicitation/create") {
        const mode = typeof shape.params?.mode === "string" ? shape.params.mode : "form";
        const message = typeof shape.params?.message === "string" ? shape.params.message : "";
        console.error(`[acp] Elicitation requested (mode=${mode}): ${message}`);
      }
    } else if (shape?.isResponse) {
      const idKey = String(shape.id);
      browserDone(idKey);
      if (authRequests.has(idKey)) {
        const methodId = authRequests.get(idKey);
        authRequests.delete(idKey);
        if (authRequests.size === 0 && sessionOpenRequests.size === 0) clearAuthWatch();
        if (shape.error !== undefined) {
          console.error(
            `[auth] Authentication failed (${methodId}): ${shape.error.message ?? shape.error.code ?? "unknown"}`,
          );
        } else {
          stopRelaying();
          console.error(`[auth] Logged in with "${methodId}".`);
        }
      }
      const open = finishSessionOpen(idKey);
      if (open) {
        if (shape.error !== undefined) {
          flushSessionStderr();
          const msg = `[acp-gateway] ${open.method} failed: ${shape.error.message ?? shape.error.code ?? "unknown"}`;
          console.error(msg);
          sendControl({ agentrqBridge: "stderr", lines: [msg] });
        } else if (open.stalled) {
          console.error(
            `[acp-gateway] ${open.method} completed after ${Math.max(1, Math.round((now() - open.startedAt) / 1000))} s.`,
          );
        }
        tidySessionOpenWatch();
      }
      if (promptTasks.has(idKey)) {
        const taskId = promptTasks.get(idKey);
        promptTasks.delete(idKey);
        const res = shape.result as { stopReason?: string } | undefined;
        if (typeof res?.stopReason === "string") {
          announceFinished(taskId, res.stopReason);
        } else if (shape.error !== undefined) {
          announceFinished(taskId, `error (${shape.error.message ?? shape.error.code ?? "unknown"})`);
        }
      }
      const closedSession = closingSessions.get(idKey);
      if (closedSession !== undefined) {
        closingSessions.delete(idKey);
        dropNames(closedSession);
      }
      if (shape.id === initRequestId) {
        if (shape.result !== undefined) {
          agent.initResult = shape.result;
          const info = (shape.result as { agentInfo?: { name?: string; title?: string; version?: string } })?.agentInfo;
          const label = info?.title || info?.name || o.agentId || o.acpCmdArgs[0];
          const ver = info?.version ? ` v${info.version}` : "";
          console.error(`[acp-gateway] Agent ready${label ? `: ${label}${ver}` : ""}`);
        }
        initRequestId = undefined;
        if (pendingInitServerId !== undefined) {
          const id = pendingInitServerId;
          pendingInitServerId = undefined;
          return toServer(JSON.stringify({ ...parseExact(line), id }));
        }
      }
      if (turn?.promptId === idKey) {
        const left = agentName() === CODEX_ACP ? commandsLeftNote(shape.result, turn.commands) : undefined;
        turn.commands.clear();
        // Before the answer, which ends the turn: what comes after it is in no reply.
        if (left !== undefined) {
          onAgentLine(
            JSON.stringify({
              jsonrpc: "2.0",
              method: "session/update",
              params: {
                sessionId: turn.sessionId,
                update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: left } },
              },
            }),
          );
        }
        turn.answer = raw;
        if (offering) return;
      }
      if (epoch > 0) {
        const original = requestIds.get(idKey);
        // An answer to a request of a connection that is gone: nobody asked.
        if (original === undefined) return debug(`[native] Dropped the agent's answer to an earlier connection's request ${shape.id}`);
        requestIds.delete(idKey);
        line = JSON.stringify({ ...parseExact(line), id: original });
      }
    }
    if (shape?.method && shape.method !== "$/cancel_request" && turn && inTurn(turn, shape)) {
      const kind = updateKind(shape);
      const over = turn.answer !== undefined;
      if (SESSION_UPDATES.has(kind)) offering?.held.push(raw);
      else if (!LATEST_UPDATES.has(kind)) (over ? offering?.after : turn.journal)?.push(raw, shape.id);
      if (offering) return;
    }
    toServer(line);
  };

  /** A line of the agent's as AgentRQ knows its session and the request it is about. */
  const forServer = (line: string, shape = rpcShape(line)): string => {
    const serverSide = toServerSession.get(shape?.params?.sessionId as string);
    if (serverSide !== undefined) line = withSessionId(line, serverSide);
    // What the agent cancels is a request of its own, never one of AgentRQ's.
    if (epoch > 0 && shape?.params?.requestId !== undefined && shape.method !== "$/cancel_request") {
      const original = requestIds.get(String(shape.params.requestId));
      if (original !== undefined) line = withRequestId(line, original);
    }
    return line;
  };

  /** Keeps `sessions` and `latest` as the agent last described each session. */
  const noteSession = (raw: string, shape: RpcShape | undefined) => {
    if (!shape) return;
    const kind = updateKind(shape);
    const sessionId = shape.params?.sessionId as string;
    const update = shape.params?.update as Record<string, unknown> | undefined;
    const updated = sessions.get(sessionId);
    if (LATEST_UPDATES.has(kind)) {
      latest.set(sessionId, (latest.get(sessionId) ?? new Map<string, string>()).set(kind, raw));
    } else if (updated && kind === "current_mode_update") {
      updated.modes = { ...(updated.modes as object), currentModeId: update!.currentModeId };
    } else if (updated && kind === "config_option_update") {
      updated.configOptions = update!.configOptions;
    }
    if (!shape.isResponse) return;
    const asked = sessionRequests.get(String(shape.id));
    sessionRequests.delete(String(shape.id));
    if (!asked || shape.error !== undefined) return;
    const result = (shape.result ?? {}) as Record<string, unknown>;
    if (SESSION_OPEN_METHODS.has(asked.method)) {
      const { modes, configOptions } = result;
      sessions.set(String(result.sessionId ?? asked.params.sessionId), { modes, configOptions });
      return;
    }
    const session = sessions.get(asked.params.sessionId as string);
    if (session && asked.method === "session/set_mode") {
      session.modes = { ...(session.modes as object), currentModeId: asked.params.modeId };
    } else if (session && result.configOptions !== undefined) {
      session.configOptions = result.configOptions;
    }
  };

  /**
   * Whether a line of the agent's belongs to the turn, by its session or the
   * prompt it names. A request that names neither is nobody's to find again, so
   * it is not the turn's.
   */
  const inTurn = (t: Turn, shape: RpcShape): boolean => {
    const { sessionId, requestId } = shape.params ?? {};
    if (sessionId !== undefined) return sessionId === t.sessionId;
    return requestId === undefined ? shape.id === undefined : String(requestId) === t.promptId;
  };

  /**
   * Tells AgentRQ of the turn the agent is in the middle of; a frame with no
   * turn says there is none. Either names the connection before, which AgentRQ
   * may still hold and would wait for.
   */
  const offerTurn = () => {
    if (!offering) return sendControl({ agentrqBridge: "turn", connectionId: lastConnectionId });
    const { turn } = offering;
    sendControl({
      agentrqBridge: "turn",
      connectionId: offering.from,
      taskId: turn.taskId,
      sessionId: toServerSession.get(turn.sessionId) ?? turn.sessionId,
      turn: turn.id,
      session: sessions.get(turn.sessionId),
    });
  };

  /**
   * AgentRQ took the turn over: it is told the turn from its start, as if it
   * had been there, and then what comes next as it comes.
   */
  const handTurnOver = (t: Turn, held: string[], after: TurnJournal) => {
    offering = undefined;
    if (!t.journal.complete || !after.complete) {
      // It outgrew what is kept while on offer. AgentRQ has the turn by now, and
      // gives it up only for a new connection, which then carries the task on.
      console.error("[acp-gateway] The running turn said more than is kept to hand over; starting it again.");
      letGo();
      connectionId = undefined;
      return reconnectNow();
    }
    console.error("[acp-gateway] AgentRQ took the running turn over; the agent carries on.");
    requestIds.set(t.promptId, TAKEN_PROMPT_ID);
    const open = (id: string | number) => agentRequests.has(id);
    replaying = [...(latest.get(t.sessionId)?.values() ?? []), ...held, ...t.journal.lines(open)].map((l) => forServer(l));
    toServer(CAUGHT_UP);
    if (t.answer !== undefined) {
      toServer(JSON.stringify({ ...parseExact(t.answer), id: TAKEN_PROMPT_ID }));
      for (const line of after.lines(open)) toServer(forServer(line));
      requestIds.delete(t.promptId);
    }
    replayOn();
  };

  /**
   * Keeps the running agent across a new AgentRQ connection, rather than
   * restarting it and losing every session it holds. A turn AgentRQ can take
   * over is offered to it and left running; all else the old connection left
   * open is closed.
   */
  const keepAgent = () => {
    console.error("[acp-gateway] AgentRQ started a new connection; keeping the agent and its sessions.");
    const after = offering?.after ?? new TurnJournal();
    offering = takesOver() && turn?.journal.complete ? { turn, held: [], after, from: lastConnectionId } : undefined;
    replaying = undefined;
    const announced = offering && promptTasks.has(turn!.promptId) ? promptTasks.get(turn!.promptId) : null;
    ring.reset();
    received = 0;
    unacked = 0;
    epoch++;
    requestIds.clear();
    pendingInitServerId = undefined;
    closingSessions.clear();
    promptTasks.clear();
    clearAuthWatch();
    clearSessionOpenWatch();
    if (announced !== null) promptTasks.set(turn!.promptId, announced);
    letGo(offering ? turn : undefined);
  };

  /**
   * Closes what the old connection left open: the agent's unanswered requests
   * are answered as abandoned, and the turns AgentRQ was running are cancelled.
   * All but those of `kept`, a turn on offer.
   */
  const letGo = (kept?: Turn) => {
    const stdin = agent.child.stdin;
    for (const [id, method] of agentRequests) {
      if (kept?.journal.asked(id) || offering?.after.asked(id)) continue;
      agentRequests.delete(id);
      stdin?.write(abandonedAnswer(id, method) + "\n");
    }
    for (const sessionId of sessionsInUse) {
      if (sessionId === kept?.sessionId) continue;
      sessionsInUse.delete(sessionId);
      stdin?.write(JSON.stringify({ jsonrpc: "2.0", method: "session/cancel", params: { sessionId } }) + "\n");
    }
    for (const agentSide of toServerSession.keys()) if (agentSide !== kept?.sessionId) forgetSession(agentSide);
    if (!kept) turn = undefined;
  };

  /**
   * Ends an offer AgentRQ did not take: the turn is cancelled, and only its own
   * requests closed, since AgentRQ may have been sent others meanwhile.
   */
  const dropOffer = (cancel = true) => {
    const { turn: t, after } = offering!;
    offering = undefined;
    const stdin = agent.child.stdin;
    for (const [id, method] of agentRequests) {
      if (!t.journal.asked(id) && !after.asked(id)) continue;
      agentRequests.delete(id);
      stdin?.write(abandonedAnswer(id, method) + "\n");
    }
    if (cancel) {
      stdin?.write(JSON.stringify({ jsonrpc: "2.0", method: "session/cancel", params: { sessionId: t.sessionId } }) + "\n");
    }
    turn = undefined;
  };

  /**
   * Drops every name AgentRQ has had for a session: a connection that opened
   * two for one task gave it both, and `toServerSession` holds only the last.
   */
  const dropNames = (agentSide: string) => {
    toServerSession.delete(agentSide);
    for (const [serverSide, s] of toAgentSession) if (s === agentSide) toAgentSession.delete(serverSide);
  };

  /** Forgets the names AgentRQ's earlier connection had for a session. */
  const forgetSession = (agentSide: string) => {
    sessionsInUse.delete(agentSide);
    dropNames(agentSide);
  };

  const takesOver = () => socket?.protocol === TAKEOVER_SUBPROTOCOL;

  const sendAck = () => {
    if (!ready) return;
    sendControl({ agentrqBridge: "ack", received });
    unacked = 0;
  };
  const ackTimer = setInterval(() => {
    // A connection that died without a close — the server or a proxy lost
    // power, or hangs — is otherwise waited on for ever.
    const quiet = pinged ? SILENCE_MS : UNPINGED_SILENCE_MS;
    if (ready && now() - heardAt > quiet) {
      console.error(`[acp-gateway] Nothing heard from AgentRQ for ${quiet / 1000} s; reconnecting.`);
      return lost(socket!, 1006, "silent");
    }
    if (unacked > 0) sendAck();
  }, ACK_INTERVAL_MS);

  const onFrame = (data: unknown) => {
    if (typeof data !== "string") return console.error("[acp-gateway] Dropped a binary frame from AgentRQ.");
    if (isControl(data)) return onControl(decodeControl(data));
    // Counted even when it is dropped: a resumed connection would send it, and all after it, again.
    received++;
    if (++unacked >= ACK_EVERY) sendAck();
    if (data.includes("\n")) return console.error("[acp-gateway] Dropped a frame from AgentRQ that contains a newline.");
    let frame = prepareSessionRequest(data, o.cwd, sessionMcpServers(), adaptTheirs);
    const shape = rpcShape(frame);
    if (shape?.isResponse) {
      const answeredMethod = agentRequests.get(shape.id!);
      agentRequests.delete(shape.id!);
      if (answeredMethod === "session/request_permission") {
        const outcome = (shape.result as { outcome?: { outcome?: string; optionId?: string } } | undefined)?.outcome;
        if (outcome?.outcome === "selected" && outcome.optionId) {
          console.error(`✅ Permission verdict received: ${outcome.optionId}`);
        } else if (outcome?.outcome) {
          console.error(`✅ Permission verdict received: ${outcome.outcome}`);
        }
      }
    }
    if (offering && shape?.method !== undefined && shape.id !== undefined) {
      const opens = SESSION_OPEN_METHODS.has(shape.method);
      if (opens || shape.method === "session/prompt") {
        // AgentRQ has gone on without the turn, or it was stopped there: its
        // answer to the offer was lost with a socket, and is of no more use.
        // Before the frame's session is looked up, as after a refusal.
        const { turn: offered } = offering;
        dropOffer(offered.answer === undefined);
        if (opens) forgetSession(offered.sessionId);
      }
    }
    let closingSession: string | undefined;
    let promptTaskId: string | undefined;
    const isPrompt = shape?.method === "session/prompt";
    const sessionId = shape?.params?.sessionId;
    let named: ReturnType<typeof takeTurnMeta> | undefined;
    if (typeof sessionId === "string") {
      if (isPrompt) {
        named = takeTurnMeta(frame);
        frame = named.frame;
        promptTaskId = taskIdOf(shape!.params!.prompt);
        const kept = promptTaskId === undefined ? undefined : taskSessions.get(promptTaskId);
        if (epoch > 0 && kept !== undefined && kept !== sessionId && !toAgentSession.has(sessionId)) {
          debug(`[native] Task ${promptTaskId} carries on in its session ${kept} (AgentRQ calls it ${sessionId})`);
          toAgentSession.set(sessionId, kept);
          toServerSession.set(kept, sessionId);
        }
        if (promptTaskId !== undefined) taskSessions.set(promptTaskId, toAgentSession.get(sessionId) ?? sessionId);
      }
      const agentSide = toAgentSession.get(sessionId);
      const activeSession = agentSide ?? sessionId;
      if (agentSide !== undefined) {
        frame = withSessionId(frame, agentSide);
      }
      if (shape!.method === "session/close" || shape!.method === "session/delete") {
        for (const [task, s] of taskSessions) if (s === activeSession) taskSessions.delete(task);
        sessionsInUse.delete(activeSession);
        sessions.delete(activeSession);
        latest.delete(activeSession);
        closingSession = activeSession;
      } else {
        sessionsInUse.add(activeSession);
      }
    }
    if (shape?.method === "$/cancel_request" && shape.params?.requestId !== undefined) {
      const taken = shape.params.requestId === TAKEN_PROMPT_ID && turn && requestIds.get(turn.promptId) === TAKEN_PROMPT_ID;
      const agentReqId = taken
        ? turn!.promptId
        : epoch > 0
          ? `${epoch}:${shape.params.requestId}`
          : String(shape.params.requestId);
      promptTasks.delete(agentReqId);
      browserDone(agentReqId);
      if (authRequests.delete(agentReqId) && authRequests.size === 0 && sessionOpenRequests.size === 0) {
        clearAuthWatch();
      }
      const open = finishSessionOpen(agentReqId);
      if (open) {
        flushSessionStderr();
        const msg = `[acp-gateway] ${open.method} was cancelled while waiting on the agent.`;
        console.error(msg);
        sendControl({ agentrqBridge: "stderr", lines: [msg] });
        tidySessionOpenWatch();
      }
      if (epoch > 0) frame = withRequestId(frame, taken ? turn!.agentPromptId : agentReqId);
    }
    if (shape?.method !== undefined && shape.id !== undefined) {
      if (shape.method === "initialize") {
        // The agent was initialized once and is still running: a new
        // connection is given that answer rather than a second handshake.
        if (agent.initResult !== undefined) {
          return toServer(JSON.stringify({ jsonrpc: "2.0", id: shape.id, result: agent.initResult }));
        }
        if (initRequestId !== undefined) {
          pendingInitServerId = shape.id;
          return;
        }
        initRequestId = epoch > 0 ? `${epoch}:${shape.id}` : shape.id;
      }
      const agentId = epoch > 0 ? `${epoch}:${shape.id}` : shape.id;
      if (shape.method === "authenticate") {
        const methodId = typeof shape.params?.methodId === "string" && shape.params.methodId ? shape.params.methodId : "default";
        authRequests.set(String(agentId), methodId);
        browser?.requests.add(String(agentId));
        console.error(`[auth] The agent requires authentication (${methodId}); waiting for sign-in...`);
      } else if (SESSION_OPEN_METHODS.has(shape.method)) {
        const key = String(agentId);
        const method = shape.method;
        browser?.requests.add(key);
        const entry = {
          method,
          startedAt: now(),
          stalled: false,
          sawStderr: false,
          timer: undefined as unknown as ReturnType<typeof setTimeout>,
        };
        const timer = setTimeout(() => {
          timers.delete(timer);
          entry.stalled = true;
          sessionStderrStreaming = true;
          flushSessionStderr();
          const elapsedSec = Math.max(1, Math.round((now() - entry.startedAt) / 1000));
          const msg =
            `[acp-gateway] ${entry.method} is still waiting on the agent after ${elapsedSec} s` +
            (browser
              ? " (waiting for browser sign-in)."
              : entry.sawStderr
                ? "."
                : " (no output on stderr; if the agent is stuck on login, run `acp-gateway --login` or pass --verbose).");
          console.error(msg);
          sendControl({ agentrqBridge: "stderr", lines: [msg] });
        }, SESSION_OPEN_WARN_MS);
        timers.add(timer);
        entry.timer = timer;
        sessionOpenRequests.set(key, entry);
      }
      if (isPrompt) {
        const active = toAgentSession.get(sessionId as string) ?? (sessionId as string);
        turn =
          named?.turn === undefined
            ? undefined
            : {
                id: named.turn,
                taskId: named.taskId!,
                sessionId: active,
                agentPromptId: agentId,
                promptId: String(agentId),
                journal: new TurnJournal(),
                commands: new Map(),
              };
        promptTasks.set(String(agentId), promptTaskId);
        announceTask(promptTextOf(shape.params?.prompt), promptTaskId);
      }
      if (SESSION_OPEN_METHODS.has(shape.method) || SESSION_SET_METHODS.has(shape.method)) {
        const params = { ...shape.params };
        if (typeof sessionId === "string") params.sessionId = toAgentSession.get(sessionId) ?? sessionId;
        sessionRequests.set(String(agentId), { method: shape.method, params });
      }
      if (closingSession !== undefined) {
        closingSessions.set(String(agentId), closingSession);
      }
      if (epoch > 0) {
        requestIds.set(agentId as string, shape.id);
        frame = JSON.stringify({ ...parseExact(frame), id: agentId });
      }
    }
    agent.child.stdin?.write(frame + "\n");
  };

  const onControl = (c: Control | undefined) => {
    switch (c?.agentrqBridge) {
      case "welcome": {
        closesWithoutWelcome = 0;
        attempt = 0;
        noAccess = undefined;
        getPassed = false;
        if (outage !== undefined) console.error("[acp-gateway] AgentRQ answers again.");
        outage = undefined;
        let replay: string[] | undefined;
        if (c.resumed) {
          const acked = c.received ?? 0;
          replay = ring.after(acked);
          if (replay === undefined) {
            // The server kept the connection, but what it missed is gone here:
            // start a new one, which keeps the agent.
            console.error("[acp-gateway] What AgentRQ missed while disconnected can no longer be replayed; reconnecting.");
            connectionId = undefined;
            return reconnectNow();
          }
          ring.ack(acked);
        } else if (agentFresh) {
          console.error("[acp-gateway] Connected to AgentRQ; waiting for tasks...");
          replay = ring.after(0) ?? [];
        } else {
          keepAgent();
          replay = [];
        }
        // A resumed connection may not have heard the offer.
        if (takesOver() && (offering || !c.resumed)) offerTurn();
        connectionId = lastConnectionId = c.connectionId;
        agentFresh = false;
        ready = true;
        debug(`[native] Connected to AgentRQ (${c.resumed ? "resumed" : "new"} connection ${connectionId})`);
        for (const f of replay) send(f);
        return replayOn();
      }
      case "ack":
        ring.ack(c.received ?? 0);
        return replayOn();
      case "turn": {
        if (!offering) return; // answered already; this is the answer to a repeated offer
        if (c.accepted) return handTurnOver(offering.turn, offering.held, offering.after);
        console.error("[acp-gateway] AgentRQ did not take the running turn over; cancelling it.");
        const { sessionId } = offering.turn;
        dropOffer();
        return forgetSession(sessionId);
      }
      case "restart":
        restartAgent(c.reason ?? "AgentRQ asked for it");
        connectionId = undefined;
        return reconnectNow();
      case "error": {
        const code = String(c.code ?? c.error);
        const message = c.message ?? String(c.code ?? c.error ?? "unknown error");
        if (code === "auth_required" && canLogInHere()) {
          debug(`[native] ${message}`);
          loginNeeded = true;
          return;
        }
        console.error(`[acp-gateway] ${message}`);
        if (FATAL_ERRORS.has(code)) fatal = message;
        return;
      }
      default:
        // Unknown kinds are ignored, so the protocol can grow (§14.3).
        return;
    }
  };

  const connect = (fresh: boolean) => {
    if (stopped) return;
    const resume = !fresh && connectionId && ring.resumable ? { connectionId, received } : undefined;
    const headers = upgradeHeaders({
      token: o.token,
      bridgeVersion: pkg.version,
      cwd: o.cwd,
      platform: `${process.platform}/${process.arch}`,
      agentId: o.agentId,
      modelId: o.modelId,
      effort: o.effort,
      modeId: o.modeId,
      permissionTimeoutMinutes: o.permissionTimeoutMinutes,
      authMethodId: o.authMethodId,
      resume,
      agentInstance: agent.instance,
      machineSession: process.env[MACHINE_SESSION_ENV],
    });
    ready = false;
    fatal = undefined;
    loginNeeded = false;
    pinged = false;
    welcomed = false;
    let opened = false;
    let s: BridgeSocket;
    try {
      s = new Socket(o.endpoint, { protocols: BRIDGE_SUBPROTOCOLS, headers });
    } catch (err) {
      const why = withoutAddress(err instanceof Error ? err.message : String(err), o.endpoint);
      console.error(`[acp-gateway] Cannot connect to ${shownAddress(o.endpoint)}: ${why}`);
      return stop(1);
    }
    socket = s;
    handshake = later(() => lost(s, 1006, `no welcome in ${HANDSHAKE_TIMEOUT_MS / 1000} s`), HANDSHAKE_TIMEOUT_MS);
    s.onopen = () => {
      opened = true;
      debug(`[native] Socket open to ${shownAddress(o.endpoint)}`);
    };
    // Some Node 22 releases report a failed upgrade with an error and no close.
    s.onerror = () => {
      if (!opened) later(() => lost(s, 1006, ""), 0);
    };
    s.onmessage = (e) => {
      if (s !== socket) return;
      heardAt = now();
      if (!welcomed && typeof e.data === "string" && isControl(e.data)) {
        welcomed = decodeControl(e.data)?.agentrqBridge === "welcome";
        if (welcomed) cancel(handshake!);
      }
      onFrame(e.data);
    };
    s.onclose = (e) => lost(s, e.code, e.reason);
  };

  /** A socket is over: closed by the other side, or given up on here. */
  const lost = (s: BridgeSocket, code: number, reason: string) => {
    if (s !== socket || stopped) return;
    cancel(handshake!);
    clearDrainPoll();
    agent.child.stdout?.resume();
    socket = undefined;
    ready = false;
    if (!welcomed) closesWithoutWelcome++;
    // Says nothing to a socket already closed; ends one still waiting.
    s.close(1000);
    onClose(code, reason);
  };

  /** Drops the current socket on purpose and opens a fresh one straight away. */
  const reconnectNow = () => {
    clearDrainPoll();
    agent.child.stdout?.resume();
    const s = socket;
    socket = undefined;
    ready = false;
    s?.close(1000);
    connect(true);
  };

  const scheduleReconnect = (fresh: boolean) => {
    const delay = backoffMs(attempt++, random);
    debug(`[native] Reconnecting in ${delay} ms`);
    const gen = generation;
    later(async () => {
      if (closesWithoutWelcome >= PREFLIGHT_AFTER_CLOSES && !(await preflight())) return;
      if (gen === generation) connect(fresh);
    }, delay);
  };

  /**
   * Whether an agent AgentRQ cannot log in can be logged in here instead: there
   * is a terminal to do it at, and it was not tried a moment ago — an agent
   * still refusing straight after a login will not be helped by another.
   */
  const canLogInHere = () =>
    o.login !== undefined &&
    (lastLogin === undefined || now() - lastLogin > LOGIN_RETRY_MS) &&
    (o.inForeground?.() ?? true);

  /** Logs the agent in at this terminal, then starts it again on a new connection. */
  const logInAndRestart = async () => {
    console.error("[acp-gateway] The agent needs a login AgentRQ cannot run; logging it in at this terminal.");
    lastLogin = now();
    generation++;
    stopRelaying();
    clearAuthWatch();
    clearSessionOpenWatch();
    if (!agent.ended) {
      agent.replaced = true;
      // It may hold what the login needs, such as a port.
      await new Promise<void>((resolve) => {
        agent.child.once("exit", () => resolve());
        setTimeout(resolve, PARTING_MS).unref();
        terminateAgentProcess(agent.child);
      });
      if (stopped) return;
    }
    try {
      await o.login!();
    } catch (err) {
      console.error(`[acp-gateway] The login did not work: ${err instanceof Error ? err.message : err}`);
      return stop(1);
    }
    if (stopped) return;
    agent = startAgent();
    connectionId = undefined;
    connect(true);
  };

  const onClose = (code: number, reason: string) => {
    if (loginNeeded) {
      loginNeeded = false;
      void logInAndRestart();
      return;
    }
    if (fatal || FATAL_CLOSES.has(code)) {
      if (!fatal) console.error(`[acp-gateway] AgentRQ closed the connection (${code})${reason ? `: ${reason}` : ""}`);
      return stop(1);
    }
    if (code === 4000) {
      restartAgent(reason || "AgentRQ asked for it");
      connectionId = undefined;
      return scheduleReconnect(true);
    }
    debug(`[native] Connection closed (${code})${reason ? `: ${reason}` : ""}`);
    // 4001 is a grace that expired or a connection the server does not know:
    // the fresh welcome that follows keeps the agent (see keepAgent).
    if (code === 4001) connectionId = undefined;
    scheduleReconnect(code === 4001);
  };

  // Never after stop: stop marks the agent replaced, so its exit is not reported.
  const onAgentExit = (a: Agent, code: number | null, signal: string | null) => {
    generation++;
    clearDrainPoll();
    stopRelaying();
    clearAuthWatch();
    clearSessionOpenWatch();
    console.error(`[acp-gateway] The agent exited (code=${code}, signal=${signal}).`);
    sendControl({ agentrqBridge: "stderr", lines: stderrTail(a.stderr) });
    sendControl({ agentrqBridge: "exit", code, signal });
    const s = socket;
    socket = undefined;
    ready = false;
    try {
      s?.close(1000);
    } catch {
      // Ignore close error on exit
    }
    for (const t of timers) clearTimeout(t);
    timers.clear();
    if (loginNeeded) {
      // It did not wait for AgentRQ to hang up.
      loginNeeded = false;
      void logInAndRestart();
      return;
    }

    const t = now();
    exits.push(t);
    while (exits.length > 0 && exits[0] <= t - RESPAWN_WINDOW_MS) exits.shift();
    if (exits.length >= RESPAWN_LIMIT) {
      const tail = a.stderr.join("\n").trim();
      console.error(
        `[acp-gateway] The agent exited ${RESPAWN_LIMIT} times within 5 minutes; giving up.` +
          (tail ? ` Its last output:\n${tail}` : ""),
      );
      return stop(1);
    }
    const delay = respawnDelayMs(exits.length);
    console.error(`[acp-gateway] Starting it again in ${Math.round(delay / 1000)} s.`);
    later(() => {
      agent = startAgent();
      connectionId = undefined;
      connect(true);
    }, delay);
  };

  const signalHandlers = (["SIGINT", "SIGTERM", "SIGHUP"] as const).map((signal) => {
    const handler = () => {
      console.error(`\n[acp-gateway] Received ${signal}, shutting down...`);
      stop(0);
    };
    process.on(signal, handler);
    return [signal, handler] as const;
  });

  if (!(await preflight()) || stopped) return done;
  agent = startAgent();
  connect(true);
  return done;
}
