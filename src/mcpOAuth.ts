/**
 * mcpOAuth.ts
 *
 * Signs the gateway in to MCP servers that want an OAuth login, and hands the
 * agent the token.
 *
 * ACP gives a client nothing but fixed headers (http, sse) or env vars (stdio)
 * to pass along with each MCP server: an agent handed a server that wants a
 * login has no way to ask anyone for one. So the gateway does the login itself
 * — `--mcp-login <name>`, once, following the MCP authorization spec — keeps
 * the tokens on this machine, and adds `Authorization: Bearer` to the server's
 * headers in every session it opens.
 *
 * Tokens only ever go to the MCP server, as that header, and to its own
 * authorization server's token endpoint. They are never printed, and never
 * sent to AgentRQ.
 *
 * See https://modelcontextprotocol.io/specification/2025-06-18/basic/authorization
 */

import { createServer } from "node:http";
import type { AddressInfo } from "node:net";
import { createHash, randomBytes, randomInt } from "node:crypto";
import { lstatSync, mkdirSync, readFileSync, renameSync, unlinkSync, writeFileSync } from "node:fs";
import { homedir } from "node:os";
import path from "node:path";
import type { McpServerConfig } from "./config.js";
import { askOnTerminalUntil, redirectToDeliver, type AbortableAsker } from "./auth.js";
import { hidingAddress } from "./address.js";
import { debug } from "./log.js";
import { pkg } from "./version.js";

/** What is kept for one MCP server, under its `loginKey`. */
export interface StoredMcpAuth {
  clientId: string;
  clientSecret?: string;
  /** How the client registered to authenticate at the token endpoint. */
  authMethod?: string;
  tokenEndpoint: string;
  /** The RFC 8707 resource the tokens were issued for. */
  resource?: string;
  accessToken: string;
  refreshToken?: string;
  /** When the access token expires, in ms since the epoch; unknown when absent. */
  expiresAt?: number;
}

export type TokenStore = Record<string, StoredMcpAuth>;

/** Where the endpoints of an MCP server's authorization server are. */
export interface OAuthServerInfo {
  authorizationEndpoint: string;
  tokenEndpoint: string;
  registrationEndpoint?: string;
  resource?: string;
  scope?: string;
}

export interface OAuthClient {
  clientId: string;
  clientSecret?: string;
  authMethod?: string;
}

/** A token is refreshed this long before it runs out. */
const REFRESH_MARGIN_MS = 60_000;
/**
 * How often a login is looked at while the gateway runs. Waiting in steps
 * notices that the machine slept and that another gateway was faster, and never
 * asks for a longer wait than a timer can take (24.8 days), which would fire at
 * once.
 */
const REFRESH_LOOK_MS = 60_000;
/** How long a new token is left alone, however soon it runs out. */
const REFRESH_SETTLED_MS = 15_000;
/** How long until a token endpoint that did not answer is asked again; doubles each time. */
const REFRESH_RETRY_MS = 2_000;
const REFRESH_RETRY_MAX_MS = 5 * 60_000;
/** How long a token endpoint may take to answer a refresh. */
const REFRESH_TIMEOUT_MS = 30_000;
/** One gateway at a time refreshes a login: for as long as that may take. */
const REFRESH_LOCK: TokenStoreLockOptions = { timeoutMs: 65_000, staleMs: 60_000, retryMs: 50 };
/** How long a login waits for the browser. */
const LOGIN_TIMEOUT_MS = 5 * 60_000;
const PROBE_TIMEOUT_MS = 10_000;
const CALLBACK_PATH = "/callback";
/** How long before an abandoned token-store lock file is taken over. */
const LOCK_STALE_MS = 10_000;
/** How long to wait for another process's lock before failing. */
const LOCK_TIMEOUT_MS = 5_000;
/** Base pause between lock attempts (jittered to avoid lockstep retries). */
const LOCK_RETRY_MS = 10;

const defaultPrint = (line: string) => console.error(line);

/**
 * The tokens file: next to the user's other configuration rather than in a
 * cache, since losing it means signing in again.
 */
export function tokenStorePath(
  env: Record<string, string | undefined> = process.env,
  platform: string = process.platform,
): string {
  const base =
    platform === "win32"
      ? env.APPDATA || path.join(homedir(), "AppData", "Roaming")
      : env.XDG_CONFIG_HOME || path.join(homedir(), ".config");
  return path.join(base, "acp-gateway", "mcp-oauth.json");
}

/**
 * The saved logins; none when the file is missing. Throws when it is there but
 * cannot be read, as while someone edits it: nobody signed out then.
 */
export function readTokenStoreStrictly(file: string): TokenStore {
  let text: string;
  try {
    text = readFileSync(file, "utf-8");
  } catch (err) {
    if ((err as NodeJS.ErrnoException).code === "ENOENT") return {};
    throw err;
  }
  // Without the text: what JSON.parse says of a mistake quotes it, tokens and all.
  let parsed: unknown;
  try {
    parsed = JSON.parse(text);
  } catch {
    parsed = undefined;
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) throw new Error(`Could not read ${file}: it is not a JSON object`);
  return parsed as TokenStore;
}

