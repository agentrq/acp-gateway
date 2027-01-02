#!/usr/bin/env node
/**
 * index.ts
 *
 * The main entry point for acp-gateway.
 *
 * `run` pipes an ACP agent's stdio to AgentRQ's ACP v1 endpoint (see
 * native.ts); AgentRQ is the ACP client and this process only moves bytes. The
 * one-shot commands — login, logout, listing models and the like — talk to the
 * agent here, with no workspace involved.
 */

import { spawn, spawnSync } from "node:child_process";
import { Writable, Readable } from "node:stream";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";
import * as acp from "@agentclientprotocol/sdk";

import { loadMcpConfig, pickAgentrqServer, type McpServerConfig } from "./config.js";
import { runNative, type NativeOptions } from "./native.js";
import { nativeEndpoint, tokenFrom } from "./nativeFrames.js";
import { shownAddress } from "./address.js";
import { LocalACPClient } from "./localClient.js";
import {
  cliLoginCommand,
  describeAuthMethods,
  errorText,
  inForeground,
  isAuthRequiredError,
  listAuthMethods,
  login,
  logout,
  promptUrlElicitationOnTerminal,
  runCliLogin,
  supportsLogout,
  type AuthConnection,
  type LoginOptions,
} from "./auth.js";
import { AgentNotInstalled, defaultCacheDir, resolveAgentLaunch } from "./agentInstall.js";
import { describeAgentInfo } from "./agentInfo.js";
import {
  availableKinds,
  describeAgents,
  fetchRegistry,
  hostPlatformTarget,
  isAgentUnverified,
  type PlatformTarget,
} from "./registry.js";
import { extractModels, extractModes, formatModelsText, formatModesText } from "./models.js";
import { debug, followAgentStderr, isVerbose, setVerbose } from "./log.js";
import { pkg } from "./version.js";
import { authorizeMcpServers, mcpLogin, mcpLogout } from "./mcpOAuth.js";
import { BRIDGE_FLAG, bridgeMain } from "./mcpBridge.js";

/** How long a tool call waits for a human verdict by default: 30 minutes. */
export const DEFAULT_PERMISSION_TIMEOUT_MS = 30 * 60 * 1000;

/** An agent spawned for a one-shot command, after its `initialize` handshake. */
export interface AgentConnection {
  process: any;
  connection: acp.ClientSideConnection;
  acpClient: LocalACPClient;
  initResult: acp.InitializeResponse;
  /** Shows what an agent that died said last; to be called before the gateway ends over it. */
  lastWords?: () => Promise<void>;
}

/** What closing a session needs. */
export interface ClosableSession extends AgentConnection {
  sessionId: string;
}

/** How long to wait for `session/close` RPC before terminating the session process regardless. */
export const CLOSE_SESSION_TIMEOUT_MS = 2000;

/** Whether the agent advertised `session.close` capability during initialize. */
export function supportsCloseSession(
  agentCapabilities: acp.InitializeResponse["agentCapabilities"] | null | undefined,
): boolean {
  const sessions = (
    agentCapabilities as
      | { sessionCapabilities?: { close?: unknown } }
      | null
      | undefined
  )?.sessionCapabilities;
  return sessions?.close !== undefined && sessions?.close !== null && sessions?.close !== false;
}

/**
 * Cleanly closes an agent session: `session/close` if the agent supports it
 * (bounded by a timeout), then the agent process itself.
 */
export async function closeSession(
  session: ClosableSession,
  timeoutMs: number = CLOSE_SESSION_TIMEOUT_MS,
): Promise<void> {
  if (
    supportsCloseSession(session.initResult?.agentCapabilities) &&
    typeof session.connection?.closeSession === "function"
  ) {
    try {
      let timer: ReturnType<typeof setTimeout> | undefined;
      await Promise.race([
        Promise.resolve(
          session.connection.closeSession({ sessionId: session.sessionId }),
        ),
        new Promise<void>((resolve) => {
          timer = setTimeout(() => {
            console.error(
              `[acp] session/close for ${session.sessionId} did not complete in ${timeoutMs}ms`,
            );
            resolve();
          }, timeoutMs);
        }),
      ]);
      if (timer) clearTimeout(timer);
    } catch (err) {
      console.error(
        `[acp] Failed to cleanly close session ${session.sessionId}:`,
        err,
      );
    }
  }

  try {
    terminateAgentProcess(session.process);
  } catch (err) {
    // Process might already be dead or exited
  } finally {
    session.acpClient?.dispose?.();
  }
}

/**
 * Whether a human is sitting in front of this process.
 *
 * Terminal logins hand the agent our own stdio, and the "which login method?"
 * prompt needs someone to answer it — neither works when the gateway runs
 * unattended under a supervisor.
 */
export function isInteractiveTerminal(): boolean {
  return Boolean(process.stdin.isTTY && process.stderr.isTTY);
}

export interface OpenAgentConnectionOptions {
  acpCmdArgs: string[];
  env?: Record<string, string>;
  /** Used in log lines to say which agent process is being talked about. */
  label: string;
  /** Where the agent process runs. Defaults to the gateway's own directory. */
  cwd?: string;
  /**
   * Whether to claim terminal logins. Defaults to whether there is a terminal
   * here to run one in.
   */
  terminalAuth?: boolean;
}

/**
 * Ends an agent process, and on Windows everything it started.
 *
 * `kill()` on Windows terminates only the process it is handed. A batch-file
 * agent runs under a cmd.exe wrapper, and npm runners start the real agent as
 * a child of their own, so killing what we spawned would leave the agent
 * itself running with nobody left to talk to it.
 */
export function terminateAgentProcess(
  child: { pid?: number; kill: () => unknown } | undefined,
  platform: string = process.platform,
  spawnImpl: typeof spawn = spawn,
): void {
  if (!child) return;
  if (platform !== "win32" || child.pid === undefined) {
    child.kill();
    return;
  }
  const killer = spawnImpl("taskkill", ["/pid", String(child.pid), "/T", "/F"], {
    stdio: "ignore",
  });
  // taskkill is part of Windows, but if it cannot be run the agent should
  // still go away — even if its own children outlive it.
  killer.on("error", () => child.kill());
  killer.unref();
}

/**
 * [terminateAgentProcess] for a gateway about to exit, which on Windows takes
 * both the wrapper and a taskkill it did not wait for along with it, and the
 * agent would be left.
 */
export function terminateAgentNow(
  child: { pid?: number; exitCode?: number | null; signalCode?: string | null; kill: () => unknown },
  platform: string = process.platform,
  run?: typeof spawnSync,
): void {
  // Once it has exited its pid may be another program's.
  if ((child.exitCode ?? child.signalCode ?? null) !== null) return;
  if (platform === "win32" && child.pid !== undefined) {
    const args = ["/pid", String(child.pid), "/T", "/F"];
    const { error } = (run ?? spawnSync)("taskkill", args, { stdio: "ignore", timeout: 5000 });
    if (!error) return;
  }
  child.kill();
}

/**
 * The suffixes a bare Windows command may be found under.
 *
 * PATHEXT lists what the shell will append to a name that has no suffix. A
 * name that already carries one of those suffixes — `npx.cmd`, say — is on
 * disk under that exact name, so appending to it would only ever miss.
 */
function windowsCandidateSuffixes(command: string, env: NodeJS.ProcessEnv): string[] {
  const pathext = (env.PATHEXT ?? ".COM;.EXE;.BAT;.CMD").split(";").filter(Boolean);
  const lower = command.toLowerCase();
  if (pathext.some((ext) => lower.endsWith(ext.toLowerCase()))) return [""];
  return pathext;
}

