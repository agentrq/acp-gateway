import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { spawn } from "node:child_process";
import { createServer, type IncomingMessage, type ServerResponse, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { chmodSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, statSync, utimesSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createHash } from "node:crypto";
import { fileURLToPath, pathToFileURL } from "node:url";
import type { McpServerConfig } from "../config.js";
import {
  authorizeMcpServers,
  createPkce,
  discoverOAuth,
  isPidAlive,
  isSharedWorkspaceUrl,
  loginKey,
  mcpLogin,
  mcpLogout,
  needsLoginMessage,
  openLoopbackReceiver,
  parseWwwAuthenticate,
  probeMcpServer,
  readTokenStore,
  readTokenStoreStrictly,
  refreshStored,
  registerClient,
  storedLogin,
  tokenStoreLockPath,
  tokenStorePath,
  withTokenStoreLock,
  writeTokenStore,
  type StoredMcpAuth,
} from "../mcpOAuth.js";

type Handler = (req: IncomingMessage, body: string, res: ServerResponse) => void;

interface Recorded {
  method: string;
  path: string;
  headers: IncomingMessage["headers"];
  body: string;
}

/** A local server standing in for an MCP server and its authorization server. */
async function fakeServer(routes: Record<string, Handler>) {
  const calls: Recorded[] = [];
  const server: Server = createServer((req, res) => {
    let body = "";
    req.on("data", (c) => (body += c));
    req.on("end", () => {
      const path = new URL(req.url ?? "/", "http://x").pathname;
      calls.push({ method: req.method!, path, headers: req.headers, body });
      const handler = routes[path];
      if (handler) handler(req, body, res);
      else res.writeHead(404).end();
    });
  });
  await new Promise<void>((r) => server.listen(0, "127.0.0.1", r));
  const base = `http://127.0.0.1:${(server.address() as AddressInfo).port}`;
  return {
    base,
    calls,
    close: () =>
      new Promise<void>((r) => {
        server.closeAllConnections();
        server.close(() => r());
      }),
  };
}

const json = (status: number, body: unknown, headers: Record<string, string> = {}): Handler => (_req, _body, res) => {
  res.writeHead(status, { "content-type": "application/json", ...headers }).end(JSON.stringify(body));
};

let dir: string;
let store: string;
beforeEach(() => {
  dir = mkdtempSync(join(tmpdir(), "mcp-oauth-test-"));
  store = join(dir, "nested", "mcp-oauth.json");
});
afterEach(() => {
  rmSync(dir, { recursive: true, force: true });
  vi.useRealTimers();
});

describe("tokenStorePath", () => {
  it("uses XDG_CONFIG_HOME, then ~/.config", () => {
    expect(tokenStorePath({ XDG_CONFIG_HOME: "/x" }, "linux")).toBe(join("/x", "acp-gateway", "mcp-oauth.json"));
    expect(tokenStorePath({}, "linux")).toMatch(/\.config[\\/]acp-gateway[\\/]mcp-oauth\.json$/);
  });
  it("uses APPDATA on Windows", () => {
    expect(tokenStorePath({ APPDATA: "C:/A" }, "win32")).toBe(join("C:/A", "acp-gateway", "mcp-oauth.json"));
    expect(tokenStorePath({}, "win32")).toMatch(/AppData[\\/]Roaming[\\/]acp-gateway/);
  });
});

describe("token store", () => {
  it("is empty when the file is missing or unreadable", () => {
    expect(readTokenStore(store)).toEqual({});
    writeFileSync(join(dir, "bad.json"), "{nope");
    expect(readTokenStore(join(dir, "bad.json"))).toEqual({});
    writeFileSync(join(dir, "arr.json"), "[1]");
    expect(readTokenStore(join(dir, "arr.json"))).toEqual({});
  });

  it("writes a file only its owner can read and removes temp files on error", () => {
    const entry = { clientId: "c", tokenEndpoint: "https://t", accessToken: "a" };
    writeTokenStore(store, { "https://m/": entry });
    expect(readTokenStore(store)).toEqual({ "https://m/": entry });
    if (process.platform !== "win32") expect(statSync(store).mode & 0o777).toBe(0o600);

    // If renameSync fails (target is an existing directory), no plaintext .tmp file is left behind.
    const dirTarget = join(dir, "nested", "as-dir");
    mkdirSync(dirTarget, { recursive: true });
    expect(() => writeTokenStore(dirTarget, { "https://m/": entry })).toThrow();
    expect(readdirSync(join(dir, "nested")).filter((n) => n.endsWith(".tmp"))).toEqual([]);
  });
});

describe("parseWwwAuthenticate", () => {
  it("reads quoted and bare parameters", () => {
    expect(
      parseWwwAuthenticate('Bearer realm="mcp", resource_metadata="https://h/.well-known/x", scope="a b", error=invalid_token'),
    ).toEqual({ realm: "mcp", resource_metadata: "https://h/.well-known/x", scope: "a b", error: "invalid_token" });
  });
  it("unescapes quoted strings and tolerates no header", () => {
    expect(parseWwwAuthenticate('Bearer realm="a\\"b"')).toEqual({ realm: 'a"b' });
    expect(parseWwwAuthenticate(null)).toEqual({});
  });
});

describe("createPkce", () => {
  it("makes an S256 challenge of a base64url verifier", () => {
    const { verifier, challenge } = createPkce();
    expect(verifier).toMatch(/^[A-Za-z0-9_-]{43}$/);
    expect(challenge).toBe(createHash("sha256").update(verifier).digest("base64url"));
  });
});

describe("probeMcpServer", () => {
  it("POSTs an initialize to an http server and reads its 401 challenge", async () => {
    const s = await fakeServer({
      "/mcp": json(401, {}, { "www-authenticate": 'Bearer resource_metadata="https://rm", scope="read"' }),
    });
    try {
      const result = await probeMcpServer({ name: "m", type: "http", url: `${s.base}/mcp`, headers: { "X-Key": "k" } });
      expect(result).toEqual({ needsLogin: true, resourceMetadata: "https://rm", scope: "read" });
      expect(s.calls[0].method).toBe("POST");
      expect(s.calls[0].headers["x-key"]).toBe("k");
      expect(JSON.parse(s.calls[0].body).method).toBe("initialize");
    } finally {
      await s.close();
    }
  });

  it("GETs an sse server and treats anything but 401 as no login needed", async () => {
    const s = await fakeServer({
      "/sse": (_req, _b, res) => {
        res.writeHead(200, { "content-type": "text/event-stream" });
        res.write("event: endpoint\ndata: /messages\n\n");
      },
    });
    try {
      expect(await probeMcpServer({ name: "m", type: "sse", url: `${s.base}/sse` })).toEqual({ needsLogin: false });
      expect(s.calls[0].method).toBe("GET");
      expect(s.calls[0].headers.accept).toBe("text/event-stream");
    } finally {
      await s.close();
    }
  });

  it("gives up on a server that does not answer in time", async () => {
    const hang = vi.fn((_url: string, init: RequestInit) =>
      new Promise<Response>((_r, reject) => init.signal!.addEventListener("abort", () => reject(new Error("aborted")))),
    );
    await expect(probeMcpServer({ name: "m", type: "http", url: "https://m/" }, hang as any, 5)).rejects.toThrow("aborted");
    // fetch takes no address with a password in it, and quotes it.
    const probe = probeMcpServer({ name: "m", type: "http", url: "https://me:pw@m/mcp?token=secret" });
    await expect(probe).rejects.toThrow(/credentials: https:\/\/m\/mcp$/);
  });
});

describe("discoverOAuth", () => {
  it("follows the challenge's resource metadata to the authorization server", async () => {
    let base = "";
    const s = await fakeServer({
      "/rm": (q, b, res) =>
        json(200, { resource: `${base}/mcp`, authorization_servers: [`${base}/tenant`], scopes_supported: ["x", "y"] })(q, b, res),
      "/.well-known/oauth-authorization-server/tenant": json(404, {}),
      "/.well-known/openid-configuration/tenant": (q, b, res) =>
        json(200, {
          authorization_endpoint: `${base}/auth`,
          token_endpoint: `${base}/tok`,
          registration_endpoint: `${base}/reg`,
          code_challenge_methods_supported: ["S256"],
        })(q, b, res),
    });
    base = s.base;
    try {
      const info = await discoverOAuth(`${s.base}/mcp`, { resourceMetadata: `${s.base}/rm` });
      expect(info).toEqual({
        authorizationEndpoint: `${s.base}/auth`,
        tokenEndpoint: `${s.base}/tok`,
        registrationEndpoint: `${s.base}/reg`,
        resource: `${s.base}/mcp`,
        scope: "x y",
      });
    } finally {
      await s.close();
    }
  });

  it("finds the well-known documents itself and keeps the challenge's scope", async () => {
    const s = await fakeServer({
      "/.well-known/oauth-protected-resource": json(200, { authorization_servers: [] }),
      "/.well-known/oauth-authorization-server": json(200, { authorization_endpoint: "https://a/auth", token_endpoint: "https://a/tok" }),
    });
    try {
      const info = await discoverOAuth(`${s.base}/v1/mcp#frag`, { scope: "only" });
      expect(info).toEqual({
        authorizationEndpoint: "https://a/auth",
        tokenEndpoint: "https://a/tok",
        registrationEndpoint: undefined,
        resource: `${s.base}/v1/mcp`,
        scope: "only",
      });
      expect(s.calls.map((c) => c.path)).toEqual([
        "/.well-known/oauth-protected-resource/v1/mcp",
        "/.well-known/oauth-protected-resource",
        "/.well-known/oauth-authorization-server",
      ]);
    } finally {
      await s.close();
    }
  });

  it("falls back to the default endpoints when nothing is published", async () => {
    const s = await fakeServer({ "/.well-known/openid-configuration": (_q, _b, res) => res.writeHead(200).end("not json") });
    try {
      const info = await discoverOAuth(`${s.base}/`);
      expect(info).toEqual({
        authorizationEndpoint: `${s.base}/authorize`,
        tokenEndpoint: `${s.base}/token`,
        registrationEndpoint: `${s.base}/register`,
        resource: `${s.base}/`,
        scope: undefined,
      });
    } finally {
      await s.close();
    }
  });

  it("survives unreachable metadata and refuses a server without S256", async () => {
    const failing = (async () => {
      throw new TypeError("fetch failed");
    }) as unknown as typeof fetch;
    expect((await discoverOAuth("https://m/", {}, failing)).tokenEndpoint).toBe("https://m/token");

    const s = await fakeServer({
      "/.well-known/oauth-authorization-server": json(200, {
        authorization_endpoint: "https://a/auth",
        token_endpoint: "https://a/tok",
        code_challenge_methods_supported: ["plain"],
      }),
    });
    try {
      await expect(discoverOAuth(`${s.base}/`)).rejects.toThrow(/does not support PKCE with S256/);
    } finally {
      await s.close();
    }
  });
});

describe("registerClient", () => {
  it("registers a public client for the redirect", async () => {
    const s = await fakeServer({
      "/reg": json(201, { client_id: "cid", client_secret: "sec", token_endpoint_auth_method: "client_secret_basic" }),
    });
    try {
      const client = await registerClient(
        { authorizationEndpoint: "", tokenEndpoint: "", registrationEndpoint: `${s.base}/reg`, scope: "a" },
        "http://127.0.0.1:1/callback",
      );
      expect(client).toEqual({ clientId: "cid", clientSecret: "sec", authMethod: "client_secret_basic" });
      expect(JSON.parse(s.calls[0].body)).toMatchObject({
        client_name: "acp-gateway",
        redirect_uris: ["http://127.0.0.1:1/callback"],
        token_endpoint_auth_method: "none",
        scope: "a",
      });
    } finally {
      await s.close();
    }
  });

  it("explains a server without registration, or one that refuses it", async () => {
    await expect(registerClient({ authorizationEndpoint: "", tokenEndpoint: "" }, "r")).rejects.toThrow(
      /does not let clients register themselves/,
    );
    const s = await fakeServer({
      "/reg": json(400, { error: "invalid_redirect_uri", error_description: "no loopback" }),
      "/text": (_q, _b, res) => res.writeHead(500).end("boom"),
      "/null": json(201, null),
    });
    try {
      await expect(
        registerClient({ authorizationEndpoint: "", tokenEndpoint: "", registrationEndpoint: `${s.base}/reg` }, "r"),
      ).rejects.toThrow("Registering acp-gateway with the authorization server failed: 400 invalid_redirect_uri: no loopback");
      await expect(
        registerClient({ authorizationEndpoint: "", tokenEndpoint: "", registrationEndpoint: `${s.base}/text` }, "r"),
      ).rejects.toThrow("failed: 500");
      await expect(
        registerClient({ authorizationEndpoint: "", tokenEndpoint: "", registrationEndpoint: `${s.base}/null` }, "r"),
      ).rejects.toThrow("failed: 201");
    } finally {
      await s.close();
    }
  });
});

describe("openLoopbackReceiver", () => {
  it("takes the browser's redirect and ignores anything else", async () => {
    const receiver = await openLoopbackReceiver();
    try {
      expect(receiver.redirectUri).toMatch(/^http:\/\/127\.0\.0\.1:\d+\/callback$/);
      expect((await fetch(receiver.redirectUri.replace("/callback", "/favicon.ico"))).status).toBe(404);
      expect((await fetch(receiver.redirectUri)).status).toBe(404);
      const res = await fetch(`${receiver.redirectUri}?code=abc&state=s`);
      expect(await res.text()).toMatch(/You can close this tab/);
      expect((await receiver.answer).get("code")).toBe("abc");
    } finally {
      receiver.close();
    }
  });
});

describe("refreshStored", () => {
  const base: StoredMcpAuth = {
    clientId: "cid",
    tokenEndpoint: "",
    resource: "https://m/",
    accessToken: "old",
    refreshToken: "r1",
    expiresAt: 0,
  };

  it("swaps the refresh token for a new access token, keeping the refresh token when none is returned", async () => {
    const s = await fakeServer({ "/tok": json(200, { access_token: "new", expires_in: 60 }) });
    try {
      const next = await refreshStored({ ...base, tokenEndpoint: `${s.base}/tok` }, fetch, () => 1000);
      expect(next).toMatchObject({ accessToken: "new", refreshToken: "r1", expiresAt: 61_000 });
      const form = new URLSearchParams(s.calls[0].body);
      expect(Object.fromEntries(form)).toEqual({
        grant_type: "refresh_token",
        refresh_token: "r1",
        resource: "https://m/",
        client_id: "cid",
      });
    } finally {
      await s.close();
    }
  });

  it("authenticates a confidential client as it registered", async () => {
    const s = await fakeServer({ "/tok": json(200, { access_token: "new", refresh_token: "r2" }) });
    try {
      const basic = await refreshStored(
        { ...base, tokenEndpoint: `${s.base}/tok`, clientSecret: "sec", authMethod: "client_secret_basic" },
        fetch,
        () => 0,
      );
      expect(basic).toMatchObject({ refreshToken: "r2", expiresAt: undefined });
      expect(s.calls[0].headers.authorization).toBe(`Basic ${Buffer.from("cid:sec").toString("base64")}`);
      expect(new URLSearchParams(s.calls[0].body).has("client_id")).toBe(false);

      await refreshStored({ ...base, tokenEndpoint: `${s.base}/tok`, clientSecret: "sec" }, fetch, () => 0);
      expect(new URLSearchParams(s.calls[1].body).get("client_secret")).toBe("sec");
    } finally {
      await s.close();
    }
  });

  it("says why the token endpoint refused, without the tokens", async () => {
    const s = await fakeServer({ "/tok": json(400, { error: "invalid_grant" }) });
    try {
      await expect(refreshStored({ ...base, tokenEndpoint: `${s.base}/tok` }, fetch, () => 0)).rejects.toThrow(
        "The token endpoint refused: 400 invalid_grant",
      );
    } finally {
      await s.close();
    }
  });
});

/** An MCP server that wants a login, with everything a full sign-in needs. */
async function oauthServer({ scopes }: { scopes?: string[] } = { scopes: ["mcp"] }) {
  let base = "";
  const challenge: Handler = (_q, _b, res) => {
    res
      .writeHead(401, { "www-authenticate": `Bearer resource_metadata="${base}/.well-known/oauth-protected-resource/mcp"` })
      .end();
  };
  const s = await fakeServer({
    "/mcp": challenge,
    "/mcp/workspace": challenge,
    "/.well-known/oauth-protected-resource/mcp": (_q, _b, res) =>
      json(200, { resource: `${base}/mcp`, authorization_servers: [base], scopes_supported: scopes })(_q, _b, res),
    "/.well-known/oauth-authorization-server": (_q, _b, res) =>
      json(200, {
        authorization_endpoint: `${base}/authorize?tenant=1`,
        token_endpoint: `${base}/token`,
        registration_endpoint: `${base}/register`,
        code_challenge_methods_supported: ["S256"],
      })(_q, _b, res),
    "/register": json(201, { client_id: "cid" }),
    "/token": json(200, { access_token: "at", refresh_token: "rt", expires_in: 3600 }),
  });
  base = s.base;
  return s;
}

/** Plays the browser: follows the printed URL to the redirect, as a provider would. */
function browserFrom(lines: string[], extra: Record<string, string> = {}) {
  const printed = lines.join("\n").match(/https?:\/\/\S+authorize\S+/)![0];
  const auth = new URL(printed);
  const back = new URL(auth.searchParams.get("redirect_uri")!);
  back.searchParams.set("code", "the-code");
  back.searchParams.set("state", auth.searchParams.get("state")!);
  for (const [k, v] of Object.entries(extra)) back.searchParams.set(k, v);
  return { auth, back };
}

describe("mcpLogin", () => {
  it("signs in through the browser's loopback redirect and saves the tokens", async () => {
    const s = await oauthServer();
    const lines: string[] = [];
    let auth: URL | undefined;
    const print = (line: string) => {
      lines.push(line);
      if (/authorize/.test(line)) {
        const b = browserFrom(lines);
        auth = b.auth;
        void fetch(b.back);
      }
    };
    try {
      const server: McpServerConfig = { name: "docs", type: "http", url: `${s.base}/mcp` };
      await mcpLogin(server, { storePath: store, print, interactive: false, now: () => 5 });

      expect(auth!.searchParams.get("tenant")).toBe("1");
      expect(Object.fromEntries(auth!.searchParams)).toMatchObject({
        response_type: "code",
        client_id: "cid",
        code_challenge_method: "S256",
        resource: `${s.base}/mcp`,
        scope: "mcp",
      });
      const tokenCall = s.calls.find((c) => c.path === "/token")!;
      const form = new URLSearchParams(tokenCall.body);
      expect(form.get("grant_type")).toBe("authorization_code");
      expect(form.get("code")).toBe("the-code");
      // The challenge sent to the browser is the S256 of the verifier sent to the token endpoint.
      const digest = await crypto.subtle.digest("SHA-256", new TextEncoder().encode(form.get("code_verifier")!));
      expect(Buffer.from(digest).toString("base64url")).toBe(auth!.searchParams.get("code_challenge"));
      expect(readTokenStore(store)[`${s.base}/mcp`]).toEqual({
        clientId: "cid",
        clientSecret: undefined,
        authMethod: undefined,
        tokenEndpoint: `${s.base}/token`,
        resource: `${s.base}/mcp`,
        accessToken: "at",
        refreshToken: "rt",
        expiresAt: 5 + 3600_000,
      });
      expect(lines.join("\n")).not.toContain("at\"");
      expect(lines.at(-1)).toMatch(/Signed in to "docs"/);
    } finally {
      await s.close();
    }
  });

  it("takes the address pasted from a browser on another computer", async () => {
    const s = await oauthServer({});
    const lines: string[] = [];
    const answers: string[] = [];
    const ask = vi.fn(async (_q: string, signal: AbortSignal) => {
      const next = answers.shift();
      if (next !== undefined) return next;
      return new Promise<string>((_r, reject) => signal.addEventListener("abort", () => reject(new Error("aborted"))));
    });
    const print = (line: string) => {
      lines.push(line);
      if (/authorize/.test(line)) {
        const { back } = browserFrom(lines);
        answers.push("not a url at all ::", `http://127.0.0.1:1/elsewhere?code=x`, back.href);
      }
    };
    try {
      await mcpLogin({ name: "docs", type: "http", url: `${s.base}/mcp` }, { storePath: store, print, ask, interactive: true });
      expect(readTokenStore(store)[`${s.base}/mcp`].accessToken).toBe("at");
      expect(lines.join("\n")).not.toMatch(/[?&]scope=/);
      expect(lines.filter((l) => /That is not an address/.test(l))).toHaveLength(2);
    } finally {
      await s.close();
    }
  });

  it("stops asking once the browser on this machine finishes, and after three bad answers", async () => {
    const s = await oauthServer();
    const lines: string[] = [];
    const ask = vi.fn(async () => "nope");
    const print = (line: string) => {
      lines.push(line);
      if (/authorize/.test(line)) setTimeout(() => void fetch(browserFrom(lines).back), 20);
    };
    try {
      await mcpLogin({ name: "docs", type: "http", url: `${s.base}/mcp` }, { storePath: store, print, ask, interactive: true });
      expect(ask).toHaveBeenCalledTimes(3);
    } finally {
      await s.close();
    }
  });

  it("stops waiting for a pasted address when the browser here finishes first", async () => {
    const s = await oauthServer();
    const lines: string[] = [];
    let aborted = false;
    const ask = vi.fn(
      (_q: string, signal: AbortSignal) =>
        new Promise<string>((_r, reject) =>
          signal.addEventListener("abort", () => {
            aborted = true;
            reject(new Error("aborted"));
          }),
        ),
    );
    const print = (line: string) => {
      lines.push(line);
      if (/authorize/.test(line)) setTimeout(() => void fetch(browserFrom(lines).back), 20);
    };
    try {
      await mcpLogin({ name: "docs", type: "http", url: `${s.base}/mcp` }, { storePath: store, print, ask, interactive: true });
      expect(aborted).toBe(true);
    } finally {
      await s.close();
    }
  });

  it("refuses a redirect with the wrong state, or a refusal from the provider", async () => {
    const s = await oauthServer();
    try {
      for (const [extra, message] of [
        [{ state: "forged" }, /different state/],
        [{ error: "access_denied", error_description: "nope" }, /The sign-in was refused: access_denied: nope/],
        [{ error: "access_denied" }, /The sign-in was refused: access_denied$/],
      ] as const) {
        const lines: string[] = [];
        const print = (line: string) => {
          lines.push(line);
          if (/authorize/.test(line)) void fetch(browserFrom(lines, extra).back);
        };
        await expect(
          mcpLogin({ name: "docs", type: "http", url: `${s.base}/mcp` }, { storePath: store, print, interactive: false }),
        ).rejects.toThrow(message);
      }
      expect(existsSync(store)).toBe(false);
    } finally {
      await s.close();
    }
  });

  it("times out when nobody signs in", async () => {
    const s = await oauthServer();
    try {
      await expect(
        mcpLogin({ name: "docs", type: "http", url: `${s.base}/mcp` }, { storePath: store, print: () => {}, interactive: false, timeoutMs: 10 }),
      ).rejects.toThrow(/No sign-in arrived within/);
    } finally {
      await s.close();
    }
  });

  it("has nothing to do for a server that lets it in, or one run as a command", async () => {
    const s = await fakeServer({ "/mcp": json(200, {}) });
    const print = vi.fn();
    try {
      await mcpLogin({ name: "open", type: "http", url: `${s.base}/mcp` }, { storePath: store, print });
      expect(print).toHaveBeenCalledWith(expect.stringMatching(/"open" let acp-gateway in without a login/));
      await expect(mcpLogin({ name: "local", type: "stdio", command: "x" }, { storePath: store, print })).rejects.toThrow(
        /runs as a local command/,
      );
    } finally {
      await s.close();
    }
  });

  it("prints to stderr by default", async () => {
    const s = await fakeServer({ "/mcp": json(200, {}) });
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    try {
      await mcpLogin({ name: "open", type: "http", url: `${s.base}/mcp` }, { storePath: store });
      expect(errorSpy).toHaveBeenCalledWith(expect.stringMatching(/without a login/));
    } finally {
      errorSpy.mockRestore();
      await s.close();
    }
  });
});

describe("mcpLogout", () => {
  it("leaves a file with a mistake in it as it is, and so does a sign-in", async () => {
    mkdirSync(join(dir, "nested"), { recursive: true });
    writeFileSync(store, "{,}");
    const server: McpServerConfig = { name: "docs", type: "http", url: "https://m/" };
    const fetchImpl = vi.fn();
    await expect(mcpLogout(server, { storePath: store })).rejects.toThrow();
    await expect(mcpLogin(server, { storePath: store, fetch: fetchImpl as any })).rejects.toThrow();
    expect(fetchImpl).not.toHaveBeenCalled();
    expect(readFileSync(store, "utf-8")).toBe("{,}");
  });

  it("forgets a saved login, and says when there was none", async () => {
    const print = vi.fn();
    const server: McpServerConfig = { name: "docs", type: "http", url: "https://m/" };
    writeTokenStore(store, { "https://m/": { clientId: "c", tokenEndpoint: "t", accessToken: "a" }, "https://o/": { clientId: "c", tokenEndpoint: "t", accessToken: "b" } });
    await mcpLogout(server, { storePath: store, print });
    expect(Object.keys(readTokenStore(store))).toEqual(["https://o/"]);
    expect(print).toHaveBeenLastCalledWith(expect.stringMatching(/Signed out of "docs"/));
    await mcpLogout(server, { storePath: store, print });
    expect(print).toHaveBeenLastCalledWith(expect.stringMatching(/had no saved login for "docs"/));
    await mcpLogout({ name: "local", type: "stdio", command: "x" }, { storePath: store, print });
    expect(print).toHaveBeenLastCalledWith(expect.stringMatching(/had no saved login for "local"/));
  });
});

describe("authorizeMcpServers", () => {
  const entry = (over: Partial<StoredMcpAuth> = {}): StoredMcpAuth => ({
    clientId: "cid",
    tokenEndpoint: "https://as/token",
    accessToken: "at",
    ...over,
  });
  const tokenFetch = (body: unknown, status = 200) =>
    vi.fn(async () => new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } }));

  it("hands over a saved token, leaving stdio, the AgentRQ server and servers with their own Authorization alone", async () => {
    writeTokenStore(store, {
      "https://m/": entry(),
      "https://own/": entry(),
      "https://agentrq/": entry(),
    });
    const configs: McpServerConfig[] = [
      { name: "m", type: "http", url: "https://m/", headers: { "X-A": "1" } },
      { name: "own", type: "sse", url: "https://own/", headers: { authorization: "Bearer mine" } },
      { name: "agentrq-workspace", type: "http", url: "https://agentrq/" },
      { name: "local", type: "stdio", command: "x" },
    ];
    const fetchImpl = vi.fn();
    const stop = await authorizeMcpServers(configs, { storePath: store, fetch: fetchImpl as any, skip: "agentrq-workspace", now: () => 0 });
    stop();
    expect(configs[0].headers).toEqual({ "X-A": "1", Authorization: "Bearer at" });
    expect(configs[1].headers).toEqual({ authorization: "Bearer mine" });
    expect(configs[2].headers).toBeUndefined();
    expect(fetchImpl).not.toHaveBeenCalled();
  });

  it("warns about a server that needs a login, and stays quiet about one it cannot reach", async () => {
    const print = vi.fn();
    const fetchImpl = vi.fn(async (url: string) => {
      if (url.includes("down")) throw new TypeError("fetch failed");
      if (url.includes("open")) return new Response("{}", { status: 200 });
      return new Response("", { status: 401 });
    });
    const configs: McpServerConfig[] = [
      { name: "locked", type: "http", url: "https://locked/" },
      { name: "open", type: "http", url: "https://open/" },
      { name: "down", type: "http", url: "https://down/" },
    ];
    await authorizeMcpServers(configs, { storePath: store, fetch: fetchImpl as any, print });
    expect(print).toHaveBeenCalledTimes(1);
    expect(print).toHaveBeenCalledWith(needsLoginMessage("locked"));
    expect(needsLoginMessage("locked")).toMatch(/acp-gateway --mcp-login locked/);
    expect(configs.every((c) => c.headers === undefined)).toBe(true);
  });

  it("refreshes a token about to expire before handing it over, and saves it", async () => {
    writeTokenStore(store, { "https://m/": entry({ refreshToken: "rt", expiresAt: 30_000 }) });
    const configs: McpServerConfig[] = [{ name: "m", type: "http", url: "https://m/" }];
    const fetchImpl = tokenFetch({ access_token: "fresh", expires_in: 3600 });
    const stop = await authorizeMcpServers(configs, { storePath: store, fetch: fetchImpl as any, now: () => 0 });
    stop();
    expect(configs[0].headers).toEqual({ Authorization: "Bearer fresh" });
    expect(readTokenStore(store)["https://m/"]).toMatchObject({ accessToken: "fresh", refreshToken: "rt", expiresAt: 3600_000 });
  });

  it("asks for a new login when an expired token cannot be refreshed", async () => {
    const print = vi.fn();
    writeTokenStore(store, {
      "https://norefresh/": entry({ expiresAt: 1 }),
      "https://refused/": entry({ refreshToken: "rt", expiresAt: 1 }),
    });
    const configs: McpServerConfig[] = [
      { name: "norefresh", type: "http", url: "https://norefresh/" },
      { name: "refused", type: "http", url: "https://refused/" },
    ];
    await authorizeMcpServers(configs, { storePath: store, fetch: tokenFetch({ error: "invalid_grant" }, 400) as any, now: () => 0, print });
    expect(print).toHaveBeenCalledWith(expect.stringMatching(/login for MCP server "norefresh" has expired.*--mcp-login norefresh/));
    expect(print).toHaveBeenCalledWith(
      expect.stringMatching(/Could not refresh the login for MCP server "refused" \(The token endpoint refused: 400 invalid_grant\).*--mcp-login refused/),
    );
    expect(configs.every((c) => c.headers === undefined)).toBe(true);
  });

  it("keeps the token fresh while the gateway runs", async () => {
    vi.useFakeTimers();
    let clock = 0;
    writeTokenStore(store, { "https://m/": entry({ refreshToken: "rt", expiresAt: 600_000 }) });
    const configs: McpServerConfig[] = [{ name: "m", type: "http", url: "https://m/" }];
    const fetchImpl = vi
      .fn()
      .mockResolvedValueOnce(new Response(JSON.stringify({ access_token: "second", expires_in: 600 })))
      .mockResolvedValueOnce(new Response(JSON.stringify({ error: "invalid_grant" }), { status: 400 }));
    const print = vi.fn();
    const stop = await authorizeMcpServers(configs, { storePath: store, fetch: fetchImpl, now: () => clock, print });
    expect(configs[0].headers).toEqual({ Authorization: "Bearer at" });

    clock = 540_000;
    await vi.advanceTimersByTimeAsync(540_000);
    expect(configs[0].headers).toEqual({ Authorization: "Bearer second" });

    clock = 1_080_000;
    await vi.advanceTimersByTimeAsync(540_000);
    expect(print).toHaveBeenCalledWith(expect.stringMatching(/Could not refresh the login for MCP server "m"/));
    expect(configs[0].headers).toEqual({});
    stop();
  });

  describe("as others use the same login", () => {
    const URL = "https://m/";
    const at = (login: Partial<StoredMcpAuth>) => ({ [URL]: entry({ refreshToken: "rt", ...login }) });
    /** A gateway with this login, and a clock that timers and it share. */
    const start = async (login: Partial<StoredMcpAuth>, fetchImpl: any) => {
      vi.useFakeTimers({ now: 0 });
      writeTokenStore(store, at(login));
      const print = vi.fn();
      const configs: McpServerConfig[] = [{ name: "m", type: "http", url: URL }];
      const stop = await authorizeMcpServers(configs, { storePath: store, fetch: fetchImpl, print });
      const token = () => configs[0].headers?.Authorization;
      return { print, stop, token };
    };
    const fresh = () => new Response(JSON.stringify({ access_token: "fresh", expires_in: 3600 }));

    it("leaves a token that lasts longer than a timer can wait alone", async () => {
      const fetchImpl = vi.fn();
      const { stop } = await start({ expiresAt: 60 * 86_400_000 }, fetchImpl);
      await vi.advanceTimersByTimeAsync(600_000);
      expect(fetchImpl).not.toHaveBeenCalled();
      stop();
    });

    it("takes over the token another gateway got", async () => {
      const fetchImpl = vi.fn();
      const { stop, token } = await start({ expiresAt: 100_000 }, fetchImpl);
      writeTokenStore(store, at({ accessToken: "theirs", expiresAt: 9_000_000 }));
      await vi.advanceTimersByTimeAsync(41_000);
      expect(token()).toBe("Bearer theirs");
      expect(fetchImpl).not.toHaveBeenCalled();
      stop();
    });

    it("has one of two gateways refresh it, and the other take that over", async () => {
      vi.useRealTimers();
      writeTokenStore(store, at({ expiresAt: 1 }));
      const fetchImpl = vi.fn(async () => {
        await new Promise((r) => setTimeout(r, 30));
        return fresh();
      });
      const gateways = [0, 1].map(async () => {
        const configs: McpServerConfig[] = [{ name: "m", type: "http", url: URL }];
        (await authorizeMcpServers(configs, { storePath: store, fetch: fetchImpl as any }))();
        return configs[0].headers?.Authorization;
      });
      expect(await Promise.all(gateways)).toEqual(["Bearer fresh", "Bearer fresh"]);
      expect(fetchImpl).toHaveBeenCalledTimes(1);
    });

    it("tries again when the token endpoint is away, and says so once", async () => {
      const fetchImpl = vi.fn();
      for (const away of [503, 408, 429]) fetchImpl.mockResolvedValueOnce(new Response("", { status: away }));
      fetchImpl.mockRejectedValueOnce(new TypeError("fetch failed")).mockResolvedValueOnce(fresh());
      const { print, stop, token } = await start({ expiresAt: 1 }, fetchImpl);
      expect(token()).toBeUndefined();
      await vi.advanceTimersByTimeAsync(40_000);
      expect(token()).toBe("Bearer fresh");
      expect(print).toHaveBeenCalledTimes(1);
      expect(print).toHaveBeenCalledWith(expect.stringContaining("Trying again until it works."));
      stop();
    });

    it("tries again when what answered was not the token endpoint", async () => {
      const broken = new ReadableStream({ start: (c) => c.error(new Error("reset")) });
      const fetchImpl = vi
        .fn()
        .mockResolvedValueOnce(new Response("<html>Sign in to the Wi-Fi</html>"))
        .mockResolvedValueOnce(new Response(broken))
        .mockResolvedValueOnce(new Response("<html>Maintenance</html>", { status: 403 }))
        .mockResolvedValueOnce(fresh());
      const { stop, token } = await start({ expiresAt: 1 }, fetchImpl);
      await vi.advanceTimersByTimeAsync(20_000);
      expect(token()).toBe("Bearer fresh");
      stop();
      // A refusal may come with a 200 too.
      const refused = await start({ expiresAt: 1 }, async () => new Response('{"error":"invalid_grant"}'));
      expect(refused.print).toHaveBeenCalledWith(expect.stringMatching(/\(.*\)\. Sign in again with/));
      refused.stop();
    });

    it("waits for the next sign-in once one is over, without asking again", async () => {
      for (const login of [{ expiresAt: 1 }, { expiresAt: 1, refreshToken: undefined }]) {
        const fetchImpl = vi.fn(async () => new Response('{"error":"invalid_grant"}', { status: 400 }));
        const { print, stop, token } = await start(login, fetchImpl);
        const asked = fetchImpl.mock.calls.length;
        await vi.advanceTimersByTimeAsync(180_000);
        expect(token()).toBeUndefined();
        expect(fetchImpl).toHaveBeenCalledTimes(asked);
        expect(print).toHaveBeenCalledTimes(1);
        writeTokenStore(store, at({ accessToken: "next", expiresAt: 9_000_000_000 }));
        await vi.advanceTimersByTimeAsync(60_000);
        expect(token()).toBe("Bearer next");
        stop();
      }
    });

    it("goes on from the next sign-in, not from the one before, when that cannot be renewed yet", async () => {
      const fetchImpl = vi.fn().mockResolvedValueOnce(new Response("", { status: 503 })).mockResolvedValueOnce(fresh());
      const { stop, token } = await start({ expiresAt: 9_000_000 }, fetchImpl);
      writeTokenStore(store, {});
      await vi.advanceTimersByTimeAsync(60_000);
      writeTokenStore(store, at({ accessToken: "b", refreshToken: "rb", expiresAt: 130_000 }));
      await vi.advanceTimersByTimeAsync(61_000);
      expect(fetchImpl).toHaveBeenCalledTimes(1);
      expect(token()).toBeUndefined();
      await vi.advanceTimersByTimeAsync(5_000);
      expect(token()).toBe("Bearer fresh");
      expect(fetchImpl.mock.calls[1][1].body.get("refresh_token")).toBe("rb");
      stop();
    });

    it("keeps the refresh token when the answer has an empty one", async () => {
      const answer = JSON.stringify({ access_token: "fresh", refresh_token: "", expires_in: 3600 });
      const { stop } = await start({ expiresAt: 1 }, async () => new Response(answer));
      expect(readTokenStore(store)[URL]).toMatchObject({ accessToken: "fresh", refreshToken: "rt" });
      stop();
    });

    it("keeps a login that cannot be saved, and saves it as soon as it can", async () => {
      const used: (string | null)[] = [];
      const lockFile = `${store}.lock`;
      const block = () => writeFileSync(lockFile, JSON.stringify({ pid: process.pid, timestamp: Date.now(), owner: "x" }));
      const fetchImpl = vi.fn(async (_url: string, init: any) => {
        used.push(init.body.get("refresh_token"));
        if (used.length < 3) block();
        return new Response(JSON.stringify({ access_token: `a${used.length}`, refresh_token: `r${used.length}`, expires_in: 100 }));
      });
      vi.useFakeTimers({ now: 0 });
      writeTokenStore(store, at({ expiresAt: 1 }));
      const print = vi.fn();
      const configs: McpServerConfig[] = [{ name: "m", type: "http", url: URL }];
      const lock = { timeoutMs: 20, staleMs: 10_000_000, retryMs: 5 };
      const starting = authorizeMcpServers(configs, { storePath: store, fetch: fetchImpl as any, print, lock });
      await vi.advanceTimersByTimeAsync(100);
      const stop = await starting;
      expect(configs[0]).toMatchObject({ signedIn: true, headers: { Authorization: "Bearer a1" } });
      expect(print).toHaveBeenCalledWith(expect.stringContaining("Could not save the login"));
      expect(readTokenStore(store)[URL].accessToken).toBe("at");
      // The next one goes on from what is only here.
      await vi.advanceTimersByTimeAsync(50_000);
      expect(used).toEqual(["rt", "r1"]);
      expect(readTokenStore(store)[URL].accessToken).toBe("at");
      rmSync(lockFile);
      await vi.advanceTimersByTimeAsync(16_000);
      expect(readTokenStore(store)[URL]).toMatchObject({ accessToken: "a2", refreshToken: "r2" });
      stop();
    });

    it("does not bring back a login that was signed out of meanwhile", async () => {
      const { stop, token } = await start({ expiresAt: 62_000 }, async () => {
        writeTokenStore(store, {});
        return fresh();
      });
      await vi.advanceTimersByTimeAsync(5_000);
      expect(readTokenStore(store)).toEqual({});
      expect(token()).toBeUndefined();
      stop();
    });

    it("takes the token away when someone signs out, and takes the next sign-in", async () => {
      const fetchImpl = vi.fn();
      const { stop, token } = await start({}, fetchImpl);
      expect(token()).toBe("Bearer at");
      writeTokenStore(store, {});
      await vi.advanceTimersByTimeAsync(60_000);
      expect(token()).toBeUndefined();
      // Not while the file cannot be read.
      writeFileSync(store, "{");
      await vi.advanceTimersByTimeAsync(60_000);
      expect(token()).toBeUndefined();
      writeTokenStore(store, at({}));
      await vi.advanceTimersByTimeAsync(60_000);
      expect(token()).toBe("Bearer at");
      expect(fetchImpl).not.toHaveBeenCalled();
      stop();
    });

    it("does not take a file that cannot be read for a sign-out", async () => {
      const fetchImpl = vi.fn(async () => fresh());
      const { stop, token } = await start({ expiresAt: 100_000 }, fetchImpl);
      for (const text of ["{", "[]"]) {
        writeFileSync(store, text);
        await vi.advanceTimersByTimeAsync(45_000);
        expect(token()).toBe("Bearer at");
      }
      expect(fetchImpl).not.toHaveBeenCalled();
      writeTokenStore(store, at({ expiresAt: 100_000 }));
      await vi.advanceTimersByTimeAsync(70_000);
      expect(token()).toBe("Bearer fresh");
      stop();
      rmSync(store);
      mkdirSync(store);
      expect(() => readTokenStoreStrictly(store)).toThrow();
      expect(readTokenStore(store)).toEqual({});
    });

    it("starts no timer once it was stopped while it refreshed", async () => {
      let stop = () => {};
      const started = await start({ expiresAt: 62_000 }, async () => {
        stop();
        return fresh();
      });
      stop = started.stop;
      await vi.advanceTimersByTimeAsync(5_000);
      expect(readTokenStore(store)[URL].accessToken).toBe("fresh");
      expect(vi.getTimerCount()).toBe(0);
    });
  });

  it("looks after every login, and stop ends that", async () => {
    vi.useFakeTimers();
    writeTokenStore(store, {
      "https://a/": entry({ expiresAt: 10_000_000 }),
      "https://b/": entry({ refreshToken: "rt" }),
      "https://c/": entry({ refreshToken: "rt", expiresAt: 10_000_000 }),
    });
    const configs: McpServerConfig[] = ["a", "b", "c"].map((n) => ({ name: n, type: "http", url: `https://${n}/` }));
    const stop = await authorizeMcpServers(configs, { storePath: store, fetch: vi.fn(), now: () => 0 });
    expect(vi.getTimerCount()).toBe(3);
    stop();
    expect(vi.getTimerCount()).toBe(0);
  });

  it("uses the default store, fetch, clock and printer when given none", async () => {
    const xdg = process.env.XDG_CONFIG_HOME;
    process.env.XDG_CONFIG_HOME = dir;
    try {
      const stop = await authorizeMcpServers([]);
      stop();
    } finally {
      if (xdg === undefined) delete process.env.XDG_CONFIG_HOME;
      else process.env.XDG_CONFIG_HOME = xdg;
    }
  });
});