/** The saved logins; none when the file is missing or unreadable. */
export function readTokenStore(file: string): TokenStore {
  try {
    return readTokenStoreStrictly(file);
  } catch {
    return {};
  }
}

/** Saves the logins where only this user can read them. */
export function writeTokenStore(file: string, store: TokenStore): void {
  mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 });
  // Written whole and renamed into place, so a crash never leaves half a file,
  // and created 0600 so the tokens are never readable by anyone else.
  const tmp = `${file}.${process.pid}.${randomBytes(6).toString("hex")}.tmp`;
  try {
    writeFileSync(tmp, JSON.stringify(store, null, 2), { mode: 0o600, flag: "wx" });
    renameSync(tmp, file);
  } catch (err) {
    unlinkQuietly(tmp);
    throw err;
  }
}

export interface TokenStoreLockOptions {
  /** Give up after waiting this long for a held lock (ms). */
  timeoutMs?: number;
  /** Treat a lock older than this as abandoned even if its pid still exists (ms). */
  staleMs?: number;
  /** Base wait between retries while the lock is held (ms). */
  retryMs?: number;
  now?: () => number;
  isPidAlive?: (pid: number) => boolean;
}

const errorCode = (err: unknown): string | undefined => (err as NodeJS.ErrnoException | null)?.code;

const sleep = (ms: number) => new Promise<void>((resolve) => setTimeout(resolve, ms));

function unlinkQuietly(file: string): boolean {
  try {
    unlinkSync(file);
    return true;
  } catch {
    return false;
  }
}

/** Path of the exclusive lock file guarding a token store file. */
export function tokenStoreLockPath(file: string): string {
  return `${file}.lock`;
}

/** Whether a process id still exists on this machine. */
export function isPidAlive(pid: number): boolean {
  if (!Number.isInteger(pid) || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return errorCode(err) === "EPERM";
  }
}

type StaleLock = { owner?: string };

function inspectStaleLock(
  lockPath: string,
  nowMs: number,
  staleMs: number,
  alive: (pid: number) => boolean,
): StaleLock | undefined {
  try {
    try {
      const parsed = JSON.parse(readFileSync(lockPath, "utf-8"));
      if (parsed && typeof parsed === "object" && typeof parsed.pid === "number" && typeof parsed.timestamp === "number") {
        if (nowMs - parsed.timestamp >= staleMs || !alive(parsed.pid)) {
          return { owner: typeof parsed.owner === "string" ? parsed.owner : undefined };
        }
        return undefined;
      }
    } catch {
      // Partially written, corrupted, or dangling symlink: fall through to
      // lstat mtime so we never steal a lock whose creator just opened it.
    }
    return nowMs - lstatSync(lockPath).mtimeMs >= staleMs ? {} : undefined;
  } catch {
    return undefined;
  }
}

const heldLocks = new Map<string, string>();

function releaseLockFile(lockPath: string, owner: string): boolean {
  try {
    const parsed = JSON.parse(readFileSync(lockPath, "utf-8"));
    if (parsed?.owner !== owner) return false;
  } catch {
    return false;
  }
  return unlinkQuietly(lockPath);
}

function unlinkStaleLock(lockPath: string, stale: StaleLock): boolean {
  return stale.owner !== undefined ? releaseLockFile(lockPath, stale.owner) : unlinkQuietly(lockPath);
}

function releaseAllHeldLocks(): void {
  for (const [lockPath, owner] of heldLocks) {
    releaseLockFile(lockPath, owner);
  }
  heldLocks.clear();
  process.off("exit", releaseAllHeldLocks);
}

function trackHeldLock(lockPath: string, owner: string): void {
  if (heldLocks.size === 0) process.on("exit", releaseAllHeldLocks);
  heldLocks.set(lockPath, owner);
}

function releaseHeldLock(lockPath: string, owner: string): void {
  if (heldLocks.get(lockPath) === owner) {
    heldLocks.delete(lockPath);
    if (heldLocks.size === 0) process.off("exit", releaseAllHeldLocks);
  }
  releaseLockFile(lockPath, owner);
}

/**
 * Serializes stale-lock removal behind a short-lived `.reclaim` file and checks
 * the observed owner before unlinking so two processes recovering an abandoned
 * lock cannot delete a newly acquired live lock.
 */
function tryReclaimStaleLock(
  lockPath: string,
  now: () => number,
  staleMs: number,
  alive: (pid: number) => boolean,
): boolean {
  const reclaimPath = `${lockPath}.reclaim`;
  const owner = randomBytes(16).toString("hex");
  try {
    writeFileSync(reclaimPath, JSON.stringify({ pid: process.pid, timestamp: now(), owner }), {
      flag: "wx",
      mode: 0o600,
    });
  } catch (err) {
    if (errorCode(err) !== "EEXIST") throw err;
    const staleReclaim = inspectStaleLock(reclaimPath, now(), staleMs, alive);
    if (staleReclaim) unlinkStaleLock(reclaimPath, staleReclaim);
    return false;
  }
  try {
    const stale = inspectStaleLock(lockPath, now(), staleMs, alive);
    return stale !== undefined && unlinkStaleLock(lockPath, stale);
  } finally {
    releaseLockFile(reclaimPath, owner);
  }
}