/**
 * The file a bare command name resolves to along PATH, if any.
 *
 * PATHEXT is honoured on Windows, where an executable is rarely named without
 * a suffix — unless the name already carries one, in which case it is looked
 * for as written.
 */
export function resolveOnPath(
  command: string,
  env: NodeJS.ProcessEnv = process.env,
  platform: string = process.platform,
): string | undefined {
  const extensions = platform === "win32" ? windowsCandidateSuffixes(command, env) : [""];
  const separator = platform === "win32" ? ";" : ":";
  for (const dir of (env.PATH ?? "").split(separator).filter(Boolean)) {
    for (const ext of extensions) {
      const candidate = path.join(dir, command + ext);
      if (existsSync(candidate)) return candidate;
    }
  }
  return undefined;
}

/** Whether a command is written as a path rather than a name to look up. */
function isPathLike(command: string, platform: string): boolean {
  return command.includes("/") || (platform === "win32" && command.includes("\\"));
}

/**
 * The file to actually spawn for a command.
 *
 * On Windows the suffix decides whether a shell is needed at all, so a bare
 * name is resolved along PATH first rather than assumed: a stock npm install
 * ships `npx` as a batch file, while a version manager such as Volta shims it
 * as an .exe that can be spawned directly. Elsewhere the name is left alone —
 * spawn resolves it, and no suffix changes how it starts.
 */
export function spawnTarget(
  command: string,
  env: NodeJS.ProcessEnv = process.env,
  platform: string = process.platform,
): string {
  if (platform !== "win32" || isPathLike(command, platform)) return command;
  return resolveOnPath(command, env, platform) ?? command;
}

/**
 * Whether a command can only be started through a shell.
 *
 * A Windows batch file is not an executable, and since the fix for
 * CVE-2024-27980 (Node 18.20.2 / 20.12.2) `spawn` refuses one outright unless
 * a shell is asked for. A stock npm install ships its runners as `.cmd`, so
 * this is where most npm-distributed agents end up.
 */
export function needsShell(command: string, platform: string = process.platform): boolean {
  if (platform !== "win32") return false;
  const lower = command.toLowerCase();
  return lower.endsWith(".cmd") || lower.endsWith(".bat");
}

/**
 * Characters cmd.exe acts on rather than passes along.
 *
 * A caret in front of one makes cmd.exe treat it as text — including a space,
 * which is how a program name with a space in it survives without quotes.
 */