describe("logins at AgentRQ's shared workspace URL", () => {
  const W = "https://mcp.agentrq.com/mcp/workspace";
  const a: McpServerConfig = { name: "agentrq-a", type: "http", url: W, source: "/a/.mcp.json" };
  const b: McpServerConfig = { name: "agentrq-a", type: "http", url: W, source: "/b/.mcp.json" };
  const login = (accessToken: string, over: Partial<StoredMcpAuth> = {}): StoredMcpAuth => ({
    clientId: "cid",
    tokenEndpoint: "https://as/token",
    accessToken,
    ...over,
  });

  it("knows the shared URL by its path, on any host, and nothing else", () => {
    expect(isSharedWorkspaceUrl(W)).toBe(true);
    expect(isSharedWorkspaceUrl("http://localhost:3911/mcp/workspace/?token=t")).toBe(true);
    expect(isSharedWorkspaceUrl("https://mcp.d/mcp/0kAbc")).toBe(false);
    expect(isSharedWorkspaceUrl("https://mcp.d/mcp/workspaces")).toBe(false);
    expect(isSharedWorkspaceUrl("https://linear.app/mcp")).toBe(false);
    expect(isSharedWorkspaceUrl("not a url")).toBe(false);
  });

  it("keys a login there by URL, file and entry, and every other server by URL alone", () => {
    expect(loginKey(a)).toBe(JSON.stringify([W, "/a/.mcp.json", "agentrq-a"]));
    expect(loginKey(b)).not.toBe(loginKey(a));
    expect(loginKey({ ...a, name: "agentrq-b" })).not.toBe(loginKey(a));
    expect(loginKey({ name: "x", type: "http", url: W })).toBe(JSON.stringify([W, "", "x"]));
    expect(loginKey({ name: "linear", type: "http", url: "https://linear.app/mcp", source: "/a/.mcp.json" })).toBe("https://linear.app/mcp");
  });

  it("finds a login under its key only: never one an older gateway saved under the shared URL", () => {
    const own = login("own");
    const old = login("old");
    expect(storedLogin({ [loginKey(a)]: own, [W]: old }, a)).toEqual(own);
    expect(storedLogin({ [W]: old }, a)).toBeUndefined();
    expect(storedLogin({}, a)).toBeUndefined();
    const linear: McpServerConfig = { name: "linear", type: "http", url: "https://linear.app/mcp", source: "/a/.mcp.json" };
    expect(storedLogin({ "https://linear.app/mcp": old }, linear)).toEqual(old);
  });

  it("signs two workspaces in side by side, neither replacing the other", async () => {
    const s = await oauthServer();
    const tokens = ["token-a", "token-b"];
    s.calls.length = 0;
    const print = (lines: string[]) => (line: string) => {
      lines.push(line);
      if (/authorize/.test(line)) void fetch(browserFrom(lines).back);
    };
    try {
      const url = `${s.base}/mcp/workspace`;
      const wa = { ...a, url };
      const wb = { ...b, url };
      // The fake token endpoint always answers "at": each login is renamed as it lands.
      await mcpLogin(wa, { storePath: store, print: print([]), now: () => 0 });
      const first = readTokenStore(store);
      writeTokenStore(store, { [loginKey(wa)]: { ...first[loginKey(wa)], accessToken: tokens[0] } });
      await mcpLogin(wb, { storePath: store, print: print([]), now: () => 0 });
      const both = readTokenStore(store);
      expect(Object.keys(both).sort()).toEqual([loginKey(wa), loginKey(wb)].sort());
      expect(both[loginKey(wa)].accessToken).toBe(tokens[0]);
      expect(both[loginKey(wb)].accessToken).toBe("at");
      expect(both[url]).toBeUndefined();
    } finally {
      await s.close();
    }
  });

  it("hands each workspace its own token, refreshes and signs out only that one", async () => {
    writeTokenStore(store, {
      [loginKey(a)]: login("ta", { refreshToken: "ra", expiresAt: 1 }),
      [loginKey(b)]: login("tb"),
    });
    const configs = [{ ...a }, { ...b }];
    const fetchImpl = vi.fn(async () => new Response(JSON.stringify({ access_token: "ta2" }), { status: 200 }));
    const stop = await authorizeMcpServers(configs, { storePath: store, fetch: fetchImpl as any, now: () => 0 });
    stop();
    expect(configs[0].headers).toEqual({ Authorization: "Bearer ta2" });
    expect(configs[1].headers).toEqual({ Authorization: "Bearer tb" });
    expect(readTokenStore(store)[loginKey(b)].accessToken).toBe("tb");

    const print = vi.fn();
    await mcpLogout(a, { storePath: store, print });
    expect(Object.keys(readTokenStore(store))).toEqual([loginKey(b)]);
    expect(print).toHaveBeenLastCalledWith(expect.stringMatching(/Signed out of "agentrq-a"/));
  });

  it("hands no entry a login saved under the URL alone, says why, and leaves it in the file", async () => {
    const old = login("old", { refreshToken: "r", expiresAt: 1 });
    writeTokenStore(store, { [W]: old, "https://linear.app/mcp": login("lin") });
    const configs = [{ ...a }, { ...b }];
    const print = vi.fn();
    const fetchImpl = vi.fn(async () => new Response("", { status: 401 }));
    const stop = await authorizeMcpServers(configs, { storePath: store, fetch: fetchImpl as any, now: () => 0, print });
    stop();
    expect(configs.every((c) => c.headers === undefined)).toBe(true);
    expect(print).toHaveBeenCalledTimes(2);
    expect(print).toHaveBeenCalledWith(needsLoginMessage("agentrq-a", true));
    expect(needsLoginMessage("agentrq-a", true)).toMatch(/older acp-gateway.*every workspace shares that URL.*--mcp-login agentrq-a/);
    expect(needsLoginMessage("agentrq-a")).not.toMatch(/older/);
    // Nothing was refreshed or moved: the old login is still there for an older gateway.
    expect(readTokenStore(store)).toEqual({ [W]: old, "https://linear.app/mcp": login("lin") });
  });

  it("signing out removes a login saved under the URL alone too, and says so, leaving other entries and servers be", async () => {
    const linear = "https://linear.app/mcp";
    writeTokenStore(store, { [W]: login("old"), [loginKey(b)]: login("tb"), [linear]: login("lin") });
    const print = vi.fn();
    await mcpLogout(a, { storePath: store, print });
    expect(print).toHaveBeenLastCalledWith(expect.stringMatching(/Signed out of "agentrq-a"\. The login an older acp-gateway saved for its URL.*removed too/));
    expect(readTokenStore(store)).toEqual({ [loginKey(b)]: login("tb"), [linear]: login("lin") });
    await mcpLogout(b, { storePath: store, print });
    expect(print).toHaveBeenLastCalledWith('[mcp] Signed out of "agentrq-a".');
    expect(readTokenStore(store)).toEqual({ [linear]: login("lin") });
    await mcpLogout(a, { storePath: store, print });
    expect(print).toHaveBeenLastCalledWith(expect.stringMatching(/no saved login for "agentrq-a"/));
    // Away from the shared URL, a login under the URL is the entry's own: no "older" note.
    await mcpLogout({ name: "linear", type: "http", url: linear, source: "/a/.mcp.json" }, { storePath: store, print });
    expect(print).toHaveBeenLastCalledWith('[mcp] Signed out of "linear".');
    expect(readTokenStore(store)).toEqual({});
  });

  it("signs an entry in without touching a login saved under the URL alone", async () => {
    const s = await oauthServer();
    try {
      const wa = { ...a, url: `${s.base}/mcp/workspace` };
      writeTokenStore(store, { [wa.url]: login("old") });
      const lines: string[] = [];
      await mcpLogin(wa, {
        storePath: store,
        now: () => 0,
        print: (line) => {
          lines.push(line);
          if (/authorize/.test(line)) void fetch(browserFrom(lines).back);
        },
      });
      const saved = readTokenStore(store);
      expect(saved[wa.url]).toEqual(login("old"));
      expect(saved[loginKey(wa)].accessToken).toBe("at");
    } finally {
      await s.close();
    }
  });
});