/**
 * Runs `fn` while holding a cross-process exclusive lock file for `file`.
 *
 * Recovers locks left behind by dead processes or past `staleMs`, bounds the
 * wait to `timeoutMs`, and releases the lock on return, error, or process exit.
 * Callbacks should stay short relative to `staleMs` (token-store updates are
 * synchronous local I/O).
 */
export async function withTokenStoreLock<T>(
  file: string,
  fn: () => T | Promise<T>,
  opts: TokenStoreLockOptions = {},
): Promise<T> {
  const {
    timeoutMs = LOCK_TIMEOUT_MS,
    staleMs = LOCK_STALE_MS,
    retryMs = LOCK_RETRY_MS,
    now = Date.now,
    isPidAlive: alive = isPidAlive,
  } = opts;
  const lockPath = path.resolve(tokenStoreLockPath(file));
  const owner = randomBytes(16).toString("hex");
  const deadline = now() + timeoutMs;

  mkdirSync(path.dirname(lockPath), { recursive: true, mode: 0o700 });

  let reclaimed = false;
  for (;;) {
    try {
      writeFileSync(lockPath, JSON.stringify({ pid: process.pid, timestamp: now(), owner }), {
        flag: "wx",
        mode: 0o600,
      });
      break;
    } catch (err) {
      if (errorCode(err) !== "EEXIST") throw err;
    }

    if (inspectStaleLock(lockPath, now(), staleMs, alive) && tryReclaimStaleLock(lockPath, now, staleMs, alive)) {
      if (!reclaimed) {
        reclaimed = true;
        continue;
      }
    }

    const remaining = deadline - now();
    if (remaining <= 0) {
      throw new Error(`Could not lock the MCP token store (${file}) within ${timeoutMs} ms.`);
    }
    const base = Math.max(1, retryMs);
    await sleep(Math.min(remaining, base + randomInt(base)));
  }

  trackHeldLock(lockPath, owner);
  try {
    return await fn();
  } finally {
    releaseHeldLock(lockPath, owner);
  }
}

/**
 * Whether the URL is AgentRQ's one MCP URL for every workspace, where the
 * token, not the URL, says which workspace a login is for.
 */
export function isSharedWorkspaceUrl(url: string): boolean {
  try {
    return new URL(url).pathname.replace(/\/+$/, "") === "/mcp/workspace";
  } catch {
    return false;
  }
}

/**
 * Where a server's login is kept: its URL, except at AgentRQ's shared
 * workspace URL, where the URL alone would let one workspace's sign-in replace
 * another's, and is joined by the .mcp.json file and entry it was made for.
 */
export function loginKey(server: McpServerConfig): string {
  const url = server.url!;
  return isSharedWorkspaceUrl(url) ? JSON.stringify([url, server.source ?? "", server.name]) : url;
}

/**
 * The login saved for a server. At the shared workspace URL, one an older
 * gateway saved under the URL alone is never used: it is for whichever
 * workspace signed in last, and nothing says which. It is left in the file,
 * where an older gateway still finds it.
 */
export function storedLogin(store: TokenStore, server: McpServerConfig): StoredMcpAuth | undefined {
  return store[loginKey(server)];
}

/**
 * Saves a login. With `instead`, only in place of the login with that access
 * token: whoever signed in or out meanwhile is not overruled. Says whether it did.
 */
async function saveStored(
  file: string,
  server: McpServerConfig,
  entry: StoredMcpAuth,
  lock?: TokenStoreLockOptions,
  instead?: string,
): Promise<boolean> {
  return withTokenStoreLock(
    file,
    () => {
      // What others saved is not lost to a file with a mistake in it.
      const store = readTokenStoreStrictly(file);
      if (instead !== undefined && storedLogin(store, server)?.accessToken !== instead) return false;
      store[loginKey(server)] = entry;
      writeTokenStore(file, store);
      return true;
    },
    lock,
  );
}

/** The parameters of a `WWW-Authenticate` challenge. */
export function parseWwwAuthenticate(header: string | null): Record<string, string> {
  const params: Record<string, string> = {};
  for (const m of (header ?? "").matchAll(/([A-Za-z_][\w-]*)\s*=\s*(?:"((?:[^"\\]|\\.)*)"|([^\s,"]+))/g)) {
    params[m[1]] = m[2] !== undefined ? m[2].replace(/\\(.)/g, "$1") : m[3];
  }
  return params;
}

export function createPkce(): { verifier: string; challenge: string } {
  const verifier = randomBytes(32).toString("base64url");
  return { verifier, challenge: createHash("sha256").update(verifier).digest("base64url") };
}

export type ProbeResult =
  | { needsLogin: false }
  | { needsLogin: true; resourceMetadata?: string; scope?: string };

/**
 * Asks an MCP server whether it lets the gateway in as configured.
 *
 * Only a 401 counts as wanting a login: anything else — a 200, a 405 from a
 * server that wants a different method, a 500 — is a server the agent may as
 * well be handed as it is.
 */
