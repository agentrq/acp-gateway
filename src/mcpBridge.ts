/**
 * mcpBridge.ts
 *
 * `acp-gateway --mcp-bridge`: one of .mcp.json's http or sse servers, offered
 * to the agent as a stdio server.
 *
 * stdio is the one MCP transport every ACP agent must support. An agent that
 * does not say it speaks http or sse may well ignore such a server outright
 * (cline does, and falls back to reading .mcp.json by hand), so the gateway
 * hands it this bridge instead: the agent starts it like any local server, and
 * it relays each JSON-RPC line to the remote server and each answer back.
 *
 * What the bridge needs comes in environment variables, never in its argv, so
 * a bearer token never shows up in `ps`:
 * - ACP_GATEWAY_BRIDGE_URL: the server's URL.
 * - ACP_GATEWAY_BRIDGE_TRANSPORT: `http` (streamable HTTP, the default) or `sse`.
 * - ACP_GATEWAY_BRIDGE_HEADERS: its headers, as a JSON object.
 * - ACP_GATEWAY_BRIDGE_TOKENS: the --mcp-login token file. A login saved there
 *   for this URL is read again for every request, so a token the gateway
 *   refreshes reaches a bridge that is already running.
 * - ACP_GATEWAY_BRIDGE_TOKEN_KEY: where in that file the login is, when that
 *   is not the URL (see `loginKey`).
 *
 * On streamable HTTP, a 404 for the session the bridge named means the server
 * no longer holds it (it restarted, or closed it). The bridge then starts a new
 * session with the agent's own initialize, once, and sends the message again:
 * the agent keeps its tools without ever seeing the 404.
 */

import { existsSync } from "node:fs";
import { createInterface } from "node:readline";
import { setTimeout as pause } from "node:timers/promises";
import type { Readable, Writable } from "node:stream";
import { readTokenStoreStrictly, type StoredMcpAuth } from "./mcpOAuth.js";

export const BRIDGE_FLAG = "--mcp-bridge";
export const BRIDGE_ENV = {
  url: "ACP_GATEWAY_BRIDGE_URL",
  transport: "ACP_GATEWAY_BRIDGE_TRANSPORT",
  headers: "ACP_GATEWAY_BRIDGE_HEADERS",
  tokens: "ACP_GATEWAY_BRIDGE_TOKENS",
  tokenKey: "ACP_GATEWAY_BRIDGE_TOKEN_KEY",
} as const;

export interface BridgeConfig {
  url: string;
  transport: "http" | "sse";
  headers: Record<string, string>;
  tokenStore?: string;
  /** The login's key in tokenStore; the URL when absent. */
  tokenKey?: string;
}

export interface BridgeDeps {
  fetch?: typeof fetch;
  input?: Readable;
  output?: Writable;
  log?: (line: string) => void;
}

type Json = Record<string, unknown>;

/** Waits before a stream is asked for again: at first, and at most. */
const SOON_MS = 1000;
const LATE_MS = 60_000;
/** The least wait before an answer is asked for again, whatever the server says. */
const LEAST_MS = 100;
/** How often in a row asking for an answer that broke off may fail. */
const TRIES = 5;
/** How long answers may take once the agent says no more: it may be gone. */
const LAST_ANSWERS_MS = 300_000;

/** How long an answer that broke off is asked for while nothing new comes: a tool may take long. */
const ANSWER_MS = 3_600_000;
/** How long the server's own stream may be away before nobody waits for an answer on it. */
const NOTHING_NEW_MS = 600_000;

/**
 * Whether a server that answers this may say something else a little later.
 * 409 means that it has not noticed yet that the stream before was cut.
 */
const passing = (status: number) => status >= 500 || [401, 408, 409, 429].includes(status);

/** What a stream said about going on with it. */
export interface SseProgress {
  /** The id of the last event, by which a server goes on from there. */
  last?: string;
  /** How long the server wants to be left alone first, in ms. */
  retry?: number;
}

/** The URL as it may be shown: what signs in may be in any other part of it. */
function shownUrl(raw: string): string {
  try {
    return new URL(raw).origin;
  } catch {
    return "the server";
  }
}

/** Whether a host name is this machine, as a server that runs here may call it. */
const isHere = (host: string) => /^(localhost|127\.\d+\.\d+\.\d+|0\.0\.0\.0|\[::1?\])$/.test(host);