const oauthModuleUrl = pathToFileURL(fileURLToPath(new URL("../mcpOAuth.ts", import.meta.url))).href;

/** Spawns a short-lived Node process and returns its exited (dead) PID. */
async function deadPid(): Promise<number> {
  const child = spawn(process.execPath, ["-e", ""]);
  const pid = child.pid!;
  await new Promise<void>((resolve, reject) => {
    child.on("error", reject);
    child.on("exit", () => resolve());
  });
  return pid;
}

describe("token store cross-process lock", () => {
  const entry = (accessToken: string, over: Partial<StoredMcpAuth> = {}): StoredMcpAuth => ({
    clientId: "cid",
    tokenEndpoint: "https://as/token",
    accessToken,
    ...over,
  });

  it("checks whether a PID is alive, including EPERM and invalid values", async () => {
    expect(isPidAlive(process.pid)).toBe(true);
    expect(isPidAlive(0)).toBe(false);
    expect(isPidAlive(-5)).toBe(false);
    expect(isPidAlive(1.5)).toBe(false);
    expect(isPidAlive(await deadPid())).toBe(false);

    const killSpy = vi.spyOn(process, "kill").mockImplementationOnce(() => {
      throw Object.assign(new Error("denied"), { code: "EPERM" });
    });
    try {
      expect(isPidAlive(1)).toBe(true);
    } finally {
      killSpy.mockRestore();
    }
  });

  it("creates 0700 dir and 0600 lock file, and always releases on return or error", async () => {
    const lockPath = tokenStoreLockPath(store);
    let insideMode = 0;
    let dirMode = 0;
    const result = await withTokenStoreLock(store, () => {
      expect(existsSync(lockPath)).toBe(true);
      const record = JSON.parse(readFileSync(lockPath, "utf-8"));
      expect(record.pid).toBe(process.pid);
      expect(typeof record.timestamp).toBe("number");
      if (process.platform !== "win32") {
        insideMode = statSync(lockPath).mode & 0o777;
        dirMode = statSync(join(dir, "nested")).mode & 0o777;
      }
      return "ok";
    });
    expect(result).toBe("ok");
    expect(existsSync(lockPath)).toBe(false);
    if (process.platform !== "win32") {
      expect(insideMode).toBe(0o600);
      expect(dirMode).toBe(0o700);
    }

    await expect(
      withTokenStoreLock(store, () => {
        throw new Error("boom");
      }),
    ).rejects.toThrow("boom");
    expect(existsSync(lockPath)).toBe(false);
    // Lock is truly released: a follow-up acquisition succeeds immediately.
    expect(await withTokenStoreLock(store, () => 42, { timeoutMs: 20, retryMs: 5 })).toBe(42);
  });

  it("recovers from a stale lock left by a dead process or past the stale window", async () => {
    const lockPath = tokenStoreLockPath(store);
    mkdirSync(join(dir, "nested"), { recursive: true, mode: 0o700 });

    // Case 1: dead PID with fresh timestamp.
    writeFileSync(lockPath, JSON.stringify({ pid: await deadPid(), timestamp: Date.now(), owner: "dead" }), { mode: 0o600 });
    expect(await withTokenStoreLock(store, () => "from-dead", { timeoutMs: 100, retryMs: 5 })).toBe("from-dead");
    expect(existsSync(lockPath)).toBe(false);

    // Case 2: live PID with timestamp past the stale window (including a legacy lock with no owner field).
    writeFileSync(lockPath, JSON.stringify({ pid: process.pid, timestamp: Date.now() - 60_000 }), { mode: 0o600 });
    expect(await withTokenStoreLock(store, () => "from-old", { staleMs: 1_000, timeoutMs: 100, retryMs: 5 })).toBe("from-old");
    expect(existsSync(lockPath)).toBe(false);

    // Case 3: corrupt/truncated lock file past the stale window (falls back to mtime).
    writeFileSync(lockPath, "{not-json", { mode: 0o600 });
    const past = new Date(Date.now() - 60_000);
    utimesSync(lockPath, past, past);
    expect(await withTokenStoreLock(store, () => "from-corrupt", { staleMs: 1_000, timeoutMs: 100, retryMs: 5 })).toBe("from-corrupt");
    expect(existsSync(lockPath)).toBe(false);

    // Case 4: freshly opened empty lock file (creator mid-write) is NOT stolen before staleMs.
    writeFileSync(lockPath, "", { mode: 0o600 });
    await expect(withTokenStoreLock(store, () => "nope", { staleMs: 10_000, timeoutMs: 30, retryMs: 5 })).rejects.toThrow(
      /Could not lock the MCP token store/,
    );
    expect(existsSync(lockPath)).toBe(true);
  });

  it("handles contended and stale .reclaim files during stale-lock recovery", async () => {
    const lockPath = tokenStoreLockPath(store);
    const reclaimPath = `${lockPath}.reclaim`;
    mkdirSync(join(dir, "nested"), { recursive: true, mode: 0o700 });
    const expiredPid = await deadPid();

    // Live .reclaim file prevents a second process from unlinking the lock; waiter times out cleanly.
    writeFileSync(lockPath, JSON.stringify({ pid: expiredPid, timestamp: Date.now(), owner: "dead" }), { mode: 0o600 });
    writeFileSync(reclaimPath, JSON.stringify({ pid: process.pid, timestamp: Date.now(), owner: "live-reclaimer" }), { mode: 0o600 });
    await expect(withTokenStoreLock(store, () => "nope", { staleMs: 10_000, timeoutMs: 35, retryMs: 5 })).rejects.toThrow(
      /Could not lock the MCP token store/,
    );
    expect(existsSync(lockPath)).toBe(true);

    // Stale .reclaim file (dead pid) is cleaned up and recovery succeeds.
    writeFileSync(reclaimPath, JSON.stringify({ pid: expiredPid, timestamp: Date.now(), owner: "dead-reclaimer" }), { mode: 0o600 });
    expect(await withTokenStoreLock(store, () => "recovered", { staleMs: 10_000, timeoutMs: 200, retryMs: 5 })).toBe("recovered");
    expect(existsSync(lockPath)).toBe(false);
    expect(existsSync(reclaimPath)).toBe(false);
  });

  it("waits on a held lock, times out clearly, and never deletes another owner's lock", async () => {
    const lockPath = tokenStoreLockPath(store);
    mkdirSync(join(dir, "nested"), { recursive: true, mode: 0o700 });
    writeFileSync(lockPath, JSON.stringify({ pid: process.pid, timestamp: Date.now(), owner: "other" }), { mode: 0o600 });

    await expect(withTokenStoreLock(store, () => "nope", { timeoutMs: 40, retryMs: 5 })).rejects.toThrow(
      `Could not lock the MCP token store (${store}) within 40 ms.`,
    );
    // Timed-out waiter leaves the live holder's lock untouched.
    expect(JSON.parse(readFileSync(lockPath, "utf-8")).owner).toBe("other");

    // Lock timeout propagates cleanly through authorizeMcpServers and mcpLogout.
    writeTokenStore(store, { "https://m/": entry("old", { refreshToken: "rt", expiresAt: 1 }) });
    const print = vi.fn();
    const fetchImpl = vi.fn(async () => new Response(JSON.stringify({ access_token: "fresh" })));
    await authorizeMcpServers([{ name: "m", type: "http", url: "https://m/" }], {
      storePath: store,
      fetch: fetchImpl as any,
      now: () => 10_000,
      print,
      lock: { timeoutMs: 25, retryMs: 5 },
    });
    expect(print).toHaveBeenCalledWith(expect.stringMatching(/Could not lock the MCP token store/));
    await expect(
      mcpLogout({ name: "m", type: "http", url: "https://m/" }, { storePath: store, lock: { timeoutMs: 25, retryMs: 5 } }),
    ).rejects.toThrow(/Could not lock the MCP token store/);

    // And through mcpLogin.
    const s = await oauthServer();
    try {
      const lines: string[] = [];
      await expect(
        mcpLogin(
          { name: "docs", type: "http", url: `${s.base}/mcp` },
          {
            storePath: store,
            now: () => 0,
            lock: { timeoutMs: 25, retryMs: 5 },
            print: (line) => {
              lines.push(line);
              if (/authorize/.test(line)) void fetch(browserFrom(lines).back);
            },
          },
        ),
      ).rejects.toThrow(/Could not lock the MCP token store/);
    } finally {
      await s.close();
    }

    // Release refuses to unlink a lock whose owner changed (e.g. after a stale takeover) or was already removed.
    rmSync(lockPath);
    await withTokenStoreLock(store, () => {
      writeFileSync(lockPath, JSON.stringify({ pid: process.pid, timestamp: Date.now(), owner: "new-owner" }), { mode: 0o600 });
    });
    expect(JSON.parse(readFileSync(lockPath, "utf-8")).owner).toBe("new-owner");

    rmSync(lockPath);
    await withTokenStoreLock(store, () => {
      rmSync(lockPath);
    });
    expect(existsSync(lockPath)).toBe(false);
  });

  it("re-reads the token store inside the lock after waiting for another writer", async () => {
    const urlA = "https://a.example/mcp";
    const urlB = "https://b.example/mcp";
    writeTokenStore(store, {
      [urlA]: entry("old-a", { refreshToken: "ra", expiresAt: 1 }),
      [urlB]: entry("old-b", { refreshToken: "rb", expiresAt: 1 }),
    });

    let releaseFirst!: () => void;
    let firstLocked!: () => void;
    const firstIsLocked = new Promise<void>((r) => (firstLocked = r));
    const firstDone = withTokenStoreLock(store, async () => {
      // Read before yielding so an unlocked concurrent writer would be clobbered when we write back.
      const cur = readTokenStore(store);
      firstLocked();
      await new Promise<void>((r) => (releaseFirst = r));
      cur[urlA] = entry("fresh-a", { refreshToken: "ra", expiresAt: 3_600_000 });
      writeTokenStore(store, cur);
    });
    await firstIsLocked;

    // Start refreshing B while A holds the lock: B's save must wait, then re-read A's update inside the lock.
    let refreshSettled = false;
    const refreshB = authorizeMcpServers([{ name: "b", type: "http", url: urlB }], {
      storePath: store,
      fetch: vi.fn(async () => new Response(JSON.stringify({ access_token: "fresh-b", expires_in: 3600 }))) as any,
      now: () => 10_000,
      lock: { timeoutMs: 2_000, retryMs: 5 },
    }).then((stop) => {
      refreshSettled = true;
      return stop;
    });
    await new Promise((r) => setTimeout(r, 25));
    expect(refreshSettled).toBe(false);
    releaseFirst();
    await firstDone;
    const stop = await refreshB;
    stop();

    const final = readTokenStore(store);
    expect(final[urlA].accessToken).toBe("fresh-a");
    expect(final[urlB].accessToken).toBe("fresh-b");

    // Same for mcpLogout: waits on a held lock, re-reads C's new entry, and deletes only B.
    const urlC = "https://c.example/mcp";
    let releaseSecond!: () => void;
    let secondLocked!: () => void;
    const secondIsLocked = new Promise<void>((r) => (secondLocked = r));
    const secondDone = withTokenStoreLock(store, async () => {
      const cur = readTokenStore(store);
      secondLocked();
      await new Promise<void>((r) => (releaseSecond = r));
      cur[urlC] = entry("fresh-c");
      writeTokenStore(store, cur);
    });
    await secondIsLocked;
    let logoutSettled = false;
    const logoutB = mcpLogout(
      { name: "b", type: "http", url: urlB },
      { storePath: store, print: () => {}, lock: { timeoutMs: 2_000, retryMs: 5 } },
    ).then(() => {
      logoutSettled = true;
    });
    await new Promise((r) => setTimeout(r, 25));
    expect(logoutSettled).toBe(false);
    releaseSecond();
    await Promise.all([secondDone, logoutB]);
    expect(Object.keys(readTokenStore(store)).sort()).toEqual([urlA, urlC].sort());
  });

  it("removes held locks on process exit", async () => {
    const lockPath = tokenStoreLockPath(store);

    // Real child process exits while holding the lock: exit handler cleans it up.
    const script = `
      import { withTokenStoreLock } from ${JSON.stringify(oauthModuleUrl)};
      await withTokenStoreLock(${JSON.stringify(store)}, () => {
        process.stdout.write("locked\\n");
        process.exit(0);
      });
    `;
    const child = spawn(process.execPath, ["--import", "tsx", "--input-type=module", "-e", script], {
      env: { ...process.env, NODE_ENV: "test" },
      stdio: ["ignore", "pipe", "pipe"],
    });
    let out = "";
    let err = "";
    child.stdout.on("data", (d) => (out += d));
    child.stderr.on("data", (d) => (err += d));
    const code = await new Promise<number | null>((resolve, reject) => {
      child.on("error", reject);
      child.on("exit", (c) => resolve(c));
    });
    expect(err).toBe("");
    expect(code).toBe(0);
    expect(out.trim()).toBe("locked");
    expect(existsSync(lockPath)).toBe(false);

    // Also verify the in-process exit listener cleans up and detaches without firing unrelated exit listeners.
    const beforeListeners = process.listeners("exit");
    await withTokenStoreLock(store, () => {
      expect(existsSync(lockPath)).toBe(true);
      const added = process.listeners("exit").filter((l) => !beforeListeners.includes(l));
      expect(added).toHaveLength(1);
      (added[0] as (code: number) => void)(0);
      expect(existsSync(lockPath)).toBe(false);
    });
    expect(process.listenerCount("exit")).toBe(beforeListeners.length);
  });

  it("bounds repeated stale-lock reclaims by timeoutMs and serializes concurrent same-process callers", async () => {
    const lockPath = tokenStoreLockPath(store);
    mkdirSync(join(dir, "nested"), { recursive: true, mode: 0o700 });

    // Simulate a racing process that immediately recreates a stale lock after each reclaim:
    // the second reclaim must fall through to the deadline check and sleep rather than spin forever.
    writeFileSync(lockPath, JSON.stringify({ pid: 999999, timestamp: Date.now(), owner: "stale-0" }), { mode: 0o600 });
    let clock = 1000;
    let seq = 0;
    await expect(
      withTokenStoreLock(store, () => "nope", {
        timeoutMs: 20,
        staleMs: 100,
        retryMs: 5,
        now: () => {
          clock += 10;
          if (!existsSync(lockPath)) {
            writeFileSync(lockPath, JSON.stringify({ pid: 999999, timestamp: clock, owner: `stale-${++seq}` }), { mode: 0o600 });
          }
          return clock;
        },
        isPidAlive: () => false,
      }),
    ).rejects.toThrow(/Could not lock the MCP token store/);
    rmSync(lockPath, { force: true });

    // Same-process concurrent callers on the same file never overlap inside the critical section.
    let active = 0;
    let maxActive = 0;
    await Promise.all(
      Array.from({ length: 5 }, (_, i) =>
        withTokenStoreLock(
          store,
          async () => {
            active++;
            maxActive = Math.max(maxActive, active);
            await new Promise((r) => setTimeout(r, 5));
            active--;
            return i;
          },
          { timeoutMs: 2_000, retryMs: 2 },
        ),
      ),
    );
    expect(maxActive).toBe(1);
  });

  it("propagates non-EEXIST lock errors instead of retrying until timeout", async () => {
    if (process.platform === "win32" || process.getuid?.() === 0) return;
    const lockedDir = join(dir, "readonly");
    const lockedStore = join(lockedDir, "mcp-oauth.json");
    const lockPath = tokenStoreLockPath(lockedStore);
    mkdirSync(lockedDir, { recursive: true, mode: 0o700 });
    chmodSync(lockedDir, 0o500);
    try {
      await expect(withTokenStoreLock(lockedStore, () => "nope", { timeoutMs: 2_000, retryMs: 5 })).rejects.toThrow(/EACCES|EPERM/);
    } finally {
      chmodSync(lockedDir, 0o700);
    }

    // Same for non-EEXIST while trying to create the .reclaim file.
    writeFileSync(lockPath, JSON.stringify({ pid: await deadPid(), timestamp: Date.now(), owner: "dead" }), { mode: 0o600 });
    chmodSync(lockedDir, 0o500);
    try {
      await expect(withTokenStoreLock(lockedStore, () => "nope", { timeoutMs: 2_000, retryMs: 5 })).rejects.toThrow(/EACCES|EPERM/);
    } finally {
      chmodSync(lockedDir, 0o700);
    }
  });

  it("handles a lock file disappearing mid-staleness check and tracks multiple held locks cleanly", async () => {
    const lockPath = tokenStoreLockPath(store);
    mkdirSync(join(dir, "nested"), { recursive: true, mode: 0o700 });

    // Lock disappears right before isLockStale reads it (inside tryReclaimStaleLock).
    writeFileSync(lockPath, JSON.stringify({ pid: 999999, timestamp: Date.now(), owner: "gone" }), { mode: 0o600 });
    let aliveCalls = 0;
    const res1 = await withTokenStoreLock(store, () => "vanished-before-read", {
      timeoutMs: 1_000,
      retryMs: 5,
      isPidAlive: () => {
        aliveCalls++;
        if (aliveCalls === 1) rmSync(lockPath, { force: true });
        return false;
      },
    });
    expect(res1).toBe("vanished-before-read");

    // Lock (legacy, no owner) disappears right after inspectStaleLock returns stale, so unlinkQuietly sees ENOENT.
    writeFileSync(lockPath, JSON.stringify({ pid: 999999, timestamp: Date.now() }), { mode: 0o600 });
    let aliveCalls2 = 0;
    const res2 = await withTokenStoreLock(store, () => "vanished-before-unlink", {
      timeoutMs: 1_000,
      retryMs: 5,
      isPidAlive: () => {
        aliveCalls2++;
        if (aliveCalls2 === 2) rmSync(lockPath, { force: true });
        return false;
      },
    });
    expect(res2).toBe("vanished-before-unlink");

    // Holding two locks on different stores simultaneously shares one exit listener until both release.
    const store2 = join(dir, "nested", "other-oauth.json");
    const listenersBefore = process.listenerCount("exit");
    await withTokenStoreLock(store, async () => {
      expect(process.listenerCount("exit")).toBe(listenersBefore + 1);
      await withTokenStoreLock(store2, () => {
        expect(process.listenerCount("exit")).toBe(listenersBefore + 1);
      });
      expect(process.listenerCount("exit")).toBe(listenersBefore + 1);
    });
    expect(process.listenerCount("exit")).toBe(listenersBefore);
  });

  it("keeps every refreshed entry when two real child processes refresh concurrently in a loop", async () => {
    const rounds = 40;
    const initial: Record<string, StoredMcpAuth> = {};
    for (let i = 0; i < rounds; i++) {
      initial[`https://a.example/${i}`] = entry("old", { refreshToken: `ra-${i}`, expiresAt: 1 });
      initial[`https://b.example/${i}`] = entry("old", { refreshToken: `rb-${i}`, expiresAt: 1 });
    }
    writeTokenStore(store, initial);

    const workerCode = `
      import { authorizeMcpServers } from ${JSON.stringify(oauthModuleUrl)};
      const [storePath, prefix, roundsStr] = process.argv.slice(1);
      const rounds = Number(roundsStr);
      process.stdout.write("ready\\n");
      await new Promise((resolve) => process.stdin.once("data", resolve));
      process.stdin.pause();
      for (let i = 0; i < rounds; i++) {
        const url = \`https://\${prefix}.example/\${i}\`;
        const stop = await authorizeMcpServers(
          [{ name: \`\${prefix}-\${i}\`, type: "http", url }],
          {
            storePath,
            now: () => 10_000,
            fetch: async () =>
              new Response(
                JSON.stringify({ access_token: \`fresh-\${prefix}-\${i}\`, refresh_token: \`r-\${prefix}-\${i}\`, expires_in: 3600 }),
                { status: 200, headers: { "content-type": "application/json" } },
              ),
          },
        );
        stop();
      }
    `;
    const spawnWorker = (prefix: string) => {
      const child = spawn(
        process.execPath,
        ["--import", "tsx", "--input-type=module", "-e", workerCode, store, prefix, String(rounds)],
        { env: { ...process.env, NODE_ENV: "test" }, stdio: ["pipe", "pipe", "pipe"] },
      );
      let stderr = "";
      child.stderr.on("data", (d) => (stderr += d));
      const ready = new Promise<void>((resolve, reject) => {
        let out = "";
        child.stdout.on("data", (d) => {
          out += d;
          if (out.includes("ready")) resolve();
        });
        child.on("error", reject);
        child.on("exit", (code) => {
          if (!out.includes("ready")) reject(new Error(`worker ${prefix} exited early (${code}): ${stderr}`));
        });
      });
      const done = new Promise<void>((resolve, reject) => {
        child.on("exit", (code) => {
          if (code === 0) resolve();
          else reject(new Error(`worker ${prefix} failed (${code}): ${stderr}`));
        });
      });
      return { child, ready, done };
    };

    const a = spawnWorker("a");
    const b = spawnWorker("b");
    await Promise.all([a.ready, b.ready]);
    a.child.stdin.end("go\n");
    b.child.stdin.end("go\n");
    await Promise.all([a.done, b.done]);

    const final = readTokenStore(store);
    for (let i = 0; i < rounds; i++) {
      expect(final[`https://a.example/${i}`]?.accessToken).toBe(`fresh-a-${i}`);
      expect(final[`https://b.example/${i}`]?.accessToken).toBe(`fresh-b-${i}`);
    }
    expect(existsSync(tokenStoreLockPath(store))).toBe(false);
  }, 20_000);
});