export async function probeMcpServer(
  server: McpServerConfig,
  fetchImpl: typeof fetch = fetch,
  timeoutMs: number = PROBE_TIMEOUT_MS,
): Promise<ProbeResult> {
  const ctl = new AbortController();
  const timer = setTimeout(() => ctl.abort(), timeoutMs);
  const init: RequestInit =
    server.type === "sse"
      ? { method: "GET", headers: { ...server.headers, accept: "text/event-stream" } }
      : {
          method: "POST",
          headers: {
            ...server.headers,
            "content-type": "application/json",
            accept: "application/json, text/event-stream",
          },
          body: JSON.stringify({
            jsonrpc: "2.0",
            id: 0,
            method: "initialize",
            params: {
              protocolVersion: "2025-06-18",
              capabilities: {},
              clientInfo: { name: "acp-gateway", version: pkg.version },
            },
          }),
        };
  try {
    const res = await fetchImpl(server.url!, { ...init, signal: ctl.signal });
    if (res.status !== 401) return { needsLogin: false };
    const challenge = parseWwwAuthenticate(res.headers.get("www-authenticate"));
    return { needsLogin: true, resourceMetadata: challenge.resource_metadata, scope: challenge.scope };
  } catch (err) {
    throw hidingAddress(err, server.url!);
  } finally {
    clearTimeout(timer);
    // An SSE stream stays open otherwise.
    ctl.abort();
  }
}

type Json = Record<string, unknown>;

async function readJson(res: Response): Promise<Json> {
  try {
    const body = await res.json();
    return body && typeof body === "object" ? (body as Json) : {};
  } catch {
    return {};
  }
}

async function getJson(url: string, fetchImpl: typeof fetch): Promise<Json | undefined> {
  try {
    const res = await fetchImpl(url, { headers: { accept: "application/json" } });
    return res.ok ? await readJson(res) : undefined;
  } catch {
    return undefined;
  }
}

const str = (v: unknown): string | undefined => (typeof v === "string" ? v : undefined);

/** Where RFC 8414 / OIDC put an authorization server's metadata, path-aware. */
function metadataUrls(issuer: URL): string[] {
  const p = issuer.pathname.replace(/\/+$/, "");
  const o = issuer.origin;
  return p
    ? [
        `${o}/.well-known/oauth-authorization-server${p}`,
        `${o}/.well-known/openid-configuration${p}`,
        `${o}${p}/.well-known/openid-configuration`,
      ]
    : [`${o}/.well-known/oauth-authorization-server`, `${o}/.well-known/openid-configuration`];
}

/**
 * Finds the authorization server behind an MCP server.
 *
 * The protected-resource metadata (RFC 9728) names it — from the 401's
 * challenge, or the well-known address. A server that publishes none is its
 * own authorization server, and one that publishes no metadata either gets the
 * endpoints the 2025-03-26 spec told clients to assume.
 */
export async function discoverOAuth(
  serverUrl: string,
  hint: { resourceMetadata?: string; scope?: string } = {},
  fetchImpl: typeof fetch = fetch,
): Promise<OAuthServerInfo> {
  const url = new URL(serverUrl);
  url.hash = "";
  const p = url.pathname.replace(/\/+$/, "");
  const prmUrls = hint.resourceMetadata
    ? [hint.resourceMetadata]
    : [
        ...(p ? [`${url.origin}/.well-known/oauth-protected-resource${p}`] : []),
        `${url.origin}/.well-known/oauth-protected-resource`,
      ];
  let prm: Json | undefined;
  for (const candidate of prmUrls) {
    prm = await getJson(candidate, fetchImpl);
    if (prm) break;
  }
  const servers = Array.isArray(prm?.authorization_servers) ? prm.authorization_servers : [];
  const issuer = new URL(str(servers[0]) ?? url.origin);

  let meta: Json | undefined;
  for (const candidate of metadataUrls(issuer)) {
    const found = await getJson(candidate, fetchImpl);
    if (str(found?.authorization_endpoint) && str(found?.token_endpoint)) {
      meta = found;
      break;
    }
  }
  const methods = meta?.code_challenge_methods_supported;
  if (Array.isArray(methods) && !methods.includes("S256")) {
    throw new Error(`The authorization server at ${issuer.origin} does not support PKCE with S256, which MCP requires.`);
  }
  const fallback = (p: string) => new URL(p, issuer.origin).href;
  const scopes = Array.isArray(prm?.scopes_supported) ? prm.scopes_supported.join(" ") : undefined;
  return {
    authorizationEndpoint: str(meta?.authorization_endpoint) ?? fallback("/authorize"),
    tokenEndpoint: str(meta?.token_endpoint) ?? fallback("/token"),
    registrationEndpoint: meta ? str(meta.registration_endpoint) : fallback("/register"),
    resource: str(prm?.resource) ?? url.href,
    scope: hint.scope ?? scopes,
  };
}

/** An OAuth error response in a sentence: status, code and description, never a token. */
function describeOAuthError(res: Response, body: Json): string {
  const error = str(body.error);
  const description = str(body.error_description);
  return `${res.status}${error ? ` ${error}` : ""}${description ? `: ${description}` : ""}`;
}