/**
 * Where the sse transport takes messages, and whether what signs in may go
 * there too. `served` is where the stream came from, which a redirect may have
 * led to. The configured server decides where its messages go; one of another
 * name that it only redirected to does not. Nothing goes in the clear to a
 * server that is reached by https, which one behind a proxy may not know.
 */
export function endpointOf(configured: string, served: string, named: string): { url: string; trusted: boolean } {
  const own = new URL(configured);
  const bare = (url: URL) => url.hostname.replace(/^www\./, "");
  const isOwn = (url: URL) =>
    bare(url) === bare(own) ||
    url.hostname.endsWith(`.${bare(own)}`) ||
    (isHere(url.hostname) && isHere(own.hostname));
  const led = new URL(served);
  const from = isOwn(led) ? led : own;
  const at = new URL(named, from);
  if (isHere(own.hostname) && isHere(at.hostname)) return { url: at.href, trusted: true };
  const safe = [from, own].find((url) => url.protocol === "https:" && bare(url) === bare(at));
  if (safe && at.protocol !== "https:") {
    at.protocol = "https:";
    at.port = safe.port;
  }
  const clear = own.protocol === "https:" && at.protocol !== "https:";
  return { url: at.href, trusted: !clear && (isOwn(at) || isOwn(led)) };
}

/** The bridge's settings from its environment; a reason when they are unusable. */
export function bridgeConfigFromEnv(env: Record<string, string | undefined> = process.env): BridgeConfig | string {
  const url = env[BRIDGE_ENV.url];
  if (!url) return `${BRIDGE_ENV.url} is not set: the MCP bridge is started by acp-gateway, not by hand.`;
  const transport = env[BRIDGE_ENV.transport] === "sse" ? "sse" : "http";
  let headers: Record<string, string> = {};
  const raw = env[BRIDGE_ENV.headers];
  if (raw) {
    try {
      const parsed = JSON.parse(raw);
      if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error("not an object");
      headers = Object.fromEntries(Object.entries(parsed).map(([k, v]) => [k, String(v)]));
    } catch {
      return `${BRIDGE_ENV.headers} is not a JSON object of headers.`;
    }
  }
  return {
    url,
    transport,
    headers,
    tokenStore: env[BRIDGE_ENV.tokens] || undefined,
    tokenKey: env[BRIDGE_ENV.tokenKey] || undefined,
  };
}

/**
 * Every JSON-RPC message in an SSE body, in order, until the body ends or
 * onMessage returns true; `endpoint` events are handed to onEndpoint.
 */
export async function readSse(
  body: ReadableStream<Uint8Array>,
  onMessage: (msg: string) => unknown,
  onEndpoint: (path: string) => void = () => {},
  progress: SseProgress = {},
): Promise<void> {
  const decoder = new TextDecoder();
  let buffer = "";
  let event = "message";
  let data: string[] = [];
  let id: string | undefined;
  let enough = false;
  const dispatch = () => {
    // Only now: an event that breaks off has to come again.
    if (id !== undefined) progress.last = id || undefined;
    id = undefined;
    if (data.length) {
      const text = data.join("\n");
      if (event === "endpoint") onEndpoint(text);
      else if (onMessage(text) === true) enough = true;
    }
    event = "message";
    data = [];
  };
  const feed = (line: string) => {
    if (line === "") return dispatch();
    if (line.startsWith(":")) return;
    const colon = line.indexOf(":");
    const field = colon === -1 ? line : line.slice(0, colon);
    const value = colon === -1 ? "" : line.slice(colon + 1).replace(/^ /, "");
    if (field === "event") event = value;
    else if (field === "data") data.push(value);
    else if (field === "id") id = value;
    else if (field === "retry" && /^\d+$/.test(value)) progress.retry = Number(value);
  };
  for await (const chunk of body as unknown as AsyncIterable<Uint8Array>) {
    buffer += decoder.decode(chunk, { stream: true });
    let nl: number;
    while ((nl = buffer.search(/\r?\n/)) !== -1) {
      const line = buffer.slice(0, nl);
      buffer = buffer.slice(buffer[nl] === "\r" ? nl + 2 : nl + 1);
      feed(line);
    }
    if (enough) return;
  }
  // An id may be cut short and still look like one: then the event has to come again.
  if (!buffer.startsWith("id")) feed(buffer || ":");
  else if (progress.last !== undefined) return;
  // This event had no end, so it may not be whole. If not, it has to come again.
  if (linesOf(data.join("\n")).length) dispatch();
}

