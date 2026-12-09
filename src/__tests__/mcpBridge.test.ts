import { describe, it, expect, vi } from "vitest";
import { PassThrough } from "node:stream";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { bridgeConfigFromEnv, bridgeMain, readSse, runBridge, type BridgeConfig } from "../mcpBridge.js";

const enc = new TextEncoder();

/** A body that arrives in the given chunks. */
function body(...chunks: string[]): ReadableStream<Uint8Array> {
  return new ReadableStream({
    start(c) {
      for (const ch of chunks) c.enqueue(enc.encode(ch));
      c.close();
    },
  });
}

function sseResponse(text: string, headers: Record<string, string> = {}): Response {
  return new Response(body(text), { status: 200, headers: { "content-type": "text/event-stream", ...headers } });
}

function jsonResponse(value: unknown, headers: Record<string, string> = {}, status = 200): Response {
  return new Response(JSON.stringify(value), { status, headers: { "content-type": "application/json", ...headers } });
}

interface Call {
  url: string;
  method: string;
  headers: Record<string, string>;
  body?: string;
}

/** Runs the bridge over the given stdin lines, answering each fetch with `answer`. */
async function run(cfg: BridgeConfig, lines: string[], answer: (c: Call, n: number) => Response | Promise<Response>) {
  const calls: Call[] = [];
  const fetchImpl = vi.fn(async (url: any, init: any = {}) => {
    const c: Call = { url: String(url), method: init.method ?? "GET", headers: { ...(init.headers ?? {}) }, body: init.body };
    calls.push(c);
    return answer(c, calls.length - 1);
  });
  const input = new PassThrough();
  const output = new PassThrough();
  let out = "";
  output.on("data", (d) => (out += d));
  const logs: string[] = [];
  const done = runBridge(cfg, { fetch: fetchImpl as any, input, output, log: (l) => logs.push(l) });
  for (const l of lines) input.write(l + "\n");
  input.end();
  await done;
  const written = out.split("\n").filter(Boolean).map((l) => JSON.parse(l));
  return { calls, written, logs };
}

const http: BridgeConfig = { url: "http://srv/mcp", transport: "http", headers: { Authorization: "Bearer t" } };
const init = JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} });
const initialized = JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" });
const list = JSON.stringify({ jsonrpc: "2.0", id: 2, method: "tools/list" });

describe("bridgeConfigFromEnv", () => {
  it("reads the server from the environment", () => {
    expect(
      bridgeConfigFromEnv({
        ACP_GATEWAY_BRIDGE_URL: "http://x",
        ACP_GATEWAY_BRIDGE_TRANSPORT: "sse",
        ACP_GATEWAY_BRIDGE_HEADERS: '{"Authorization":"Bearer t","N":1}',
        ACP_GATEWAY_BRIDGE_TOKENS: "/t.json",
      }),
    ).toEqual({ url: "http://x", transport: "sse", headers: { Authorization: "Bearer t", N: "1" }, tokenStore: "/t.json" });
    expect(bridgeConfigFromEnv({ ACP_GATEWAY_BRIDGE_URL: "http://x" })).toEqual({
      url: "http://x",
      transport: "http",
      headers: {},
      tokenStore: undefined,
    });
  });

  it("says why it cannot start", () => {
    expect(bridgeConfigFromEnv({})).toContain("ACP_GATEWAY_BRIDGE_URL is not set");
    expect(bridgeConfigFromEnv({ ACP_GATEWAY_BRIDGE_URL: "x", ACP_GATEWAY_BRIDGE_HEADERS: "[1]" })).toContain("not a JSON object");
    expect(bridgeConfigFromEnv({ ACP_GATEWAY_BRIDGE_URL: "x", ACP_GATEWAY_BRIDGE_HEADERS: "{" })).toContain("not a JSON object");
  });
});

describe("readSse", () => {
  it("joins data lines, skips comments, and splits events across chunks", async () => {
    const msgs: string[] = [];
    const endpoints: string[] = [];
    await readSse(
      body(": hi\r\nevent: endpoint\r\ndata: /post?s=1\r\n\r\n", "data: {\"a\":", "1}\ndata\n\nid: 7\n", "\ndata: {\"b\":2}"),
      (m) => msgs.push(m),
      (e) => endpoints.push(e),
    );
    expect(endpoints).toEqual(["/post?s=1"]);
    expect(msgs).toEqual(['{"a":1}\n', '{"b":2}']);
  });

  it("ignores endpoint events without a handler", async () => {
    const msgs: string[] = [];
    await readSse(body("event: endpoint\ndata: /p\n\n"), (m) => msgs.push(m));
    expect(msgs).toEqual([]);
  });
});