/** Registers the gateway as a public client (RFC 7591) for this login's redirect. */
export async function registerClient(
  info: OAuthServerInfo,
  redirectUri: string,
  fetchImpl: typeof fetch = fetch,
): Promise<OAuthClient> {
  if (!info.registrationEndpoint) {
    throw new Error(
      "The authorization server does not let clients register themselves (it has no registration_endpoint), " +
        "so acp-gateway cannot sign in to it. Configure a token in the server's headers in .mcp.json instead.",
    );
  }
  const res = await fetchImpl(info.registrationEndpoint, {
    method: "POST",
    headers: { "content-type": "application/json", accept: "application/json" },
    body: JSON.stringify({
      client_name: "acp-gateway",
      redirect_uris: [redirectUri],
      grant_types: ["authorization_code", "refresh_token"],
      response_types: ["code"],
      token_endpoint_auth_method: "none",
      ...(info.scope ? { scope: info.scope } : {}),
    }),
  });
  const body = await readJson(res);
  const clientId = str(body.client_id);
  if (!res.ok || !clientId) {
    throw new Error(`Registering acp-gateway with the authorization server failed: ${describeOAuthError(res, body)}`);
  }
  return { clientId, clientSecret: str(body.client_secret), authMethod: str(body.token_endpoint_auth_method) };
}

/** A token endpoint's answer that is not a token. */
class TokenRefusal extends Error {
  constructor(
    readonly status: number,
    description: string,
    /** Whether the answer named an OAuth error. Without one it may not be from the endpoint: a Wi-Fi sign-in page, say, or a proxy's. */
    readonly named: boolean,
  ) {
    super(`The token endpoint refused: ${description}`);
  }

  /** Whether it may still say yes to the same request later. */
  get passing(): boolean {
    return this.status >= 500 || this.status === 408 || this.status === 429 || !this.named;
  }
}

/** Calls the token endpoint, authenticating the client the way it registered. */
async function requestTokens(
  tokenEndpoint: string,
  client: OAuthClient,
  params: Record<string, string | undefined>,
  fetchImpl: typeof fetch,
  signal?: AbortSignal,
): Promise<Json> {
  const body = new URLSearchParams();
  for (const [k, v] of Object.entries(params)) if (v !== undefined) body.set(k, v);
  const headers: Record<string, string> = {
    "content-type": "application/x-www-form-urlencoded",
    accept: "application/json",
  };
  if (client.clientSecret && client.authMethod === "client_secret_basic") {
    const pair = `${encodeURIComponent(client.clientId)}:${encodeURIComponent(client.clientSecret)}`;
    headers.authorization = `Basic ${Buffer.from(pair).toString("base64")}`;
  } else {
    body.set("client_id", client.clientId);
    if (client.clientSecret) body.set("client_secret", client.clientSecret);
  }
  const res = await fetchImpl(tokenEndpoint, { method: "POST", headers, body, signal });
  // An answer that breaks off is no answer, and is asked for again.
  const json = await readJson(new Response(await res.text()));
  if (!res.ok || !str(json.access_token)) {
    throw new TokenRefusal(res.status, describeOAuthError(res, json), str(json.error) !== undefined);
  }
  return json;
}

function toStored(
  tokens: Json,
  client: OAuthClient,
  tokenEndpoint: string,
  resource: string | undefined,
  now: number,
  previousRefresh?: string,
): StoredMcpAuth {
  return {
    clientId: client.clientId,
    clientSecret: client.clientSecret,
    authMethod: client.authMethod,
    tokenEndpoint,
    resource,
    accessToken: tokens.access_token as string,
    // A server that does not rotate refresh tokens sends none back.
    refreshToken: str(tokens.refresh_token) || previousRefresh,
    expiresAt: typeof tokens.expires_in === "number" ? now + tokens.expires_in * 1000 : undefined,
  };
}

/** Swaps a saved refresh token for a new access token. */
export async function refreshStored(
  stored: StoredMcpAuth,
  fetchImpl: typeof fetch = fetch,
  now: () => number = Date.now,
): Promise<StoredMcpAuth> {
  const tokens = await requestTokens(
    stored.tokenEndpoint,
    stored,
    { grant_type: "refresh_token", refresh_token: stored.refreshToken, resource: stored.resource },
    fetchImpl,
    AbortSignal.timeout(REFRESH_TIMEOUT_MS),
  );
  return toStored(tokens, stored, stored.tokenEndpoint, stored.resource, now(), stored.refreshToken);
}

export interface LoopbackReceiver {
  redirectUri: string;
  /** The redirect's query, from the browser or from a pasted address. */
  answer: Promise<URLSearchParams>;
  deliver: (params: URLSearchParams) => void;
  close: () => void;
}

