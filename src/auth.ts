/**
 * auth.ts
 *
 * ACP authentication support: reading the login methods an agent advertises
 * during `initialize`, recognising the protocol's `auth_required` failure, and
 * running either kind of login on the user's behalf.
 *
 * See https://agentclientprotocol.com/protocol/v1/authentication
 */

import { spawn, spawnSync } from "node:child_process";
import { existsSync } from "node:fs";
import * as path from "node:path";
import { createInterface } from "node:readline/promises";
import type * as acp from "@agentclientprotocol/sdk";
import { endWithGateway, needsShell, spawnArgsFor, spawnTarget } from "./index.js";
import { AGENT_STDERR_TAIL_LENGTH, debug, showingAgentStderr } from "./log.js";

/** JSON-RPC code ACP reserves for "the user must authenticate first". */
export const AUTH_REQUIRED_CODE = -32000;

/** The slice of the ACP connection the login and logout flows drive. */
export interface AuthConnection {
  authenticate(params: { methodId: string }): Promise<unknown>;
  logout(params: Record<string, never>): Promise<unknown>;
}

/** How to re-run the configured agent binary for a `terminal` login. */
export interface AgentLaunch {
  command: string;
  args: string[];
  env?: Record<string, string | undefined>;
}

export type AuthMethodType = "agent" | "terminal" | "env_var";

/**
 * `type` discriminates the kinds of auth method on the wire, and the protocol
 * treats a missing `type` as `agent`. `env_var` is an API key: the client sets
 * the variables it names when it starts the agent, and never sends the method
 * to `authenticate`.
 */
export function authMethodType(method: acp.AuthMethod): AuthMethodType {
  const type = (method as { type?: string }).type;
  return type === "terminal" || type === "env_var" ? type : "agent";
}

/** One variable an `env_var` method asks for. */
export interface AuthMethodVar {
  name: string;
  label?: string;
  secret: boolean;
  optional: boolean;
}

/** The variables an `env_var` method names, ignoring any entry with no name. */
export function authMethodVars(method: acp.AuthMethod): AuthMethodVar[] {
  const vars = (method as { vars?: unknown }).vars;
  if (!Array.isArray(vars)) return [];
  return vars.flatMap((v) => {
    if (!v || typeof v !== "object" || typeof v.name !== "string" || !v.name) return [];
    return [
      {
        name: v.name,
        ...(typeof v.label === "string" && v.label ? { label: v.label } : {}),
        // The schema's defaults: a variable is a secret, and required.
        secret: v.secret !== false,
        optional: v.optional === true,
      },
    ];
  });
}

/** A login method as `--list-auth-methods --json` prints it. */
export interface AuthMethodListing {
  id: string;
  name: string;
  description: string;
  type: AuthMethodType;
  vars?: AuthMethodVar[];
  link?: string;
}

/**
 * The agent's login methods for a program to read: AgentRQ lists them, runs
 * a terminal or agent login with `--login <id>`, and asks for an API key by the
 * variables an `env_var` method names.
 */
export function listAuthMethods(
  methods: readonly acp.AuthMethod[] | null | undefined,
): AuthMethodListing[] {
  return (methods ?? []).map((m) => {
    const type = authMethodType(m);
    const link = (m as { link?: unknown }).link;
    return {
      id: m.id,
      name: m.name,
      description: m.description ?? "",
      type,
      ...(type === "env_var" ? { vars: authMethodVars(m) } : {}),
      ...(typeof link === "string" && link ? { link } : {}),
    };
  });
}

/** Renders the agent's login options as a numbered list for the terminal. */
export function describeAuthMethods(
  methods: readonly acp.AuthMethod[] | null | undefined,
): string {
  if (!methods?.length) {
    return "The agent advertises no authentication methods — no login is needed.";
  }
  return methods
    .map((m, i) => {
      const type = authMethodType(m);
      const kind =
        type === "terminal"
          ? " [terminal login]"
          : type === "env_var"
            ? ` [API key: ${authMethodVars(m).map((v) => v.name).join(", ")}]`
            : "";
      const description = m.description ? ` — ${m.description}` : "";
      return `  ${i + 1}. ${m.name} (${m.id})${kind}${description}`;
    })
    .join("\n");
}