describe("runBridge over streamable HTTP", () => {
  it("relays requests with the session id and protocol version, opens the listener, and ends the session", async () => {
    const { calls, written } = await run(http, [init, initialized, list, "  "], (c) => {
      if (c.method === "GET") return sseResponse('data: {"jsonrpc":"2.0","method":"notifications/tools/list_changed"}\n\n');
      if (c.method === "DELETE") return new Response(null, { status: 200 });
      const m = JSON.parse(c.body!);
      if (m.method === "initialize")
        return jsonResponse({ jsonrpc: "2.0", id: 1, result: { protocolVersion: "2025-06-18" } }, { "mcp-session-id": "S1" });
      if (m.method === "notifications/initialized") return new Response(null, { status: 202 });
      return sseResponse(`event: message\ndata: ${JSON.stringify({ jsonrpc: "2.0", id: 2, result: { tools: [] } })}\n\n`);
    });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 1, result: { protocolVersion: "2025-06-18" } });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 2, result: { tools: [] } });
    const post = calls.find((c) => c.body === list)!;
    expect(post.headers).toMatchObject({
      Authorization: "Bearer t",
      "Mcp-Session-Id": "S1",
      "MCP-Protocol-Version": "2025-06-18",
      Accept: "application/json, text/event-stream",
    });
    expect(calls.some((c) => c.method === "GET" && c.headers.Accept === "text/event-stream")).toBe(true);
    expect(calls.at(-1)).toMatchObject({ method: "DELETE", headers: { "Mcp-Session-Id": "S1" } });
  });

  it("splits a batch answer into lines and keeps no session when the server names none", async () => {
    const { calls, written } = await run(http, [list], () =>
      jsonResponse([{ jsonrpc: "2.0", id: 2, result: {} }, { jsonrpc: "2.0", id: 3, result: {} }]),
    );
    expect(written.map((m) => m.id)).toEqual([2, 3]);
    expect(calls.map((c) => c.method)).toEqual(["POST"]);
  });

  it("a listener the server refuses, or that fails, changes nothing", async () => {
    for (const listener of [() => new Response(null, { status: 405 }), () => Promise.reject(new Error("down"))]) {
      const { written } = await run(http, [initialized], (c) => (c.method === "GET" ? listener() : new Response(null, { status: 202 })));
      expect(written).toEqual([]);
    }
  });

  it("answers a request the server fails with an error, and passes on an error the server wrote", async () => {
    const { written, logs } = await run(http, [list, init, initialized, "not json"], (c, n) => {
      const m = JSON.parse(c.body!);
      if (m.method === "tools/list") return new Response("nope", { status: 500 });
      if (m.method === "initialize")
        return jsonResponse({ jsonrpc: "2.0", id: 1, error: { code: -32022, message: "bad version" } }, {}, 400);
      return new Response("", { status: 400 });
    });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 2, error: { code: -32603, message: "http://srv/mcp answered HTTP 500: nope" } });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 1, error: { code: -32022, message: "bad version" } });
    // A notification has no one to answer: it is only logged.
    expect(written).toHaveLength(2);
    expect(logs).toContain("[mcp-bridge] http://srv/mcp answered HTTP 400");
    expect(logs).toContain("[mcp-bridge] Dropped a line that is not JSON.");
  });

  it("answers a request it cannot deliver at all", async () => {
    const { written } = await run(http, [list], () => Promise.reject(new Error("ECONNREFUSED")));
    expect(written).toEqual([{ jsonrpc: "2.0", id: 2, error: { code: -32603, message: "Could not reach http://srv/mcp: ECONNREFUSED" } }]);
  });

  it("uses the --mcp-login token saved for this server, read again for every request", async () => {
    const dir = mkdtempSync(path.join(tmpdir(), "bridge-"));
    const store = path.join(dir, "tokens.json");
    writeFileSync(store, JSON.stringify({ "http://srv/mcp": { accessToken: "fresh" } }));
    const { calls } = await run({ ...http, tokenStore: store }, [list], () => jsonResponse({ jsonrpc: "2.0", id: 2, result: {} }));
    expect(calls[0].headers.Authorization).toBe("Bearer fresh");
    const other = await run({ ...http, tokenStore: path.join(dir, "missing.json") }, [list], () =>
      jsonResponse({ jsonrpc: "2.0", id: 2, result: {} }),
    );
    expect(other.calls[0].headers.Authorization).toBe("Bearer t");
  });

  it("an answer with no content type is read as JSON, and an empty one writes nothing", async () => {
    const { written } = await run(http, [list, init], (c) =>
      JSON.parse(c.body!).id === 2
        ? new Response(JSON.stringify({ jsonrpc: "2.0", id: 2, result: {} }), { status: 200 })
        : new Response("", { status: 200 }),
    );
    expect(written).toEqual([{ jsonrpc: "2.0", id: 2, result: {} }]);
  });
});