/** Listens on 127.0.0.1 for the browser coming back from the sign-in. */
export async function openLoopbackReceiver(): Promise<LoopbackReceiver> {
  let deliver!: (params: URLSearchParams) => void;
  const answer = new Promise<URLSearchParams>((resolve) => (deliver = resolve));
  const server = createServer((req, res) => {
    const url = new URL(req.url!, "http://127.0.0.1");
    if (url.pathname !== CALLBACK_PATH || (!url.searchParams.has("code") && !url.searchParams.has("error"))) {
      res.writeHead(404).end();
      return;
    }
    res
      .writeHead(200, { "content-type": "text/plain; charset=utf-8", connection: "close" })
      .end("acp-gateway has the sign-in. You can close this tab.");
    deliver(url.searchParams);
  });
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
  const { port } = server.address() as AddressInfo;
  return {
    redirectUri: `http://127.0.0.1:${port}${CALLBACK_PATH}`,
    answer,
    deliver,
    close: () => {
      server.close();
      server.closeAllConnections();
    },
  };
}

/**
 * Takes the address a browser on another computer ended up on, where the
 * loopback redirect cannot reach this machine. Same rules as an agent's own
 * login: the same host, port and path, carrying a code or an error.
 */
async function acceptPastedRedirect(
  receiver: LoopbackReceiver,
  signal: AbortSignal,
  ask: AbortableAsker,
  print: (line: string) => void,
): Promise<void> {
  const redirect = new URL(receiver.redirectUri);
  print(
    `[mcp] Signing in from a browser on another computer? Its last page, on ${redirect.host}, ` +
      `will not load there. Copy that page's address from the address bar and paste it here.`,
  );
  for (let attempt = 0; attempt < 3; attempt++) {
    let answer: string;
    try {
      answer = await ask(`[mcp] Address the browser ended up on: `, signal);
    } catch {
      return;
    }
    const url = redirectToDeliver(answer, redirect);
    if (url) return receiver.deliver(url.searchParams);
    print(`[mcp] That is not an address on ${redirect.host}${redirect.pathname} with a code in it.`);
  }
}

export interface McpLoginDeps {
  fetch?: typeof fetch;
  storePath?: string;
  /** Whether someone is at the terminal to paste a redirect. */
  interactive?: boolean;
  ask?: AbortableAsker;
  print?: (line: string) => void;
  now?: () => number;
  timeoutMs?: number;
  lock?: TokenStoreLockOptions;
}

/** Runs the OAuth sign-in for one MCP server and saves its tokens. */
export async function mcpLogin(server: McpServerConfig, deps: McpLoginDeps = {}): Promise<void> {
  const {
    fetch: fetchImpl = fetch,
    storePath = tokenStorePath(),
    interactive = false,
    ask = askOnTerminalUntil,
    print = defaultPrint,
    now = Date.now,
    timeoutMs = LOGIN_TIMEOUT_MS,
    lock,
  } = deps;
  if (server.type === "stdio" || !server.url) {
    throw new Error(`MCP server "${server.name}" runs as a local command; only http and sse servers have an OAuth login.`);
  }
  // Before anyone goes to the browser for it.
  readTokenStoreStrictly(storePath);
  const probe = await probeMcpServer(server, fetchImpl);
  if (!probe.needsLogin) {
    print(`[mcp] MCP server "${server.name}" let acp-gateway in without a login; there is nothing to sign in to.`);
    return;
  }
  const info = await discoverOAuth(server.url, probe, fetchImpl);
  const receiver = await openLoopbackReceiver();
  const done = new AbortController();
  let pasting: Promise<void> | undefined;
  let timer: NodeJS.Timeout | undefined;
  try {
    const client = await registerClient(info, receiver.redirectUri, fetchImpl);
    const { verifier, challenge } = createPkce();
    const state = randomBytes(16).toString("base64url");
    const auth = new URL(info.authorizationEndpoint);
    const query: Record<string, string | undefined> = {
      response_type: "code",
      client_id: client.clientId,
      redirect_uri: receiver.redirectUri,
      code_challenge: challenge,
      code_challenge_method: "S256",
      state,
      resource: info.resource,
      scope: info.scope,
    };
    for (const [k, v] of Object.entries(query)) if (v !== undefined) auth.searchParams.set(k, v);

    print(`[mcp] Open this address in a browser to sign in to MCP server "${server.name}":\n\n  ${auth.href}\n`);
    if (interactive) pasting = acceptPastedRedirect(receiver, done.signal, ask, print);

    const timedOut = new Promise<never>((_r, reject) => {
      timer = setTimeout(
        () => reject(new Error(`No sign-in arrived within ${Math.round(timeoutMs / 1000)} s; run --mcp-login again.`)),
        timeoutMs,
      );
    });
    const params = await Promise.race([receiver.answer, timedOut]);
    if (params.get("state") !== state) {
      throw new Error("The sign-in came back with a different state than it was sent with; run --mcp-login again.");
    }
    const error = params.get("error");
    if (error) {
      const description = params.get("error_description");
      throw new Error(`The sign-in was refused: ${error}${description ? `: ${description}` : ""}`);
    }
    const tokens = await requestTokens(
      info.tokenEndpoint,
      client,
      {
        grant_type: "authorization_code",
        // Delivered only with a code or an error, and there was no error.
        code: params.get("code")!,
        redirect_uri: receiver.redirectUri,
        code_verifier: verifier,
        resource: info.resource,
      },
      fetchImpl,
    );
    await saveStored(storePath, server, toStored(tokens, client, info.tokenEndpoint, info.resource, now()), lock);
    print(`[mcp] Signed in to "${server.name}". acp-gateway hands the agent its token from now on.`);
  } finally {
    clearTimeout(timer);
    done.abort();
    await pasting;
    receiver.close();
  }
}