/** Pulls `code`/`message` out of a JSON-RPC failure in either shape it arrives in. */
function errorParts(err: unknown): { code?: number; message: string } {
  if (!err || typeof err !== "object") return { message: "" };
  const candidate = err as { code?: unknown; message?: unknown; error?: unknown };
  const source =
    candidate.error && typeof candidate.error === "object"
      ? (candidate.error as { code?: unknown; message?: unknown })
      : candidate;
  return {
    code: typeof source.code === "number" ? source.code : undefined,
    message: typeof source.message === "string" ? source.message : "",
  };
}

/**
 * Everything a failure says, for a person and for finding a sign-in command
 * in: its message, and the `data` agents put their explanation in.
 */
export function errorText(err: unknown): string {
  const { message } = errorParts(err);
  const holder = err && typeof err === "object" ? (err as { data?: unknown; error?: { data?: unknown } }) : {};
  const data = holder.data ?? holder.error?.data;
  const detail =
    data === undefined || data === null
      ? ""
      : typeof data === "string"
        ? data
        : typeof (data as { details?: unknown }).details === "string"
          ? (data as { details: string }).details
          : JSON.stringify(data);
  const text = detail && !message.includes(detail) ? [message, detail].filter(Boolean).join(": ") : message;
  return text || (err instanceof Error ? err.message : String(err));
}

/**
 * Tells an "authenticate first" refusal apart from any other failure.
 *
 * ACP carries `auth_required` on the reserved code -32000, which agents also
 * use for unrelated errors (a denied permission, for one), so the message has
 * to agree before we send the user through a login.
 */
export function isAuthRequiredError(err: unknown): boolean {
  const { code, message } = errorParts(err);
  return code === AUTH_REQUIRED_CODE && /auth/i.test(message);
}

export interface PickAuthMethodOptions {
  /** Method id the user named explicitly (`--auth-method`). */
  preferredId?: string;
  /** Whether this process can host an interactive `terminal` login. */
  allowTerminal?: boolean;
}

/**
 * Chooses the login method to run without asking anyone.
 *
 * An explicitly named id always wins. Otherwise `agent` methods come first:
 * the agent drives those itself, so they work in an unattended gateway, while
 * a `terminal` method needs a human at a TTY.
 */
export function pickAuthMethod(
  methods: readonly acp.AuthMethod[] | null | undefined,
  { preferredId, allowTerminal = false }: PickAuthMethodOptions = {},
): acp.AuthMethod | undefined {
  if (!methods?.length) return undefined;
  if (preferredId) return methods.find((m) => m.id === preferredId);
  return (
    methods.find((m) => authMethodType(m) === "agent") ??
    (allowTerminal ? methods.find((m) => authMethodType(m) === "terminal") : undefined)
  );
}

/** Reads one line from the user; replaceable in tests. */
export type Asker = (question: string) => Promise<string>;

/** Asks on stderr so the gateway's stdout stays free for its own output. */
async function askOnTerminal(question: string): Promise<string> {
  await dropTyped();
  const rl = createInterface({ input: process.stdin, output: process.stderr });
  try {
    return await rl.question(question);
  } finally {
    rl.close();
  }
}

/**
 * Asks the user which login to use, the way an editor would on first run.
 *
 * A single method needs no question. An empty answer takes the first method,
 * and an unrecognised one re-asks rather than logging in with something the
 * user did not choose.
 */
export async function promptForAuthMethod(
  methods: readonly acp.AuthMethod[],
  ask: Asker = askOnTerminal,
): Promise<acp.AuthMethod | undefined> {
  if (!methods.length) return undefined;
  if (methods.length === 1) return methods[0];

  console.error(`\n[auth] The agent requires a login. Available methods:\n${describeAuthMethods(methods)}`);
  for (let attempt = 0; attempt < 3; attempt++) {
    const answer = (await ask(`[auth] Choose a method [1-${methods.length}, default 1]: `)).trim();
    if (!answer) return methods[0];

    const byIndex = Number(answer);
    if (Number.isInteger(byIndex) && byIndex >= 1 && byIndex <= methods.length) {
      return methods[byIndex - 1];
    }
    const byId = methods.find((m) => m.id === answer);
    if (byId) return byId;

    console.error(`[auth] "${answer}" is not one of the listed methods.`);
  }
  return undefined;
}