describe("runBridge when things fail on the way", () => {
  it("logs to stderr by default; an unreadable error body and a failed session end change nothing", async () => {
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const input = new PassThrough();
    const output = new PassThrough();
    let out = "";
    output.on("data", (d) => (out += d));
    const broken = new ReadableStream({ start: (c) => c.error(new Error("reset")) });
    const fetchImpl = vi.fn(async (_url: any, init: any = {}) => {
      if (init.method === "DELETE") throw new Error("gone");
      if (init.method === "GET") return new Response(null, { status: 405 });
      return JSON.parse(init.body).id === 1
        ? jsonResponse({ jsonrpc: "2.0", id: 1, result: {} }, { "mcp-session-id": "S" })
        : new Response(broken, { status: 502 });
    });
    const done = runBridge(http, { fetch: fetchImpl as any, input, output });
    input.write(init + "\n" + list + "\n");
    input.end();
    await done;
    expect(out.trim().split("\n").map((l) => JSON.parse(l).id)).toEqual([1, 2]);
    expect(errorSpy.mock.calls.flat().join("\n")).toContain("[mcp-bridge] http://srv/mcp answered HTTP 502");
    expect(fetchImpl.mock.calls.at(-1)![1].method).toBe("DELETE");
    errorSpy.mockRestore();
  });
});

describe("runBridge over the sse transport", () => {
  const sse: BridgeConfig = { url: "http://srv/sse", transport: "sse", headers: {} };

  it("posts where the event stream says, and relays answers from the stream", async () => {
    const { calls, written } = await run(sse, [list], (c) => {
      if (c.method === "GET") {
        return new Response(
          new ReadableStream({
            start(ctl) {
              ctl.enqueue(enc.encode("event: endpoint\ndata: /messages?session=9\n\n"));
              setTimeout(() => {
                ctl.enqueue(enc.encode(`data: ${JSON.stringify({ jsonrpc: "2.0", id: 2, result: { ok: true } })}\n\n`));
                ctl.close();
              }, 5);
            },
          }),
          { status: 200, headers: { "content-type": "text/event-stream" } },
        );
      }
      return new Response(null, { status: 202 });
    });
    expect(calls[1]).toMatchObject({ url: "http://srv/messages?session=9", method: "POST" });
    expect(written).toEqual([{ jsonrpc: "2.0", id: 2, result: { ok: true } }]);
    // The legacy transport has no session to end.
    expect(calls.some((c) => c.method === "DELETE")).toBe(false);
  });

  it("answers requests when the stream never names an endpoint, or cannot be opened", async () => {
    const cases: (() => Response | Promise<Response>)[] = [
      () => sseResponse("data: hello\n\n"),
      () => new Response(null, { status: 401 }),
      () => Promise.reject(new Error("down")),
    ];
    const reasons: string[] = [];
    for (const open of cases) {
      const { written } = await run(sse, [list], (c) => (c.method === "GET" ? open() : new Response(null, { status: 202 })));
      reasons.push(written.at(-1).error.message);
    }
    expect(reasons).toEqual([
      "Could not reach http://srv/sse: the server closed its event stream before naming an endpoint",
      "Could not reach http://srv/sse: the server answered 401",
      "Could not reach http://srv/sse: down",
    ]);
  });
});

describe("bridgeMain", () => {
  it("runs the bridge, or says why it cannot", async () => {
    const runFn = vi.fn(async () => {});
    const exit = vi.fn();
    await bridgeMain({ ACP_GATEWAY_BRIDGE_URL: "http://x" }, runFn, exit);
    expect(runFn).toHaveBeenCalledWith({ url: "http://x", transport: "http", headers: {}, tokenStore: undefined });
    expect(exit).toHaveBeenCalledWith(0);
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    await bridgeMain({}, runFn, exit);
    expect(exit).toHaveBeenLastCalledWith(1);
    expect(errorSpy.mock.calls.flat().join("")).toContain("ACP_GATEWAY_BRIDGE_URL is not set");
    errorSpy.mockRestore();
  });
});