/** Forgets the saved login for one MCP server. */
export async function mcpLogout(
  server: McpServerConfig,
  deps: { storePath?: string; print?: (line: string) => void; lock?: TokenStoreLockOptions } = {},
): Promise<void> {
  const { storePath = tokenStorePath(), print = defaultPrint, lock } = deps;
  if (!server.url) {
    print(`[mcp] acp-gateway had no saved login for "${server.name}".`);
    return;
  }
  const removed = await withTokenStoreLock(
    storePath,
    () => {
      const store = readTokenStoreStrictly(storePath);
      const own = storedLogin(store, server) !== undefined;
      // At the shared URL, a login an older gateway saved under the URL alone is
      // never used, but it still holds a live token, maybe this entry's: signing
      // out removes it too, rather than leave it behind with no way to remove it.
      const urlOnly = loginKey(server) !== server.url && store[server.url!] !== undefined;
      if (!own && !urlOnly) return undefined;
      delete store[loginKey(server)];
      if (urlOnly) delete store[server.url!];
      writeTokenStore(storePath, store);
      return { urlOnly };
    },
    lock,
  );
  if (!removed) {
    print(`[mcp] acp-gateway had no saved login for "${server.name}".`);
    return;
  }
  print(
    `[mcp] Signed out of "${server.name}".` +
      (removed.urlOnly
        ? " The login an older acp-gateway saved for its URL, shared by every workspace, is removed too."
        : ""),
  );
}

export function needsLoginMessage(name: string, urlOnly = false): string {
  return (
    `[mcp] MCP server "${name}" needs a login, so the agent will not get its tools. ` +
    (urlOnly
      ? "The login an older acp-gateway saved for its URL is not used, since every workspace shares that URL. "
      : "") +
    `Sign in once with: acp-gateway --mcp-login ${name}`
  );
}

const hasAuthorization = (server: McpServerConfig) =>
  Object.keys(server.headers ?? {}).some((k) => k.toLowerCase() === "authorization");

export interface McpAuthDeps {
  fetch?: typeof fetch;
  storePath?: string;
  now?: () => number;
  print?: (line: string) => void;
  /** A server to leave alone: the AgentRQ one, which carries its own token. */
  skip?: string;
  lock?: TokenStoreLockOptions;
}

/**
 * Adds a saved login's token to each http/sse server that has one, and says
 * which servers want a login they have not had.
 *
 * The headers are set on the configs themselves, which every session the
 * bridge opens reads afresh, and a timer refreshes each token before it runs
 * out. A server that already has an Authorization header in .mcp.json keeps
 * it. Returns a function that stops the refreshing.
 */