const CMD_META_CHARS = /([()\][%!^"`<>&|;, *?])/g;

/**
 * Escapes the program name for cmd.exe.
 */
export function escapeCmdCommand(command: string): string {
  return command.replace(CMD_META_CHARS, "^$1");
}

/**
 * The npm-generated wrappers that re-enter cmd.exe with the arguments they
 * were given, so that anything escaped for cmd.exe is read a second time.
 */
const CMD_SHIM = /node_modules[\\/]\.bin[\\/][^\\/]+\.cmd$/i;

/**
 * Escapes one argument for a command line cmd.exe hands to a batch file.
 *
 * The line is parsed twice: cmd.exe reads it, then the program's own argument
 * parser reads what cmd.exe passed on. So each argument is quoted for the
 * program (backslash runs before a quote are doubled, per the Windows
 * command-line rules at https://qntm.org/cmd) and the result is then escaped
 * for cmd.exe — twice over for a shim that will hand the line to cmd.exe
 * again. This is the algorithm `cross-spawn` uses, reproduced here rather
 * than taken as a dependency.
 */
export function quoteForCmd(arg: string, doubleEscape = false): string {
  const quoted = `"${escapeBackslashesAndQuotes(arg)}"`;
  const escaped = quoted.replace(CMD_META_CHARS, "^$1");
  return doubleEscape ? escaped.replace(CMD_META_CHARS, "^$1") : escaped;
}

/**
 * Applies the Windows argument rule: a run of backslashes is doubled when a
 * quote (or the closing quote) follows it, and left alone otherwise, and a
 * literal quote is escaped.
 *
 * Written as a single pass rather than the two regexes this used to use.
 * `/(\\*)"/g` asks the engine to match a run of backslashes and then a quote,
 * so a long run with no quote after it is re-tried from every position in the
 * run — quadratic in the length of the run, which is the sort of thing an
 * argument can carry. Counting the run once cannot do that, and says the rule
 * more plainly than the regex did.
 */
function escapeBackslashesAndQuotes(arg: string): string {
  let out = "";
  let slashes = 0;
  for (const ch of arg) {
    if (ch === "\\") {
      slashes++;
      continue;
    }
    if (ch === '"') {
      // The run escapes the quote we are about to add rather than the one in
      // the argument, so it has to survive as literal backslashes: double it.
      out += "\\".repeat(slashes * 2) + '\\"';
    } else {
      out += "\\".repeat(slashes) + ch;
    }
    slashes = 0;
  }
  // Whatever is left runs into the closing quote, so it is doubled too.
  return out + "\\".repeat(slashes * 2);
}

/**
 * The command and arguments to hand `spawn`.
 *
 * Everywhere but a Windows shell spawn these are passed through untouched:
 * `spawn` gives each argument to the child as its own, with no shell in
 * between to re-split them.
 */
export function spawnArgsFor(
  command: string,
  args: string[],
  platform: string = process.platform,
): [string, string[]] {
  if (!needsShell(command, platform)) return [command, args];
  const doubleEscape = CMD_SHIM.test(command);
  return [escapeCmdCommand(command), args.map((arg) => quoteForCmd(arg, doubleEscape))];
}

/** What is to be done when the gateway itself is told to end, the last first. */
const atTheEnd = new Set<() => void>();

/** Does `work` when the gateway is told to end, until the function returned is called. */
export function whenGatewayEnds(work: () => void): () => void {
  if (atTheEnd.size === 0) {
    // Ahead of a running bridge's listener, which exits at once.
    for (const signal of ["SIGHUP", "SIGINT", "SIGTERM"] as const) process.prependListener(signal, endAgentsAndExit);
  }
  atTheEnd.add(work);
  return () => {
    atTheEnd.delete(work);
    if (atTheEnd.size === 0) stopListening();
  };
}

/**
 * Ends `child` when the gateway itself is told to end, which would otherwise
 * leave behind an agent that does not mind its stdin being closed. `after` is
 * called then, once it has been told to end.
 */
export function endWithGateway(child: ReturnType<typeof spawn>, after?: () => void): void {
  const gone = whenGatewayEnds(() => {
    terminateAgentNow(child);
    after?.();
  });
  child.once("exit", gone);
  child.once("error", gone);
}

function endAgentsAndExit(signal: NodeJS.Signals): void {
  for (const work of [...atTheEnd].reverse()) work();
  stopListening();
  // A question may have the terminal take keys rather than lines. Only a
  // terminal has this, and nothing else puts it back from here on.
  try {
    process.stdin.setRawMode?.(false);
  } catch {
    // The terminal is gone, which may be what the signal says.
  }
  // Ended by the signal itself: a shell script goes on after a command that
  // only exits with a code of its own.
  // While a running bridge signs in, its own listener sees to the rest.
  if (process.listenerCount(signal) === 0) process.kill(process.pid, signal);
}

function stopListening(): void {
  for (const signal of ["SIGHUP", "SIGINT", "SIGTERM"] as const) process.off(signal, endAgentsAndExit);
}

/**
 * Whether an agent process ended badly. A clean exit, or one of the signals
 * the gateway itself ends agents with, is routine and not worth printing.
 */
export function agentExitFailed(code: number | null, signal: string | null): boolean {
  if (code !== null) return code !== 0;
  return signal !== null && !["SIGTERM", "SIGKILL", "SIGINT"].includes(signal);
}

/**
 * Shows the end of what a failed agent wrote to stderr. Under `--verbose` it
 * has already been printed as it arrived.
 */
export function showAgentStderr(tail: string): void {
  if (isVerbose() || !tail.trim()) return;
  console.error(`[acp] The agent's last output:\n${tail.trimEnd()}`);
}

/**
 * The "Starting" line is for a gateway that is going to keep running. A
 * command that prints an answer and exits should print just that answer.
 */
export function shouldPrintBanner(options: Pick<GatewayOptions, "command" | "json" | "verbose">): boolean {
  if (options.json) return false;
  return options.command === "run" || options.verbose;
}

/** How long an agent that died is given for what it said to arrive. */
const LAST_WORDS_MS = 1000;

/**
 * Spawns an ACP agent, wires the JSON-RPC streams to it and completes the
 * `initialize` handshake, returning the connection plus what the agent said
 * about itself — including the login methods it advertises.
 */
export async function openAgentConnection({
  acpCmdArgs,
  env,
  label,
  cwd,
  terminalAuth = isInteractiveTerminal(),
}: OpenAgentConnectionOptions): Promise<AgentConnection> {
  const [cmd, ...cmdArgs] = acpCmdArgs;
  debug(`[acp] Spawning agent for ${label}: ${cmd} ${cmdArgs.join(" ")}`);

  const target = spawnTarget(cmd);
  if (target !== cmd) debug(`[acp] Resolved "${cmd}" to ${target}`);
  const agentProcess = spawn(...spawnArgsFor(target, cmdArgs), {
    stdio: ["pipe", "pipe", "pipe"],
    env: { ...process.env, ...env },
    shell: needsShell(target),
    ...(cwd === undefined ? {} : { cwd }),
  });
  endWithGateway(agentProcess);
  const agentStderr = followAgentStderr(agentProcess.stderr);

  const acpClient = new LocalACPClient({
    // A login URL belongs to whoever asked for the login, and at a terminal
    // that is the person reading it — so only offer the terminal prompt when
    // there is a terminal to read it at.
    promptUrlElicitation: isInteractiveTerminal() ? promptUrlElicitationOnTerminal : undefined,
  });

  // Guard against unhandled child-process failures. Without these listeners a
  // crashed agent leaves a broken stdin pipe; the next write raises EPIPE as an
  // uncaught error and takes the gateway down with it.
  agentProcess.on("error", (err: Error) => {
    console.error(`[acp] Agent process error for ${label}:`, err.message);
    showAgentStderr(agentStderr());
    acpClient.dispose();
  });
  agentProcess.on("exit", (code: number | null, signal: string | null) => {
    const message = `[acp] Agent process for ${label} exited (code=${code}, signal=${signal})`;
    if (agentExitFailed(code, signal)) {
      console.error(message);
      showAgentStderr(agentStderr());
    } else {
      debug(message);
    }
    acpClient.dispose();
  });
  // stdin can emit EPIPE when the child dies mid-write; swallow it so it
  // doesn't surface as an uncaught exception.
  agentProcess.stdin?.on("error", (err: Error) => {
    console.error(`[acp] Agent stdin error for ${label}:`, err.message);
  });

  const input = Writable.toWeb(agentProcess.stdin!);
  const output = Readable.toWeb(
    agentProcess.stdout!,
  ) as ReadableStream<Uint8Array>;

  const stream = acp.ndJsonStream(input, output);
  const connection = new acp.ClientSideConnection(
    (_agent) => acpClient,
    stream,
  );

  // The connection closes as the agent dies, which can be before its exit is
  // reported or what it said is read. Not waited for long: a process the agent
  // started may hold its stderr open.
  const gone = new Promise<void>((resolve) => agentProcess.once("close", () => resolve()));
  const lastWords = async (): Promise<void> => {
    if (!connection.signal?.aborted) return;
    await Promise.race([gone, new Promise((resolve) => setTimeout(resolve, LAST_WORDS_MS).unref())]);
    showAgentStderr(agentStderr());
  };

  const initResult = await connection.initialize({
    protocolVersion: acp.PROTOCOL_VERSION,
    clientInfo: {
      name: pkg.name,
      version: pkg.version,
    },
    clientCapabilities: {
      elicitation: {
        url: {},
      },
      // Only claim terminal logins when we can actually hand the agent a
      // terminal; otherwise the agent may offer a method we cannot run.
      auth: {
        terminal: terminalAuth,
      },
    },
  }).catch(async (err) => {
    // An agent that dies on startup takes the gateway with it before its exit
    // is ever reported, so its own explanation is shown here.
    await lastWords();
    showAgentStderr(agentStderr());
    terminateAgentNow(agentProcess);
    throw err;
  });

  debug(
    `[acp] Connected to agent for ${label} (protocol v${initResult.protocolVersion})`,
  );
  if (initResult.authMethods?.length) {
    debug(
      `[auth] Agent offers these login methods:\n${describeAuthMethods(initResult.authMethods)}`,
    );
  }

  return {
    process: agentProcess,
    connection,
    acpClient,
    initResult,
    lastWords,
  };
}

/**
 * Starts a session, logging in first if the agent refuses without one.
 *
 * Agents only report `auth_required` when the session is requested, so this is
 * where a first-run login belongs: authenticate once, then retry.
 */
export async function createSessionWithAuth(
  connection: acp.ClientSideConnection,
  params: acp.NewSessionRequest,
  auth: Omit<LoginOptions, "connection">,
): Promise<acp.NewSessionResponse> {
  try {
    return await connection.newSession(params);
  } catch (err) {
    if (!isAuthRequiredError(err)) throw err;
    console.error("[auth] Agent requires authentication before a session can start.");
    // Everything from here is the login, so everything that goes wrong in it is
    // an authentication failure — whether that is a refusal to pick a method, a
    // terminal login the human abandoned, or the agent still saying no
    // afterwards. Typing it here beats reading messages downstream and missing
    // whichever one nobody thought of.
    try {
      const used = await login({ ...auth, connection: connection as unknown as AuthConnection });
      let session: acp.NewSessionResponse;
      try {
        session = await connection.newSession(params);
      } catch (again) {
        // An agent with no login over ACP may name the command that signs it
        // in ("Please run `auggie login`"); with someone here, run it.
        const command = cliLoginCommand(errorText(again));
        if (!auth.interactive || !command || !(await runCliLogin(command, auth.launch))) throw again;
        session = await connection.newSession(params);
      }
      announceLogin(used);
      return session;
    } catch (authErr) {
      throw new AuthenticationFailed(authErr, Boolean(auth.methods?.length));
    }
  }
}

/** Says the agent is signed in — only once it has accepted a session. */
function announceLogin(method: { name: string; id: string } | undefined): void {
  console.error(
    method
      ? `[auth] Logged in with "${method.name}" (${method.id}): the agent accepts a session.`
      : "[auth] Logged in: the agent accepts a session.",
  );
}

/**
 * Proves a login worked: a fresh agent, started as tasks will start it, must
 * accept a session. Sign-ins that report success without signing anyone in —
 * a login method that does nothing by itself, credentials the agent cannot
 * read back — are caught here rather than on the first task. When the agent's
 * refusal names its own sign-in command, that is run once, at this terminal.
 */
export async function verifyLogin(
  acpCmdArgs: string[],
  env: Record<string, string> | undefined,
  method: { name: string; id: string } | undefined,
  interactive: boolean,
  open: typeof openAgentConnection = openAgentConnection,
): Promise<void> {
  const [cmd, ...cmdArgs] = acpCmdArgs;
  console.error("[auth] Checking that the agent accepts the login (starting a session)...");
  for (let attempt = 0; ; attempt++) {
    const isolated = makeIsolatedDir();
    let refusal: unknown;
    let agent: AgentConnection | undefined;
    try {
      agent = await open({ acpCmdArgs: trustIsolatedDir(acpCmdArgs), env, label: "login check", cwd: isolated.dir });
      await agent.connection.newSession({ cwd: isolated.dir, mcpServers: [] });
    } catch (err) {
      if (!isAuthRequiredError(err)) {
        await agent?.lastWords?.();
        throw err;
      }
      refusal = err;
    } finally {
      agent?.acpClient?.dispose?.();
      if (agent) terminateAgentNow(agent.process);
      isolated.remove();
    }
    if (refusal === undefined) return announceLogin(method);

    const command = cliLoginCommand(errorText(refusal));
    if (attempt === 0 && interactive && command && (await runCliLogin(command, { command: cmd, args: cmdArgs, env }))) {
      continue;
    }
    throw new Error(
      `The agent still refuses to start a session after the login: ${errorText(refusal)}` +
        (command && !interactive ? `. Run "${command.join(" ")}" for this agent in a terminal, or this --login from one.` : ""),
    );
  }
}

/**
 * An agent that could not be authenticated, however the login went wrong.
 *
 * `hasLogin` says whether the agent offered a way in at all. An agent that
 * advertises none is not asking to be logged in — it wants a credential it
 * reads for itself, an API key in the environment or a file on disk — and
 * telling its owner to log in would send them looking for a prompt that does
 * not exist.
 */
export class AuthenticationFailed extends Error {
  constructor(
    readonly cause: unknown,
    readonly hasLogin: boolean = true,
  ) {
    super(cause instanceof Error ? cause.message : String(cause));
    this.name = "AuthenticationFailed";
  }
}

export type GatewayCommand =
  | "run"
  | "login"
  | "logout"
  | "list-auth-methods"
  | "list-agents"
  | "list-models"
  | "agent-info"
  | "mcp-login"
  | "mcp-logout"
  | "help";

export interface GatewayOptions {
  /** How long a tool call waits for a human verdict. 0 waits indefinitely. */
  permissionTimeoutMs: number;
  authMethodId?: string;
  modelId?: string;
  effort?: string;
  /** The session mode AgentRQ puts each new session in, from `--mode`. */
  modeId?: string;
  command: GatewayCommand;
  /** Registry id of the agent to run, instead of a command given after `--`. */
  agentId?: string;
  /** Install a registry binary the registry publishes no checksum for. */
  allowUnverifiedAgent: boolean;
  /**
   * Machine-readable output for `--list-agents` and `--list-models`, instead
   * of the tables meant for a terminal. Nothing else on the command line
   * checks it: a caller parsing this output wants the shape it was written
   * against to hold across releases, which a table meant for reading is never
   * promised to do.
   */
  json: boolean;
  /**
   * Print the gateway's working — connections, notifications, sessions, file
   * access, tool calls and the agent's streamed answer. Without it only what
   * the gateway is asked, what it waits on, how each turn ends, and errors.
   */
  verbose: boolean;
  /** A different registry index, for pinning or for testing. */
  registryUrl?: string;
  /**
   * A config file to read besides the one found near the working directory,
   * for a gateway run from somewhere other than the workspace it belongs to.
   */
  mcpJsonPath?: string;
  /** The ACP endpoint, when it cannot be worked out from .mcp.json. */
  acpUrl?: string;
  /** The .mcp.json server `--mcp-login` / `--mcp-logout` is about. */
  mcpServerName?: string;
  /** Tokens that are not gateway options — the agent command, when no `--` was used. */
  rest: string[];
}

/**
 * Parses the gateway's own flags — everything before the `--` that introduces
 * the agent command.
 */
export function parseGatewayArgs(args: string[]): GatewayOptions {
  const options: GatewayOptions = {
    permissionTimeoutMs: DEFAULT_PERMISSION_TIMEOUT_MS,
    command: "run",
    allowUnverifiedAgent: false,
    json: false,
    verbose: false,
    rest: [],
  };

  for (let i = 0; i < args.length; i++) {
    // A following token is this flag's value only when it isn't a flag itself,
    // so `--login` can stand alone or take a method id.
    const next = args[i + 1];
    const value = next !== undefined && !next.startsWith("-") ? next : undefined;

    switch (args[i]) {
      case "--permission-timeout": {
        const minutes = parseInt(value ?? "", 10);
        if (!isNaN(minutes) && minutes >= 0) {
          options.permissionTimeoutMs = minutes * 60_000;
          i++;
        }
        break;
      }
      case "--auth-method":
        if (value) {
          options.authMethodId = value;
          i++;
        }
        break;
      case "--model":
        if (value) {
          options.modelId = value;
          i++;
        } else {
          console.error("[acp] Warning: --model provided without a valid model identifier; ignoring.");
        }
        break;
      case "--effort":
        if (value) {
          options.effort = value;
          i++;
        } else {
          console.error("[acp] Warning: --effort provided without a level; ignoring.");
        }
        break;
      case "--mode":
        if (value) {
          options.modeId = value;
          i++;
        } else {
          console.error("[acp] Warning: --mode provided without a mode id; ignoring.");
        }
        break;
      case "--login":
        options.command = "login";
        if (value) {
          options.authMethodId = value;
          i++;
        }
        break;
      case "--logout":
        options.command = "logout";
        break;
      case "--mcp-login":
      case "--mcp-logout":
        options.command = args[i] === "--mcp-login" ? "mcp-login" : "mcp-logout";
        if (value) {
          options.mcpServerName = value;
          i++;
        }
        break;
      case "--list-auth-methods":
        options.command = "list-auth-methods";
        break;
      case "--agent":
        if (value) {
          options.agentId = value;
          i++;
        }
        break;
      case "--list-agents":
        options.command = "list-agents";
        break;
      case "--list-models":
        options.command = "list-models";
        break;
      case "--agent-info":
        options.command = "agent-info";
        break;
      case "--allow-unverified-agent":
        options.allowUnverifiedAgent = true;
        break;
      case "--json":
        options.json = true;
        break;
      case "--verbose":
        options.verbose = true;
        break;
      case "--registry-url":
        if (value) {
          options.registryUrl = value;
          i++;
        }
        break;
      case "--mcp-json":
        if (value) {
          options.mcpJsonPath = value;
          i++;
        } else {
          // Said out loud rather than ignored. The gateway would otherwise
          // start against whatever config happened to be near the working
          // directory, which is exactly what this flag was typed to avoid.
          console.error(
            "[acp-gateway] Warning: --mcp-json provided without a path; ignoring.",
          );
        }
        break;
      case "--acp-version":
        // ACP v1 is the only protocol the gateway speaks. The flag is still
        // read, so launch scripts written when it chose between modes keep
        // working with `--acp-version 1`.
        if (value !== "1") {
          console.error("[acp-gateway] --acp-version must be 1, the only version supported");
          process.exit(1);
        }
        i++;
        break;
      case "--acp-url":
        if (value) {
          options.acpUrl = value;
          i++;
        } else {
          console.error("[acp-gateway] Warning: --acp-url provided without a URL; ignoring.");
        }
        break;
      case "--help":
      case "-h":
        options.command = "help";
        break;
      default:
        // Anything unrecognised belongs to the agent command, which may be
        // given without a `--` separator.
        options.rest.push(args[i]);
    }
  }

  return options;
}

/**
 * Prints every agent the registry publishes, and how each one can be run here.
 *
 * `json` prints `{ agents: [{ id, name, runtimes, unverified? }] }` instead — one array
 * entry per agent, `runtimes` being what [availableKinds] says this machine
 * can actually run it as, which is empty rather than omitted for an agent
 * with no build for this platform. `unverified` is true when the agent would
 * install a binary lacking a SHA-256 and is omitted otherwise.
 */
export async function runListAgents(
  registryUrl?: string,
  fetchImpl: typeof fetch = fetch,
  json = false,
  platformTarget: PlatformTarget | undefined = hostPlatformTarget(),
): Promise<void> {
  const registry = await fetchRegistry(registryUrl, fetchImpl);
  const target = platformTarget;
  if (json) {
    console.log(
      JSON.stringify({
        agents: registry.agents.map((agent) => {
          const runtimes = availableKinds(agent, target);
          const unverified = isAgentUnverified(agent, target);
          return {
            id: agent.id,
            name: agent.name,
            runtimes,
            ...(unverified ? { unverified: true } : {}),
          };
        }),
      }),
    );
    return;
  }
  console.log(
    `ACP registry v${registry.version} — ${registry.agents.length} agents ` +
      `(this machine: ${target ?? `${process.platform}/${process.arch}, unsupported`})\n`,
  );
  console.log(describeAgents(registry, target));
  console.log(`\nRun one with: acp-gateway --agent <id>`);
}

/**
 * Works out which command actually starts the agent.
 *
 * `--agent <id>` resolves through the registry — installing the agent when the
 * only distribution is a binary — and otherwise the command given after `--`
 * is used as-is.
 */
export async function resolveAgentCommand(
  options: GatewayOptions,
  explicitCommand: string[],
  fetchImpl: typeof fetch = fetch,
  npxCached: (pkg: string) => Promise<boolean> = npxHolds,
  npxBin: (pkg: string, way: string) => Promise<string | undefined> = npxUnlinkedBin,
): Promise<{ command: string[]; env?: Record<string, string> }> {
  if (!options.agentId) return { command: explicitCommand };

  const registry = await fetchRegistry(options.registryUrl, fetchImpl);
  const spec = await resolveAgentLaunch({
    id: options.agentId,
    registry,
    platformTarget: hostPlatformTarget(),
    allowUnverified: options.allowUnverifiedAgent,
    fetchImpl,
    // A program asking for the models is checking the agent: picking a name
    // must not download an agent that can run to hundreds of megabytes.
    install: !(options.command === "list-models" && options.json),
    npxCached,
  });
  debug(
    `[registry] Running "${options.agentId}" via ${spec.kind}: ${spec.command} ${spec.args.join(" ")}`,
  );

  if (spec.kind === "npx") {
    // A package npm installs without its command — cline@3.0.76 is one — has
    // npx fail with "not found" however often it is started. Its own program
    // is still in the package, so run that.
    const [way, pkgSpec, ...agentArgs] = spec.args;
    const bin = await npxBin(pkgSpec, way);
    if (bin) {
      console.error(
        `[registry] npm installed "${pkgSpec}" without its command; running its program directly: ${bin}`,
      );
      return { command: [...launchFor(bin), ...agentArgs], env: spec.env };
    }
  }

  return { command: [spec.command, ...spec.args], env: spec.env };
}

/** A package's program as a command: a Node script runs under this Node, anything else as itself. */
export function launchFor(bin: string, read: (p: string) => string = (p) => readFileSync(p, "utf8").slice(0, 200)): string[] {
  let head = "";
  try {
    head = read(bin);
  } catch {}
  return /\.[cm]?js$/.test(bin) || /^#!.*\bnode\b/.test(head) ? [process.execPath, bin] : [bin];
}

/** The package name in an npm spec, without its version. */
export function packageName(pkgSpec: string): string {
  const at = pkgSpec.indexOf("@", pkgSpec.startsWith("@") ? 1 : 0);
  return at === -1 ? pkgSpec : pkgSpec.slice(0, at);
}

/**
 * The program of an npx package whose command npm did not link, or undefined
 * when the command is there (or the package cannot be read). With `-y` for
 * `way` it installs the package, as npx would on the agent's first start.
 */
export async function npxUnlinkedBin(
  pkgSpec: string,
  way = "-y",
  run: typeof spawn = spawn,
  exists: (p: string) => boolean = existsSync,
  read: (p: string) => string = (p) => readFileSync(p, "utf8"),
): Promise<string | undefined> {
  const target = spawnTarget("npx");
  const pathVar = await new Promise<string>((resolve) => {
    let out = "";
    const child = run(
      ...spawnArgsFor(target, [way, "-p", pkgSpec, "--", "node", "-e", "process.stdout.write(process.env.PATH || '')"]),
      { stdio: ["ignore", "pipe", "ignore"], shell: needsShell(target), cwd: way === "--no" ? ownDir() : undefined },
    );
    child.stdout?.on("data", (chunk: Buffer) => (out += chunk.toString()));
    child.on("error", () => resolve(""));
    child.on("exit", () => resolve(out));
  });
  const binDir = pathVar
    .split(path.delimiter)
    .find((dir) => dir.includes("_npx") && path.basename(dir) === ".bin");
  if (!binDir) return undefined;
  const name = packageName(pkgSpec);
  let bins: Record<string, string>;
  try {
    const declared = JSON.parse(read(path.join(path.dirname(binDir), name, "package.json"))).bin;
    bins = typeof declared === "string" ? { [name.split("/").pop()!]: declared } : declared ?? {};
  } catch {
    return undefined;
  }
  const unscoped = name.split("/").pop()!;
  const binName = unscoped in bins ? unscoped : Object.keys(bins).length === 1 ? Object.keys(bins)[0] : undefined;
  if (!binName) return undefined;
  const linked = ["", ".cmd", ".ps1"].some((ext) => exists(path.join(binDir, binName + ext)));
  if (linked) return undefined;
  const program = path.join(path.dirname(binDir), name, bins[binName]);
  return exists(program) ? program : undefined;
}

/** A folder of the gateway's own, or undefined where it cannot have one. */
function ownDir(): string | undefined {
  try {
    const dir = path.resolve(defaultCacheDir());
    mkdirSync(dir, { recursive: true });
    return dir;
  } catch {
    return undefined;
  }
}

/**
 * Whether npx already holds a package, asked of npm itself: `npx --no`
 * refuses, rather than installs, a package it does not have. Asked elsewhere,
 * where a copy that belongs to the project here is out of reach.
 */
export function npxHolds(pkg: string, run: typeof spawn = spawn): Promise<boolean> {
  const target = spawnTarget("npx");
  return new Promise((resolve) => {
    const child = run(...spawnArgsFor(target, ["--no", "-p", pkg, "--", "node", "-e", ""]), {
      stdio: "ignore",
      shell: needsShell(target),
      cwd: ownDir(),
    });
    child.on("error", () => resolve(false));
    child.on("exit", (code) => resolve(code === 0));
  });
}

/**
 * Whether a command can actually be run.
 *
 * A path is checked directly; a bare name is looked for along PATH.
 */
export function isRunnable(
  command: string,
  env: NodeJS.ProcessEnv = process.env,
  platform: string = process.platform,
): boolean {
  if (isPathLike(command, platform)) return existsSync(command);
  return resolveOnPath(command, env, platform) !== undefined;
}

/**
 * Refuses to start with an agent that cannot be run.
 *
 * The agent is not spawned until the first task arrives, so without this a
 * mistyped command — or a registry id passed as if it were one — starts a
 * gateway that looks healthy and only fails much later, out of sight.
 */
export function assertAgentRunnable(command: string, usedRegistryId: boolean): void {
  if (isRunnable(command)) return;

  const hint = usedRegistryId
    ? `The registry says to run it as "${command}", which is not installed.`
    : `If "${command}" is an ACP registry agent id, run it with --agent ${command} ` +
      `(--list-agents shows what is published).`;
  throw new Error(`Agent command "${command}" was not found. ${hint}`);
}

/**
 * Commands that only deal with the agent itself. None of them hands the agent
 * a workspace or reports to one, so none needs a .mcp.json — `--list-models` is
 * how someone picks a model, and `--login` how someone signs the agent in,
 * before they have set a workspace up at all.
 */
export const WORKSPACE_OPTIONAL_COMMANDS: ReadonlySet<GatewayCommand> = new Set([
  "list-models",
  "agent-info",
  "list-auth-methods",
  "login",
  "logout",
]);

/**
 * The workspace's MCP config: every server in it, which the agent is handed in
 * each session it opens, and the AgentRQ one among them.
 */
export interface Workspace {
  configs: McpServerConfig[];
  agentrqConfig: McpServerConfig;
}

/**
 * Finds the AgentRQ server a command reports to: its URL and token are where
 * the ACP endpoint comes from.
 *
 * A command that only deals with the agent itself does not go looking for
 * one: a .mcp.json that is missing, or broken, has nothing to do with which
 * models the agent offers or whether it is logged in.
 */
export function loadWorkspace(
  command: GatewayCommand,
  mcpJsonPath: string | undefined,
  startDir: string = process.cwd(),
): Workspace {
  if (WORKSPACE_OPTIONAL_COMMANDS.has(command)) {
    return { configs: [], agentrqConfig: { name: "none", type: "http", env: {} } };
  }
  const configs = loadMcpConfig(startDir, mcpJsonPath);
  return { configs, agentrqConfig: pickAgentrqServer(configs) };
}

/**
 * Makes an empty directory for `--list-models` to run the agent in.
 *
 * The gateway is usually run from a workspace's own directory, and agents look
 * for MCP servers in the directory they run in — Claude reads its .mcp.json,
 * Gemini its .gemini/settings.json. Run there, a listing agent would connect
 * to the workspace on its own and be taken for the workspace's agent. Here it
 * finds nothing to connect to.
 */
export function makeIsolatedDir(): { dir: string; remove: () => void } {
  // Of this person alone, where the system has such a folder.
  const own = process.platform === "win32" ? undefined : process.env.XDG_RUNTIME_DIR;
  const parent = own && path.isAbsolute(own) && existsSync(own) ? own : tmpdir();
  const dir = mkdtempSync(path.join(parent, "acp-gateway-list-models-"));
  return {
    dir,
    remove: () => {
      // On Windows a directory cannot go while the agent just killed is still
      // in it. A stray empty directory in tmp is not worth failing over.
      try {
        rmSync(dir, { recursive: true, force: true });
      } catch {}
    },
  };
}

/**
 * The command that runs the agent in the directory [makeIsolatedDir] made.
 *
 * Cursor refuses a session in a folder nobody trusted, and nobody can have
 * trusted one made a moment ago. `--trust` covers only the folder it runs in,
 * so never pass it for a session in a workspace: that trust is the person's.
 */
export function trustIsolatedDir(acpCmdArgs: string[]): string[] {
  const [given, ...args] = acpCmdArgs;
  // A path to the program goes from the directory the gateway was started in.
  const cmd = isPathLike(given, process.platform) ? path.resolve(given) : given;
  // Either separator: the registry's Windows command has backslashes.
  const program = cmd.split(/[\\/]/).pop()!;
  return /^cursor-agent(\.(cmd|exe))?$/i.test(program) ? [cmd, "--trust", ...args] : [cmd, ...args];
}

/**
 * Runs a one-shot command against the agent and shuts it down again.
 *
 * These commands exist so a login — or a look at what the agent supports — can
 * be done deliberately, before any task arrives, rather than only when a
 * session is refused.
 */
export async function runAgentCommand(
  command: Exclude<GatewayCommand, "run">,
  acpCmdArgs: string[],
  env: Record<string, string> | undefined,
  authMethodId?: string,
  json = false,
  verify: typeof verifyLogin = verifyLogin,
): Promise<void> {
  const [cmd, ...cmdArgs] = acpCmdArgs;
  const isolated = command === "list-models" ? makeIsolatedDir() : undefined;
  let agent: AgentConnection;
  try {
    agent = await openAgentConnection({
      acpCmdArgs: isolated ? trustIsolatedDir(acpCmdArgs) : acpCmdArgs,
      env,
      label: command,
      cwd: isolated?.dir,
      // A program reading the list runs a terminal login in a terminal of its
      // own, with --login <id>, so it is offered every method there is.
      ...(command === "list-auth-methods" && json ? { terminalAuth: true } : {}),
    });
  } catch (err) {
    isolated?.remove();
    throw err;
  }

  try {
    const connection = agent.connection as unknown as AuthConnection;
    const { authMethods, agentCapabilities } = agent.initResult;

    if (command === "agent-info") {
      console.log(describeAgentInfo(agent.initResult, acpCmdArgs.join(" ")));
      return;
    }

    if (command === "list-auth-methods") {
      if (json) {
        console.log(
          JSON.stringify({
            agent: acpCmdArgs.join(" "),
            authMethods: listAuthMethods(authMethods),
            logout: supportsLogout(agentCapabilities),
          }),
        );
        return;
      }
      console.log(
        `Authentication methods for "${acpCmdArgs.join(" ")}":\n${describeAuthMethods(authMethods)}`,
      );
      if (supportsLogout(agentCapabilities)) {
        console.log("\nThe agent also supports --logout.");
      }
      return;
    }

    if (command === "list-models") {
      const newSessionParams: acp.NewSessionRequest = {
        cwd: isolated!.dir,
        mcpServers: [],
      };
      // A program asking for the list is checking the agent, not signing it
      // in: a refusal for want of a sign-in is its answer, and no login starts.
      let sessionResult: acp.NewSessionResponse;
      try {
        sessionResult = json
          ? await agent.connection.newSession(newSessionParams)
          : await createSessionWithAuth(agent.connection, newSessionParams, {
              methods: authMethods,
              launch: { command: cmd, args: cmdArgs, env },
              preferredId: authMethodId,
              interactive: isInteractiveTerminal(),
            });
      } catch (err) {
        if (!json || !isAuthRequiredError(err)) throw err;
        console.log(
          JSON.stringify({ agent: acpCmdArgs.join(" "), models: [], signInRequired: true }),
        );
        return;
      }

      // Every mode the agent offers, for --mode: which of them to offer a
      // person is AgentRQ's call, not the gateway's.
      const modeFields = extractModes(sessionResult.modes);
      try {
        const modelsResult = extractModels(sessionResult.configOptions);
        if (json) {
          // Deliberately narrower than formatModelsText's grouping: a caller
          // parsing this wants a flat list of what it can pass back as
          // --model, not the "(High)"/"(Low)" section labels a person reads
          // the table by.
          console.log(
            JSON.stringify({
              agent: acpCmdArgs.join(" "),
              models: (modelsResult?.models ?? []).map((m) => ({
                id: m.id,
                name: m.name,
                description: m.description ?? "",
                current: !!m.current,
              })),
              ...modeFields,
            }),
          );
        } else if (modelsResult && modelsResult.models.length > 0) {
          console.log(formatModelsText(modelsResult, acpCmdArgs.join(" ")));
        } else if (
          agentCapabilities?.providers &&
          typeof (agent.connection as any).unstable_listProviders === "function"
        ) {
          try {
            const providersRes = await (agent.connection as any).unstable_listProviders({});
            const providers = providersRes?.providers ?? [];
            if (providers.length > 0) {
              console.log(`Configurable providers for "${acpCmdArgs.join(" ")}":\n`);
              for (const p of providers) {
                console.log(`  * ${p.providerId} (${p.supported.join(", ")})`);
              }
            } else {
              console.log(`No configurable models advertised by "${acpCmdArgs.join(" ")}".`);
            }
          } catch {
            console.log(`No configurable models advertised by "${acpCmdArgs.join(" ")}".`);
          }
        } else {
          console.log(`No configurable models advertised by "${acpCmdArgs.join(" ")}".`);
        }
        if (!json && modeFields.modes) {
          console.log(`\n${formatModesText(modeFields.modes, modeFields.currentMode)}`);
        }
      } catch (err) {
        console.error(`[acp] Failed to extract models:`, err);
        if (json) {
          console.log(JSON.stringify({ agent: acpCmdArgs.join(" "), models: [], ...modeFields }));
        } else {
          console.log(`No configurable models advertised by "${acpCmdArgs.join(" ")}".`);
        }
      }

      await closeSession({
        connection: agent.connection,
        sessionId: sessionResult.sessionId,
        process: agent.process,
        acpClient: agent.acpClient,
        initResult: agent.initResult,
      });
      return;
    }

    if (command === "logout") {
      await logout(connection, agentCapabilities);
      return;
    }

    const interactive = isInteractiveTerminal();
    const used = await login({
      connection,
      methods: authMethods,
      launch: { command: cmd, args: cmdArgs, env },
      preferredId: authMethodId,
      interactive,
    });
    // The agent that ran the login goes first, so the check starts afresh. It
    // did not die, so what goes wrong from here is not explained by it.
    agent.lastWords = undefined;
    agent.acpClient?.dispose?.();
    terminateAgentProcess(agent.process);
    await verify(acpCmdArgs, env, used, interactive);
  } catch (err) {
    await agent.lastWords?.();
    throw err;
  } finally {
    agent.acpClient?.dispose?.();
    terminateAgentNow(agent.process);
    isolated?.remove();
  }
}

/**
 * What the ACP bridge runs with, from the gateway's own options and the
 * workspace's AgentRQ entry. A string is the reason it cannot run.
 */
export function nativeOptionsFor(
  options: GatewayOptions,
  acpCmdArgs: string[],
  { configs, agentrqConfig }: Workspace,
  cwd: string = process.cwd(),
  interactive: boolean = isInteractiveTerminal(),
): NativeOptions | string {
  const token = tokenFrom(agentrqConfig);
  if (!token) return "acp-gateway needs the workspace token from .mcp.json";
  if (!agentrqConfig.url && !options.acpUrl) {
    return "acp-gateway needs the AgentRQ URL from .mcp.json, or --acp-url";
  }
  let endpoint: string;
  try {
    endpoint = nativeEndpoint(agentrqConfig.url ?? "", options.acpUrl);
  } catch {
    return `acp-gateway cannot work out the AgentRQ endpoint from "${shownAddress(String(options.acpUrl ?? agentrqConfig.url))}"; pass --acp-url`;
  }
  return {
    acpCmdArgs,
    env: agentrqConfig.env,
    endpoint,
    token,
    agentId: options.agentId ?? path.basename(acpCmdArgs[0] ?? ""),
    modelId: options.modelId,
    effort: options.effort,
    modeId: options.modeId,
    permissionTimeoutMinutes: Math.round(options.permissionTimeoutMs / 60_000),
    authMethodId: options.authMethodId,
    cwd: path.resolve(cwd),
    // Every session the agent opens gets them, as under the MCP bridge: the
    // agent's own tools are configured here, not in AgentRQ.
    mcpServers: configs,
    // AgentRQ never runs a terminal login itself. With a terminal here — a
    // shell, or agentrqd's browser terminal — the bridge runs it instead of
    // stopping.
    login: interactive
      ? () => runAgentCommand("login", acpCmdArgs, agentrqConfig.env, options.authMethodId)
      : undefined,
    inForeground,
  };
}

/** Runs the ACP bridge, or says why it cannot and exits 1. */
export async function startNativeMode(
  options: GatewayOptions,
  acpCmdArgs: string[],
  workspace: Workspace,
  run: (o: NativeOptions) => Promise<void> = runNative,
  exit: (code: number) => void = process.exit.bind(process),
  authorize: typeof authorizeMcpServers = authorizeMcpServers,
): Promise<void> {
  const native = nativeOptionsFor(options, acpCmdArgs, workspace);
  if (typeof native === "string") {
    console.error(`[acp-gateway] ${native}`);
    return exit(1);
  }
  // Servers signed in with --mcp-login get their token as a header; the ones
  // still waiting for a login are named now, rather than the agent quietly
  // going without their tools. The refresh timers run as long as the gateway.
  await authorize(workspace.configs, { skip: workspace.agentrqConfig.name });
  await run(native);
}

/**
 * `--mcp-login <name>` and `--mcp-logout <name>`: sign the gateway in to, or
 * out of, one of .mcp.json's servers. No agent is involved.
 */
export async function runMcpCommand(
  options: GatewayOptions,
  startDir: string = process.cwd(),
  deps: { login?: typeof mcpLogin; logout?: typeof mcpLogout } = {},
): Promise<void> {
  const { login: signIn = mcpLogin, logout: signOut = mcpLogout } = deps;
  const flag = `--${options.command}`;
  const name = options.mcpServerName;
  if (!name) throw new Error(`${flag} needs the name of a server in .mcp.json, e.g. ${flag} <name>`);
  const configs = loadMcpConfig(startDir, options.mcpJsonPath);
  const server = configs.find((c) => c.name === name);
  if (!server) {
    throw new Error(
      `There is no MCP server named "${name}" in .mcp.json. It has: ${configs.map((c) => c.name).join(", ")}.`,
    );
  }
  if (options.command === "mcp-logout") return signOut(server);
  await signIn(server, { interactive: isInteractiveTerminal() });
}

/**
 * The full help text.
 *
 * Shown for `--help`, and when the gateway is run with nothing to do — at
 * which point the reason someone is looking at the terminal is that they do
 * not yet know what to type.
 */
export function helpText(version: string = pkg.version): string {
  return `acp-gateway ${version} — bridges an ACP agent to an agentrq workspace.

USAGE
  acp-gateway [options] -- <agent-command> [agent-args...]
  acp-gateway [options] --agent <registry-id>

  The agent is either a command you supply after \`--\`, or an id from the ACP
  registry. Everything after \`--\` is passed to the agent untouched. Its ACP
  stream is piped to AgentRQ's ACP v1 endpoint, which speaks ACP itself.
  Needs Node 22 or newer.

AGENT
  --agent <registry-id>       Run an agent from the ACP registry, installing it
                              if needed, instead of a command you supply.
  --list-agents               List every agent in the registry, and how each one
                              can run on this machine. Exits.
  --list-models               List models supported by the agent. Exits.
  --json                      With --list-agents, --list-models or
                              --list-auth-methods, print machine-readable JSON
                              instead of a table. --list-models --json is a
                              check: it installs nothing ("installed": false
                              for an agent not here yet) and starts no login
                              ("signInRequired": true for an agent that wants
                              one).
  --model <model-id>          Select a specific model for the session.
  --effort <level>            Select a reasoning effort level (e.g. low, medium, high).
  --mode <mode-id>            Start each session in this mode; --list-models
                              lists the ones the agent offers.
  --agent-info                What the agent says it supports — session
                              lifecycle, prompt content, MCP transports and
                              logins. Only a live handshake can tell you. Exits.
  --allow-unverified-agent    Install a registry binary that publishes no
                              checksum. Off by default: without a checksum there
                              is no way to tell what was downloaded.
  --registry-url <url>        Read a different registry index, for pinning it or
                              for testing.

AUTHENTICATION
  --list-auth-methods         List the login methods the agent offers. Exits.
  --login [method-id]         Log in to the agent. With no id, and a terminal to
                              ask in, you are asked which method to use. Exits.
  --logout                    Log out of the agent, where it supports it. Exits.
  --auth-method <id>          The method to use when the agent demands a login
                              mid-run. Defaults to choosing one automatically.

MCP SERVER LOGIN
  --mcp-login <name>          Sign in to an MCP server from .mcp.json that wants
                              an OAuth login. Once done, the agent is handed its
                              token in every session. Exits.
  --mcp-logout <name>         Forget the saved login for that server. Exits.

BRIDGE
  --permission-timeout <min>  How long a tool call waits for someone to approve
                              it before the turn is cancelled. Defaults to 30.
                              0 waits indefinitely, which is what a wedged
                              gateway looks like — use it knowingly.
  --mcp-json <path>           An MCP config to read as well as the one found
                              near the working directory, for running the
                              gateway from outside its workspace. Any filename;
                              a directory means the .mcp.json inside it. Its
                              servers win where the names collide.
  --acp-url <url>             The ACP endpoint, when it cannot be worked out
                              from .mcp.json.

OTHER
  --verbose                   Print everything: the connection to AgentRQ, the
                              agent's own logs, and what the one-shot commands
                              exchange with the agent. Without it, only task
                              and permission summaries, warnings and errors —
                              and commands that print something and exit print
                              only that.
  --help, -h                  Show this help. Exits.

EXAMPLES
  acp-gateway --agent gemini                     Run Gemini from the registry
  acp-gateway -- gemini --acp                    Run an agent you installed
  acp-gateway --list-agents                      See what the registry offers
  acp-gateway --list-models --agent gemini       See models supported by Gemini
  acp-gateway --model gemini-2.5-pro -- gemini --acp
  acp-gateway --agent-info --agent gemini        See what that agent supports
  acp-gateway --login -- gemini --acp            Log in before running anything
  acp-gateway --mcp-login linear                 Sign in to the "linear" MCP server
  acp-gateway --mcp-json ~/work/.mcp.json -- gemini --acp

The workspace comes from .mcp.json, searched for in the current directory and up
to three directories above it; only its AgentRQ URL and token are used.
--mcp-json names one directly, wherever it lives and whatever it is called.
--list-models, --agent-info, --list-auth-methods, --login and --logout do not
need a workspace.`;
}

export function printHelp(): void {
  console.log(helpText());
}

/** Reads the command line and does what it asks; exported, with its dependencies, for tests. */
export async function main(
  args: string[] = process.argv.slice(2),
  deps: {
    exit?: (code: number) => void;
    listAgents?: typeof runListAgents;
    gateway?: typeof runGateway;
    mcpCommand?: typeof runMcpCommand;
    mcpBridge?: typeof bridgeMain;
  } = {},
): Promise<void> {
  const {
    exit = process.exit.bind(process),
    listAgents = runListAgents,
    gateway = runGateway,
    mcpCommand = runMcpCommand,
    mcpBridge = bridgeMain,
  } = deps;

  // An agent starting one of .mcp.json's http servers as stdio (mcpServers.ts):
  // stdout is the agent's JSON-RPC line, so nothing else may print there.
  if (args[0] === BRIDGE_FLAG) return mcpBridge(process.env, undefined, exit);

  // Everything after `--` is the agent command. Without a separator the
  // gateway's own options are still recognised and whatever is left over is
  // the command, so `acp-gateway --agent gemini` needs no trailing `--`.
  const cmdStartIndex = args.indexOf("--");
  const gatewayArgs = cmdStartIndex !== -1 ? args.slice(0, cmdStartIndex) : args;
  const options = parseGatewayArgs(gatewayArgs);
  const explicitCommand =
    cmdStartIndex !== -1 ? args.slice(cmdStartIndex + 1) : options.rest;

  const { command } = options;
  setVerbose(options.verbose);

  if (command === "help") {
    printHelp();
    return exit(0);
  }

  // Listing the registry needs neither a workspace nor an agent.
  if (command === "list-agents") {
    await listAgents(options.registryUrl, undefined, options.json);
    return exit(0);
  }

  // Signing in to an MCP server needs the workspace's .mcp.json, but no agent.
  if (command === "mcp-login" || command === "mcp-logout") {
    try {
      await mcpCommand(options);
    } catch (err) {
      console.error(`[acp-gateway] ${err instanceof Error ? err.message : err}`);
      return exit(1);
    }
    return exit(0);
  }

  // Nothing to run: the reason someone is looking at the terminal now is that
  // they do not yet know what to type, so show the help rather than an error
  // about a workspace they have not got to yet.
  if (!options.agentId && explicitCommand.length === 0) {
    printHelp();
    return exit(1);
  }

  if (shouldPrintBanner(options)) console.log(`Starting [acp-gateway] ${pkg.name} v${pkg.version}`);

  await gateway(options, explicitCommand);
}

/**
 * Everything `main` does once it knows there is an agent to deal with: find
 * the workspace, work out the agent's command, then either run a one-shot
 * command against it or bridge it to AgentRQ.
 *
 * Out here rather than in `main` so it can be tested; `main` reads the real
 * process arguments and never returns.
 */
export async function runGateway(
  options: GatewayOptions,
  explicitCommand: string[],
  deps: {
    resolve?: typeof resolveAgentCommand;
    agentCommand?: typeof runAgentCommand;
    bridge?: typeof startNativeMode;
    exit?: (code: number) => void;
    startDir?: string;
  } = {},
): Promise<void> {
  const {
    resolve = resolveAgentCommand,
    agentCommand = runAgentCommand,
    bridge = startNativeMode,
    exit = process.exit.bind(process),
    startDir = process.cwd(),
  } = deps;

  // These failures are all things the user can act on — a missing .mcp.json,
  // an unknown registry id, no build for this platform, an unverifiable
  // download, a mistyped command — so they get a sentence rather than a stack
  // trace.
  const fail = (err: unknown): void => {
    console.error(`[acp-gateway] ${err instanceof Error ? err.message : err}`);
    exit(1);
  };

  let workspace: Workspace;
  let resolved: Awaited<ReturnType<typeof resolveAgentCommand>>;
  try {
    // Optional for the commands that only ask the agent about itself.
    workspace = loadWorkspace(options.command, options.mcpJsonPath, startDir);
    resolved = await resolve(options, explicitCommand);
    assertAgentRunnable(resolved.command[0], Boolean(options.agentId));
  } catch (err) {
    if (err instanceof AgentNotInstalled) {
      console.log(JSON.stringify({ agent: options.agentId, models: [], installed: false }));
      return exit(0);
    }
    return fail(err);
  }
  const acpCmdArgs = resolved.command;
  const { agentrqConfig } = workspace;
  if (resolved.env) {
    // The registry entry's env is part of how that agent must be launched, so
    // it travels with the command.
    agentrqConfig.env = { ...agentrqConfig.env, ...resolved.env };
  }

  if (options.command === "run") {
    return bridge(options, acpCmdArgs, workspace);
  }
  // One-shot commands talk to the agent and exit.
  try {
    await agentCommand(
      options.command,
      acpCmdArgs,
      agentrqConfig.env,
      options.authMethodId,
      options.json,
    );
  } catch (err) {
    return fail(err);
  }
  exit(0);
}

if (process.env.NODE_ENV !== "test") {
  // The bridge reconnects on its own, so a stray rejected promise or async
  // error from a dropped connection should be logged, not fatal. Without these
  // nets, Node terminates the process on the first unhandled rejection.
  process.on("unhandledRejection", (reason) => {
    console.error("[acp-gateway] Unhandled promise rejection (continuing):", reason);
  });
  process.on("uncaughtException", (err) => {
    console.error("[acp-gateway] Uncaught exception (continuing):", err);
  });

  // A rejection from main() itself means startup failed — that is genuinely
  // fatal, so exit.
  main().catch((err) => {
    console.error("[fatal]", err);
    process.exit(1);
  });
}