/**
 * Waits at the terminal while the human completes a login in a browser.
 *
 * The URL and whatever the agent asked them to carry to it — a device code,
 * usually — are already on screen by the time this runs; all that is left is
 * to know when they are done. `signal` fires when the agent answers that
 * question for itself, which the browser flows generally do.
 */
export async function promptUrlElicitationOnTerminal({
  signal,
}: {
  message: string;
  url: string;
  signal: AbortSignal;
}): Promise<{ action: "accept" | "cancel" }> {
  await dropTyped();
  const rl = createInterface({ input: process.stdin, output: process.stderr });
  try {
    await rl.question(`[auth] Press Enter once you have finished signing in: `, { signal });
    return { action: "accept" };
  } catch {
    // Either the agent finished the login without us (signal) or stdin closed.
    if (signal.reason === "complete") {
      process.stderr.write("\n");
      return { action: "accept" };
    }
    return { action: "cancel" };
  } finally {
    rl.close();
  }
}

/** Reads one answer, giving up when `signal` fires; replaceable in tests. */
export type AbortableAsker = (question: string, signal: AbortSignal) => Promise<string>;

export async function askOnTerminalUntil(question: string, signal: AbortSignal): Promise<string> {
  await dropTyped();
  const rl = createInterface({ input: process.stdin, output: process.stderr });
  try {
    return await rl.question(question, { signal });
  } finally {
    rl.close();
  }
}

/**
 * Whether a question can be asked while the gateway goes on with its work. The
 * system suspends one that runs in a shell's background, bridge and all, when
 * it touches the terminal.
 */
export function inForeground(
  isTTY: boolean = process.stdin.isTTY,
  platform: string = process.platform,
  run: typeof spawnSync = spawnSync,
): boolean {
  if (!isTTY || platform === "win32") return true;
  const args = ["-o", "pgid=", "-o", "tpgid=", "-p", String(process.pid)];
  const said = run("ps", args, { stdio: ["ignore", "pipe", "ignore"], encoding: "utf8" }).stdout ?? "";
  const [own, foreground] = said.trim().split(/\s+/).map(Number);
  // A ps that cannot tell, or a terminal that suspends nobody.
  return !(foreground > 0) || own === foreground;
}

/** Forgets what was typed at the terminal before there was anything to answer. */
export async function dropTyped(stdin: NodeJS.ReadStream = process.stdin): Promise<void> {
  if (!stdin.isTTY) return;
  try {
    stdin.setRawMode(true);
    stdin.resume();
    await new Promise((resolve) => setTimeout(resolve, 50));
    stdin.pause();
    stdin.setRawMode(false);
  } catch {
    // The terminal is gone, and nothing will be typed.
  }
}

/** Hosts that only mean something on the machine the agent runs on. */
const LOOPBACK_HOSTS = new Set(["127.0.0.1", "localhost", "[::1]"]);

/**
 * Finds the loopback address an agent's browser login sends the browser back to.
 *
 * An OAuth login the agent runs itself — antigravity's Google sign-in, for one —
 * prints a URL whose `redirect_uri` is a one-shot server on 127.0.0.1. A
 * browser on another computer is sent back to its own 127.0.0.1, where nothing
 * is listening, and the login waits until it times out.
 */