/** One message per line, as stdio carries them: a JSON array is split up. */
function linesOf(text: string): string[] {
  const trimmed = text.trim();
  if (!trimmed) return [];
  try {
    const parsed = JSON.parse(trimmed);
    if (Array.isArray(parsed)) return parsed.map((m) => JSON.stringify(m));
    return [JSON.stringify(parsed)];
  } catch {
    return [];
  }
}

/** Relays stdin to the remote server and its answers to stdout until stdin ends. */
export async function runBridge(cfg: BridgeConfig, deps: BridgeDeps = {}): Promise<void> {
  const {
    fetch: fetchImpl = fetch,
    input = process.stdin,
    output = process.stdout,
    log = (line: string) => console.error(line),
  } = deps;
  // Whether what signs in may go where messages go.
  let trusted = true;
  const write = (line: string) => {
    output.write(line + "\n");
  };
  const headers = (extra: Record<string, string>): Record<string, string> => {
    if (!trusted) return extra;
    const own = new Set(Object.keys(extra).map((name) => name.toLowerCase()));
    const given = Object.entries(cfg.headers).filter(([name]) => !own.has(name.toLowerCase()));
    const out: Record<string, string> = { ...Object.fromEntries(given), ...extra };
    if (cfg.tokenStore) {
      try {
        const stored = readTokenStoreStrictly(cfg.tokenStore)[cfg.tokenKey ?? cfg.url] as Partial<StoredMcpAuth> | undefined;
        if (!stored?.accessToken) {
          // Someone signed out, unless the agent keeps the bridge from the file.
          if (existsSync(cfg.tokenStore)) delete out.Authorization;
        }
        // One that ran out may only be there because the gateway could not save
        // the next one, which it then gave the bridge itself.
        else if (!out.Authorization || !(stored.expiresAt! <= Date.now())) out.Authorization = `Bearer ${stored.accessToken}`;
      } catch {
        // It is there again in a moment.
      }
    }
    return out;
  };
  const shown = shownUrl(cfg.url);
  /** Why something failed. fetch puts the URL in some of its errors. */
  const why = (err: unknown) =>
    (err as Error).message.replaceAll(cfg.url, shown).replace(/\b[a-z]+:\/\/\S+/gi, shown);
  /** The ids a message, or a batch of them, is to be answered by. */
  const asked = (msg: Json | Json[]): unknown[] =>
    [msg].flat().filter((m) => m?.id != null && m.method !== undefined).map((m) => m.id);
  const failed = (ids: unknown[], reason: string) => {
    log(`[mcp-bridge] ${reason}`);
    for (const id of ids) write(JSON.stringify({ jsonrpc: "2.0", id, error: { code: -32603, message: reason } }));
  };

  let sessionId: string | undefined;
  let protocolVersion: string | undefined;
  const pending: Promise<void>[] = [];
  const streams = new AbortController();
  // Requests whose answer has not come yet, on whichever stream it comes.
  const awaiting = new Map<unknown, Promise<void>>();
  const answered = new Map<unknown, (failure?: string) => void>();
  /** Ends the wait for an answer; false when nobody waits for it any more. */
  const settle = (id: unknown, failure?: string) => {
    const done = answered.get(id);
    answered.delete(id);
    done?.(failure);
    return done !== undefined;
  };
  // Requests the server took without an answer: it may come on the listener.
  // With when that was.
  const later = new Map<unknown, number>();
  let listening = false;
  /** Gives up on those that have waited since `before`, or on all. */
  const nothingComes = (before = Infinity) => {
    for (const [id, since] of later) {
      if (since < before) settle(id, `${shown} closed its event stream before it answered`);
    }
  };
  const fromStream = (text: string) => {
    for (const line of linesOf(text)) {
      write(line);
      const said = JSON.parse(line) as Json;
      if (said.method === undefined) settle(said.id);
    }
  };
  let streamOver = false;
  const streamEnded = () => {
    streamOver = true;
    for (const id of [...answered.keys()]) settle(id, `${shown} closed its event stream before it answered`);
  };

  // The legacy sse transport: a GET stream that names where to POST, and
  // carries every answer.
  let postUrl: string | undefined = cfg.transport === "http" ? cfg.url : undefined;
  let endpointReady: Promise<void> = Promise.resolve();
  if (cfg.transport === "sse") {
    endpointReady = new Promise<void>((resolve, reject) => {
      fetchImpl(cfg.url, { headers: headers({ Accept: "text/event-stream" }), signal: streams.signal })
        .then((res) => {
          if (!res.ok || !res.body) throw new Error(`the server answered ${res.status}`);
          return readSse(res.body, fromStream, (path) => {
            ({ url: postUrl, trusted } = endpointOf(cfg.url, res.url || cfg.url, path));
            if (!trusted) log("[mcp-bridge] The server takes messages at another host: they go there without what signs in.");
            resolve();
          });
        })
        .then(() => reject(new Error("the server closed its event stream before naming an endpoint")))
        .catch((err) => reject(err))
        .finally(streamEnded);
    });
    endpointReady.catch(() => {});
  }

  // Server-initiated messages on streamable HTTP: one GET stream, opened once
  // the session exists. A server that offers none answers 405, which is fine.
  let listener: AbortController | undefined;
  // What is between the bridge and the server may end a quiet stream, so it is
  // opened again, from where it was.
  const openListener = () => {
    listener?.abort();
    const mine = (listener = new AbortController());
    const signal = AbortSignal.any([streams.signal, mine.signal]);
    listening = true;
    void listen(signal).then(
      () => {
        // Another may have taken its place by now.
        if (listener !== mine) return;
        listening = false;
        listener = undefined;
        nothingComes();
      },
      () => {},
    );
  };
  const listen = async (signal: AbortSignal) => {
    const progress: SseProgress = {};
    let heard = Date.now();
    for (let wait = SOON_MS; ; wait = Math.min(wait * 2, LATE_MS)) {
      const since = Date.now();
      try {
        const res = await fetchImpl(cfg.url, { headers: headers(sessionHeaders(resuming(progress))), signal });
        if (res.ok && res.body && isSse(res)) {
          heard = Infinity;
          await readSse(res.body, fromStream, undefined, progress);
        } else {
          await res.body?.cancel();
          if (!passing(res.status)) return;
        }
      } catch {
        // Broken off; the next try tells whether the server is there.
      }
      heard = Math.min(heard, Date.now());
      if (Date.now() - heard > NOTHING_NEW_MS) nothingComes(Date.now() - NOTHING_NEW_MS);
      if (Date.now() - since > LATE_MS / 2) wait = SOON_MS;
      await pause(Math.min(Math.max(wait, progress.retry ?? 0), LATE_MS), undefined, { signal });
    }
  };
  const isSse = (res: Response) => (res.headers.get("content-type") || "").includes("text/event-stream");
  const resuming = (progress: SseProgress): Record<string, string> => ({
    Accept: "text/event-stream",
    ...(progress.last !== undefined ? { "Last-Event-ID": progress.last } : {}),
  });
  const sessionHeaders = (base: Record<string, string>) => {
    const out = { ...base };
    if (sessionId) out["Mcp-Session-Id"] = sessionId;
    if (protocolVersion) out["MCP-Protocol-Version"] = protocolVersion;
    return out;
  };

  /**
   * POSTs a line in the session, or in `session` when given: a new session's
   * handshake names none ("") or the one it is setting up.
   */
  const post = (line: string, session?: { id: string; version?: string }) => {
    const base: Record<string, string> = { "Content-Type": "application/json", Accept: "application/json, text/event-stream" };
    if (!session) return fetchImpl(postUrl!, { method: "POST", headers: headers(sessionHeaders(base)), body: line });
    if (session.id) base["Mcp-Session-Id"] = session.id;
    if (session.version) base["MCP-Protocol-Version"] = session.version;
    return fetchImpl(postUrl!, { method: "POST", headers: headers(base), body: line });
  };

  // What a new session needs: the agent's handshake, kept as it sent it.
  let initLine: string | undefined;
  let initializedLine: string | undefined;
  let recovering: { stale: string; done: Promise<boolean> } | undefined;
  /** A new session in place of `stale`, the one the server answered 404 for; false when none could be had. */
  const recover = (stale: string): Promise<boolean> => {
    if (recovering?.stale === stale) return recovering.done;
    // A late 404 for a session already replaced: the message never ran, so it
    // goes again on the session there is now, which is left alone.
    if (sessionId !== stale) return Promise.resolve(true);
    recovering = { stale, done: reinitialize() };
    return recovering.done;
  };
  // The old session stays named until the new one has had the agent's whole
  // handshake, so a message sent meanwhile meets the same 404 and waits for
  // this one, and never reaches a session not yet initialized. When none can be
  // had, the next message's 404 tries again: the server may only have been down.
  const reinitialize = async (): Promise<boolean> => {
    log("[mcp-bridge] The server no longer holds the session: starting a new one.");
    let made: { id: string; version?: string } | undefined;
    const giveUp = (reason: string) => {
      log(`[mcp-bridge] Could not start a new session: ${reason}`);
      recovering = undefined;
      // A session the server made but the bridge will not use is closed, not left behind.
      if (made) {
        void fetchImpl(cfg.url, { method: "DELETE", headers: headers({ "Mcp-Session-Id": made.id }) }).catch(() => {});
      }
      return false;
    };
    try {
      const res = await post(initLine!, { id: "" });
      const sid = res.headers.get("mcp-session-id");
      if (!res.ok || !sid) {
        await res.body?.cancel();
        return giveUp(`${shown} answered HTTP ${res.status}.`);
      }
      const session: { id: string; version?: string } = (made = { id: sid });
      const read = (text: string) => {
        for (const l of linesOf(text)) {
          const v = (JSON.parse(l) as Json).result as Json | undefined;
          if (typeof v?.protocolVersion === "string") session.version = v.protocolVersion;
        }
        return session.version !== undefined;
      };
      if (isSse(res) && res.body) await readSse(res.body, read);
      else read(await res.text());
      if (initializedLine) {
        const done = await post(initializedLine, made);
        await done.text();
        if (!done.ok) return giveUp(`${shown} answered HTTP ${done.status} to initialized.`);
      }
      sessionId = made.id;
      if (made.version) protocolVersion = made.version;
      // The new session knows nothing of them.
      nothingComes();
      openListener();
      return true;
    } catch (err) {
      return giveUp(why(err));
    }
  };

  const relay = async (line: string) => {
    let msg: Json;
    try {
      msg = JSON.parse(line) ?? {};
    } catch {
      return log("[mcp-bridge] Dropped a line that is not JSON.");
    }
    const ids = asked(msg);
    // The agent no longer wants that answer, nor to hear that there is none.
    if (msg.method === "notifications/cancelled") settle((msg.params as Json | undefined)?.requestId);
    try {
      if (cfg.transport === "sse") await endpointReady;
    } catch (err) {
      return failed(ids, `Could not reach ${shown}: ${why(err)}`);
    }
    if (streamOver) return failed(ids, `Could not reach ${shown}: the server closed its event stream`);
    const waiting = new Set(ids);
    for (const id of ids) {
      awaiting.set(
        id,
        new Promise<void>((done) =>
          answered.set(id, (failure) => {
            waiting.delete(id);
            later.delete(id);
            if (failure) failed([id], failure);
            done();
          }),
        ),
      );
    }
    // A stream may have answered already, or its end did.
    const refused = (reason: string) => {
      if (msg.method === "notifications/initialized" && !listener) {
        listening = false;
        nothingComes();
      }
      const rest = [...waiting].filter((id) => settle(id));
      if (rest.length || !ids.length) failed(rest, reason);
    };
    if (cfg.transport === "http" && msg.method === "initialize") initLine = line;
    if (cfg.transport === "http" && msg.method === "notifications/initialized") {
      initializedLine = line;
      // From here on an answer may come there, also before this one's own does.
      listening = true;
    }
    let res: Response;
    let named: string | undefined;
    try {
      named = sessionId;
      res = await post(line);
      if (res.status === 404 && named && initLine && msg.method !== "initialize" && (await recover(named))) {
        await res.body?.cancel();
        // The new session's handshake already carried the agent's initialized.
        if (msg.method === "notifications/initialized") return;
        named = sessionId;
        res = await post(line);
      }
    } catch (err) {
      return refused(`Could not reach ${shown}: ${why(err)}`);
    }
    // A session is taken from an answer to initialize, or to a message that
    // named none: a late answer from a session already replaced must not bring
    // it back.
    const sid = res.headers.get("mcp-session-id");
    if (sid && (!named || msg.method === "initialize")) sessionId = sid;
    if (!res.ok) {
      const text = await res.text().catch(() => "");
      // An error that does not say which call it answers (many servers write
      // `"id":null`) would leave the agent waiting for ever.
      for (const l of linesOf(text)) {
        const { id } = JSON.parse(l) as Json;
        if (waiting.has(id) && settle(id)) write(l);
      }
      return refused(`${shown} answered HTTP ${res.status}${text ? `: ${text.slice(0, 200)}` : ""}`);
    }
    // On the sse transport every answer comes on the event stream.
    if (cfg.transport === "sse") return;
    if (msg.method === "notifications/initialized") openListener();
    const onAnswer = (text: string) => {
      for (const l of linesOf(text)) {
        const parsed = JSON.parse(l) as Json;
        const result = parsed.result as Json | undefined;
        if (msg.method === "initialize" && parsed.id === msg.id && typeof result?.protocolVersion === "string") {
          protocolVersion = result.protocolVersion;
        }
        if (parsed.method === undefined) settle(parsed.id);
        write(l);
      }
      // A server may leave the stream open when it has answered.
      return ids.length > 0 && waiting.size === 0;
    };
    // Whatever becomes of the answer, the agent gets one and the bridge goes on.
    const progress: SseProgress = {};
    let broke = "";
    const read = async (from: Response) => {
      broke = "";
      try {
        if (isSse(from) && from.body) await readSse(from.body, onAnswer, undefined, progress);
        else onAnswer(await from.text());
      } catch (err) {
        broke = `: ${why(err)}`;
      }
    };
    await read(res);
    if (res.status === 202 && listening) {
      for (const id of waiting) later.set(id, Date.now());
      return;
    }
    // A server may end a stream on purpose, and have the answer asked for.
    // A slow answer is no failure, but one that is lost must not be waited for for ever.
    let since = Date.now();
    for (let tries = TRIES; waiting.size && progress.last !== undefined && tries > 0; ) {
      if (Date.now() - since > ANSWER_MS) break;
      const { last } = progress;
      await pause(Math.min(Math.max(progress.retry ?? SOON_MS, LEAST_MS), LATE_MS));
      tries--;
      try {
        const more = await fetchImpl(cfg.url, { headers: headers(sessionHeaders(resuming(progress))) });
        if (more.ok && isSse(more)) {
          await read(more);
          if (!broke || progress.last !== last) tries = TRIES;
          if (progress.last !== last) since = Date.now();
        } else {
          await more.body?.cancel();
          if (!passing(more.status)) break;
        }
      } catch (err) {
        broke = `: ${why(err)}`;
      }
    }
    if (waiting.size) refused(`${shown} broke off its answer${broke}`);
  };

  // Messages go out as they come, except that nothing overtakes initialize:
  // its answer names the session every later message must carry.
  let initialized: Promise<void> = Promise.resolve();
  const lines = createInterface({ input, crlfDelay: Infinity });
  for await (const line of lines) {
    if (!line.trim()) continue;
    const sent = initialized.then(() => relay(line));
    if (/"method"\s*:\s*"initialize"/.test(line)) initialized = sent;
    pending.push(sent);
  }
  const answers = Promise.all(pending).then(() => Promise.all(awaiting.values()));
  const late = new AbortController();
  await Promise.race([answers, pause(LAST_ANSWERS_MS, undefined, { signal: late.signal }).catch(() => {})]);
  late.abort();
  streams.abort();
  if (sessionId && cfg.transport === "http") {
    await fetchImpl(cfg.url, { method: "DELETE", headers: headers(sessionHeaders({})) }).catch(() => {});
  }
}

/** The `--mcp-bridge` entry: runs the bridge, or says why it cannot and exits 1. */
export async function bridgeMain(
  env: Record<string, string | undefined> = process.env,
  run: typeof runBridge = runBridge,
  exit: (code: number) => void = process.exit.bind(process),
): Promise<void> {
  const cfg = bridgeConfigFromEnv(env);
  if (typeof cfg === "string") {
    console.error(`[mcp-bridge] ${cfg}`);
    return exit(1);
  }
  await run(cfg);
  exit(0);
}