export async function authorizeMcpServers(
  configs: McpServerConfig[],
  deps: McpAuthDeps = {},
): Promise<() => void> {
  const {
    fetch: fetchImpl = fetch,
    storePath = tokenStorePath(),
    now = Date.now,
    print = defaultPrint,
    skip,
    lock,
  } = deps;
  const timers = new Set<NodeJS.Timeout>();
  let stopped = false;

  const apply = (cfg: McpServerConfig, stored: StoredMcpAuth) => {
    cfg.headers = { ...cfg.headers, Authorization: `Bearer ${stored.accessToken}` };
  };
  const runsOut = (stored: StoredMcpAuth) =>
    stored.expiresAt !== undefined && stored.expiresAt - REFRESH_MARGIN_MS <= now();

  /**
   * A new token for a login, or the one another gateway just got: most token
   * endpoints take a refresh token once, and some end the login when it comes
   * again. `retry` says that it may work later, and there is no login at all
   * when someone signed out or has to sign in again. `unsaved` is the access
   * token of the login that a new one could not replace in the file: the new
   * one is then only here, and the one in the file is used up.
   */
  const refresh = async (
    cfg: McpServerConfig,
    old: StoredMcpAuth,
    again: boolean,
    unsaved?: string,
  ): Promise<{ login?: StoredMcpAuth; retry?: boolean; unsaved?: string; refused?: string }> => {
    const signIn = `Sign in again with: acp-gateway --mcp-login ${cfg.name}`;
    let used: string | undefined;
    try {
      const login = await withTokenStoreLock(
        `${storePath}.${createHash("sha256").update(loginKey(cfg)).digest("hex").slice(0, 16)}`,
        async () => {
          const stored = storedLogin(readTokenStoreStrictly(storePath), cfg);
          used = stored?.accessToken;
          const ours = stored !== undefined && stored.accessToken === unsaved;
          unsaved = undefined;
          if (!stored || (!ours && stored.accessToken !== old.accessToken && !runsOut(stored))) return stored;
          const from = ours ? old : stored;
          if (!from.refreshToken) return null;
          const next = await refreshStored(from, fetchImpl, now);
          try {
            const saved = await saveStored(storePath, cfg, next, lock, stored.accessToken);
            return saved ? next : storedLogin(readTokenStore(storePath), cfg);
          } catch (err) {
            print(`[mcp] Could not save the login for MCP server "${cfg.name}" (${(err as Error).message}). Trying again until it works.`);
            unsaved = stored.accessToken;
            return next;
          }
        },
        REFRESH_LOCK,
      );
      if (login) debug(`[mcp] Refreshed the login for MCP server "${cfg.name}".`);
      if (login === null) print(`[mcp] The login for MCP server "${cfg.name}" has expired. ${signIn}`);
      return { login: login ?? undefined, unsaved, refused: login === null ? used : undefined };
    } catch (err) {
      const retry = !(err instanceof TokenRefusal) || err.passing;
      if (!again || !retry) {
        print(
          `[mcp] Could not refresh the login for MCP server "${cfg.name}" (${(err as Error).message}). ` +
            (retry ? `Trying again until it works. If it does not: ${signIn}` : signIn),
        );
      }
      return { retry, refused: used };
    }
  };

  /** Someone signed out, or has to sign in again: the file tells when they did. */
  const over = (cfg: McpServerConfig, stored: StoredMcpAuth, refused?: string) => {
    if (cfg.headers) delete cfg.headers.Authorization;
    keep(cfg, stored, { wait: REFRESH_LOOK_MS, gone: true, refused });
  };

  /**
   * Keeps a login from running out, for as long as the gateway runs, and the
   * agent from a login that someone signed out of.
   */
  const keep = (
    cfg: McpServerConfig,
    stored: StoredMcpAuth,
    {
      wait,
      retry,
      unsaved,
      gone,
      refused,
    }: { wait?: number; retry?: number; unsaved?: string; gone?: boolean; refused?: string } = {},
  ) => {
    if (stopped) return;
    const left = Math.max((stored.expiresAt ?? Infinity) - REFRESH_MARGIN_MS - now(), 1000);
    const timer = setTimeout(async () => {
      timers.delete(timer);
      if (unsaved !== undefined) {
        await saveStored(storePath, cfg, stored, lock, unsaved).then(
          () => (unsaved = undefined),
          (err) => debug(`[mcp] Could not save the login for MCP server "${cfg.name}": ${(err as Error).message}`),
        );
      }
      let saved: StoredMcpAuth | undefined;
      try {
        saved = storedLogin(readTokenStoreStrictly(storePath), cfg);
      } catch {
        // That is no sign-out, nor a sign-in: the file is there again in a moment.
        if (gone) return over(cfg, stored, refused);
        saved = stored;
      }
      if (!saved || (runsOut(saved) && saved.accessToken === refused)) return over(cfg, stored, refused);
      if (!runsOut(saved)) {
        if (saved.accessToken !== stored.accessToken || retry || gone) apply(cfg, saved);
        return keep(cfg, saved, unsaved === undefined ? {} : { wait: REFRESH_SETTLED_MS, unsaved });
      }
      if (!gone && !runsOut(stored)) return keep(cfg, stored, unsaved === undefined ? {} : { wait: REFRESH_SETTLED_MS, unsaved });
      const next = await refresh(cfg, stored, retry !== undefined, unsaved);
      if (next.login) {
        apply(cfg, next.login);
        keep(cfg, next.login, { wait: REFRESH_SETTLED_MS, unsaved: next.unsaved });
      } else if (next.retry) {
        const pause = Math.min((retry ?? REFRESH_RETRY_MS / 2) * 2, REFRESH_RETRY_MAX_MS);
        keep(cfg, stored, { wait: pause, retry: pause, unsaved, gone, refused });
      } else over(cfg, stored, next.refused);
    }, wait ?? Math.min(left, REFRESH_LOOK_MS));
    timer.unref();
    timers.add(timer);
  };

  const authorizeOne = async (cfg: McpServerConfig) => {
    const store = readTokenStore(storePath);
    const stored = storedLogin(store, cfg);
    if (!stored) {
      let probe: ProbeResult;
      try {
        probe = await probeMcpServer(cfg, fetchImpl);
      } catch (err) {
        debug(`[mcp] Could not reach MCP server "${cfg.name}" to see whether it needs a login: ${(err as Error).message}`);
        return;
      }
      // With no login under its key, a login under its URL is one an older
      // gateway saved at the shared URL, which is not used.
      if (probe.needsLogin) print(needsLoginMessage(cfg.name, store[cfg.url!] !== undefined));
      return;
    }
    cfg.signedIn = true;
    if (runsOut(stored)) {
      const next = await refresh(cfg, stored, false);
      // Without a new token now, the agent does without until there is one.
      if (next.retry) return keep(cfg, stored, { wait: REFRESH_RETRY_MS, retry: REFRESH_RETRY_MS });
      if (!next.login) return over(cfg, stored, next.refused);
      apply(cfg, next.login);
      return keep(cfg, next.login, { wait: REFRESH_SETTLED_MS, unsaved: next.unsaved });
    }
    apply(cfg, stored);
    keep(cfg, stored);
  };

  await Promise.all(
    configs
      .filter((c) => c.type !== "stdio" && c.url && c.name !== skip && !hasAuthorization(c))
      .map(authorizeOne),
  );
  return () => {
    stopped = true;
    for (const timer of timers) clearTimeout(timer);
    timers.clear();
  };
}