export function findLoopbackRedirect(text: string): URL | undefined {
  for (const [candidate] of text.matchAll(/https?:\/\/[^\s"'<>]+/g)) {
    let redirect: URL;
    try {
      redirect = new URL(new URL(candidate).searchParams.get("redirect_uri") ?? "");
    } catch {
      continue;
    }
    if (redirect.protocol === "http:" && LOOPBACK_HOSTS.has(redirect.hostname)) return redirect;
  }
  return undefined;
}

/**
 * Turns the address the human pasted into the request to send the agent.
 *
 * It has to be the agent's redirect — same host, port and path — carrying the
 * provider's answer (`code`, or `error` when consent was refused). The agent's
 * server answers exactly one request, so anything else is turned away here
 * rather than spending the login on it. Only the query is taken from what was
 * pasted: the request never goes anywhere but the agent's own server.
 */
export function redirectToDeliver(answer: string, redirect: URL): URL | undefined {
  let pasted: URL;
  try {
    pasted = new URL(answer.trim(), redirect);
  } catch {
    return undefined;
  }
  if (pasted.host !== redirect.host || pasted.pathname !== redirect.pathname) return undefined;
  if (!pasted.searchParams.has("code") && !pasted.searchParams.has("error")) return undefined;
  const delivered = new URL(redirect.href);
  delivered.search = pasted.search;
  return delivered;
}

/**
 * Carries a browser's redirect back to the agent when the browser cannot.
 *
 * Asks for the address the browser ended up on and requests it on this
 * machine, as the browser would have. Stops asking as soon as the login ends
 * by itself (`signal`) — a browser on this machine reaches the agent directly.
 */
export async function relayLoopbackRedirect(
  redirect: URL,
  signal: AbortSignal,
  ask: AbortableAsker = askOnTerminalUntil,
): Promise<void> {
  console.error(
    `[auth] Signing in from a browser on another computer? Its last page, on ${redirect.host}, ` +
      `will not load there. Copy that page's address from the address bar and paste it here.`,
  );
  for (let attempt = 0; attempt < 3; attempt++) {
    let answer: string;
    try {
      answer = await ask(`[auth] Address the browser ended up on: `, signal);
    } catch {
      // The login finished without us, or stdin closed; either way, stop asking.
      if (signal.aborted) process.stderr.write("\n");
      return;
    }
    const url = redirectToDeliver(answer, redirect);
    if (!url) {
      console.error(
        `[auth] That is not an address on ${redirect.host}${redirect.pathname} with a code in it.`,
      );
      continue;
    }
    try {
      // The agent answers with a landing page, or a redirect to another of its
      // own; neither is for us to follow.
      await fetch(url, { redirect: "manual" });
      console.error("[auth] Handed the sign-in to the agent; waiting for it to finish.");
    } catch (err) {
      // fetch only ever fails with a TypeError; nothing listening is the usual one.
      console.error(
        `[auth] Could not reach the agent at ${redirect.host} (${(err as Error).message}); ` +
          `its login may have timed out already.`,
      );
    }
    return;
  }
}

/**
 * Asks the agent to log in, showing what it says meanwhile — which may be the
 * only place it says where to log in — and, with someone at the terminal,
 * offering to carry a loopback redirect back to it.
 */
async function authenticateAgent(
  connection: AuthConnection,
  method: acp.AuthMethod,
  interactive: boolean,
  ask?: AbortableAsker,
): Promise<void> {
  const done = new AbortController();
  let said = "";
  let relaying: Promise<void> | undefined;
  const watch = (text: string) => {
    if (relaying) return;
    said = (said + text).slice(-AGENT_STDERR_TAIL_LENGTH);
    // Only whole lines: a URL cut off mid-chunk could name the wrong port.
    const redirect = findLoopbackRedirect(said.slice(0, said.lastIndexOf("\n") + 1));
    if (redirect) relaying = relayLoopbackRedirect(redirect, done.signal, ask);
  };
  try {
    await showingAgentStderr(
      () => connection.authenticate({ methodId: method.id }),
      interactive ? watch : undefined,
    );
  } finally {
    done.abort();
    await relaying;
  }
}

/**
 * The sign-in command an agent tells its user to run, from a method's
 * description or a refusal: "Run `kilo auth login` in the terminal", "Run
 * 'agent login' first", "Please run `auggie login`". Only a command that signs
 * in counts, so an unrelated instruction is never run.
 */
export function cliLoginCommand(text: string | null | undefined): string[] | undefined {
  for (const [, command] of (text ?? "").matchAll(/\brun\s+[`'"]([^`'"]+)[`'"]/gi)) {
    const words = command.trim().split(/\s+/);
    if (words.length > 1 && words.slice(1).some((w) => /^(login|auth|signin|sign-in)$/i.test(w))) {
      return words;
    }
  }
  return undefined;
}

/** A program's name without its directory or a Windows extension. */
function programName(command: string): string {
  return path.basename(command).replace(/\.(exe|cmd|bat)$/i, "");
}

/**
 * How to run an agent's own sign-in command, `words`, the way the agent itself
 * is launched: a package runner runs the named program from the same package
 * (`npx -y -p <package> kilo auth login`), and an installed binary runs itself,
 * or the program beside it, with the command's arguments. Undefined when the
 * command names a program that is not this agent's.
 */
export function cliLoginLaunch(words: string[], launch: AgentLaunch): AgentLaunch | undefined {
  const [program, ...rest] = words;
  const runner = programName(launch.command);
  if (runner === "npx" || runner === "uvx") {
    const pkg = launch.args.find((a) => !a.startsWith("-"));
    if (!pkg) return undefined;
    const args = runner === "npx" ? ["-y", "-p", pkg, program, ...rest] : ["--from", pkg, program, ...rest];
    return { command: launch.command, args, env: launch.env };
  }
  const name = programName(launch.command);
  if (name === program || name.endsWith(`-${program}`)) {
    return { command: launch.command, args: rest, env: launch.env };
  }
  const beside = path.join(path.dirname(launch.command), program);
  if (path.isAbsolute(launch.command) && existsSync(beside)) {
    return { command: beside, args: rest, env: launch.env };
  }
  return undefined;
}

/**
 * Runs the sign-in command an agent names, at this terminal. The command
 * replaces the agent's own arguments: it is the agent's program, run to sign
 * in rather than to speak ACP.
 */
export async function runCliLogin(words: string[], launch: AgentLaunch): Promise<boolean> {
  const cli = cliLoginLaunch(words, launch);
  if (!cli) return false;
  await runTerminalAuth({ id: words.join(" "), name: words.join(" ") } as acp.AuthMethod, cli);
  return true;
}

/**
 * Remembers how the terminal is set, for a program that is ended while it
 * reads single keys: the shell would be left without echo. Gives back what
 * puts it right, where there is such a terminal.
 */
export function keepTerminal(
  isTTY: boolean = process.stdin.isTTY,
  platform: string = process.platform,
  run: typeof spawnSync = spawnSync,
): (() => void) | undefined {
  if (!isTTY || platform === "win32") return undefined;
  const saved = run("stty", ["-g"], { stdio: ["inherit", "pipe", "ignore"], encoding: "utf8" }).stdout?.trim();
  if (!saved) return undefined;
  return () => void run("stty", [saved], { stdio: ["inherit", "ignore", "ignore"] });
}

/**
 * Runs a `terminal` login by re-launching the configured agent interactively.
 *
 * The protocol has the client reproduce its own agent invocation with the
 * method's extra args and env, hand the process the user's terminal, and read
 * success off the exit status.
 */
export async function runTerminalAuth(
  method: acp.AuthMethod,
  launch: AgentLaunch,
): Promise<void> {
  const extra = (method as { args?: string[] }).args ?? [];
  const extraEnv = (method as { env?: Record<string, string> }).env ?? {};
  const args = [...launch.args, ...extra];

  console.error(
    `[auth] Running terminal login: ${launch.command} ${args.join(" ")}\n` +
      `[auth] Complete the login in your terminal; the gateway resumes when it exits.`,
  );

  if (process.stdin.isTTY) await dropTyped();
  const restoreTerminal = keepTerminal();
  const target = spawnTarget(launch.command);
  const child = spawn(...spawnArgsFor(target, args), {
    stdio: "inherit",
    shell: needsShell(target),
    env: { ...process.env, ...launch.env, ...extraEnv } as NodeJS.ProcessEnv,
  });

  // Left running, it would go on taking what is typed in the shell.
  endWithGateway(child, restoreTerminal);

  await new Promise<void>((resolve, reject) => {
    child.on("error", (err: Error) =>
      reject(new Error(`Terminal login "${method.id}" failed to start: ${err.message}`)),
    );
    child.on("exit", (code: number | null, signal: string | null) => {
      if (code === 0) return resolve();
      reject(
        new Error(
          `Terminal login "${method.id}" failed (code=${code}, signal=${signal}). ` +
            `If it showed a code or a link, it may have expired before it was approved: ` +
            `run the same --login again and approve it within a few minutes.`,
        ),
      );
    });
  });
}

export interface RunAuthOptions {
  /** Whether a human is at the terminal to paste a browser's redirect back. */
  interactive?: boolean;
  askUntil?: AbortableAsker;
}

/** Runs whichever kind of login the chosen method calls for. */
export async function runAuthMethod(
  connection: AuthConnection,
  method: acp.AuthMethod,
  launch: AgentLaunch,
  { interactive = false, askUntil }: RunAuthOptions = {},
): Promise<void> {
  const type = authMethodType(method);
  if (type === "env_var") {
    // Nothing to run: the key is read from the environment the agent starts in.
    const names = authMethodVars(method).map((v) => v.name).join(", ");
    throw new Error(
      `"${method.name}" (${method.id}) is an API key: set ${names || "its variables"} ` +
        `in the agent's environment, then start it again.`,
    );
  }
  if (type === "terminal") {
    await runTerminalAuth(method, launch);
  } else {
    // An agent method whose description says to run a sign-in command first —
    // Cursor's, Copilot's and Kilo's do — signs nobody in by itself: run the
    // command here, then let the agent pick up what it saved.
    const command = cliLoginCommand(method.description);
    if (interactive && command) await runCliLogin(command, launch);
    // A `terminal` or `env_var` method must never reach `authenticate` — the
    // agent does not implement one for it.
    await authenticateAgent(connection, method, interactive, askUntil);
  }
  // Not "logged in" yet: only a session the agent then accepts says that.
  debug(`[auth] Sign-in with "${method.name}" (${method.id}) finished.`);
}

export interface LoginOptions {
  connection: AuthConnection;
  methods: readonly acp.AuthMethod[] | null | undefined;
  launch: AgentLaunch;
  /** Method id the user named explicitly (`--auth-method`, `--login <id>`). */
  preferredId?: string;
  /** Whether a human is present to answer a prompt and finish a terminal login. */
  interactive?: boolean;
  ask?: Asker;
}

/**
 * Logs in: picks a method — asking the user when one is there to ask — and
 * runs it. Returns the method used, or undefined when the agent advertises no
 * login at all.
 */
export async function login({
  connection,
  methods,
  launch,
  preferredId,
  interactive = false,
  ask,
}: LoginOptions): Promise<acp.AuthMethod | undefined> {
  if (!methods?.length) {
    console.error("[auth] The agent advertises no login methods.");
    return undefined;
  }

  let method = pickAuthMethod(methods, { preferredId, allowTerminal: interactive });
  if (preferredId && !method) {
    throw new Error(
      `Unknown authentication method "${preferredId}". Available:\n${describeAuthMethods(methods)}`,
    );
  }
  if (!preferredId && interactive) {
    method = await promptForAuthMethod(methods, ask);
  }
  if (!method) {
    throw new Error(
      `No usable authentication method. Available:\n${describeAuthMethods(methods)}\n` +
        `Terminal logins need an interactive terminal; re-run acp-gateway from one, ` +
        `or pass --auth-method <id>.`,
    );
  }

  await runAuthMethod(connection, method, launch, { interactive });
  return method;
}

/** Whether the agent said it implements `logout` during `initialize`. */
export function supportsLogout(
  agentCapabilities: acp.InitializeResponse["agentCapabilities"] | null | undefined,
): boolean {
  const auth = (agentCapabilities as { auth?: { logout?: unknown } } | null | undefined)?.auth;
  return auth?.logout !== undefined && auth?.logout !== null;
}

/** Ends the agent's authenticated state, if it implements logout. */
export async function logout(
  connection: AuthConnection,
  agentCapabilities: acp.InitializeResponse["agentCapabilities"] | null | undefined,
): Promise<boolean> {
  if (!supportsLogout(agentCapabilities)) {
    console.error("[auth] The agent does not support logout.");
    return false;
  }
  await connection.logout({});
  console.error("[auth] Logged out.");
  return true;
}
