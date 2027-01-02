import { describe, it, expect, vi } from "vitest";
import { PassThrough } from "node:stream";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { bridgeConfigFromEnv, endpointOf, bridgeMain, readSse, runBridge, type BridgeConfig } from "../mcpBridge.js";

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
        ACP_GATEWAY_BRIDGE_TOKEN_KEY: "k",
      }),
    ).toEqual({ url: "http://x", transport: "sse", headers: { Authorization: "Bearer t", N: "1" }, tokenStore: "/t.json", tokenKey: "k" });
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
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 2, error: { code: -32603, message: "http://srv answered HTTP 500: nope" } });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 1, error: { code: -32022, message: "bad version" } });
    // A notification has no one to answer: it is only logged.
    expect(written).toHaveLength(2);
    expect(logs).toContain("[mcp-bridge] http://srv answered HTTP 400");
    expect(logs).toContain("[mcp-bridge] Dropped a line that is not JSON.");
  });

  it("answers a request it cannot deliver at all", async () => {
    const { written } = await run(http, [list], () => Promise.reject(new Error("ECONNREFUSED")));
    expect(written).toEqual([{ jsonrpc: "2.0", id: 2, error: { code: -32603, message: "Could not reach http://srv: ECONNREFUSED" } }]);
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

  it("reads the login under the key it was given, never the URL's, and under the URL with no key", async () => {
    const dir = mkdtempSync(path.join(tmpdir(), "bridge-"));
    const store = path.join(dir, "tokens.json");
    writeFileSync(store, JSON.stringify({ k1: { accessToken: "one" }, "http://srv/mcp": { accessToken: "url" } }));
    const ok = () => jsonResponse({ jsonrpc: "2.0", id: 2, result: {} });
    expect((await run({ ...http, tokenStore: store, tokenKey: "k1" }, [list], ok)).calls[0].headers.Authorization).toBe("Bearer one");
    expect((await run({ ...http, tokenStore: store, tokenKey: "k2" }, [list], ok)).calls[0].headers.Authorization).toBeUndefined();
    expect((await run({ ...http, tokenStore: store }, [list], ok)).calls[0].headers.Authorization).toBe("Bearer url");
  });

  it("keeps the token it was given while the file cannot be read, or has only one that ran out", async () => {
    const store = path.join(mkdtempSync(path.join(tmpdir(), "bridge-")), "tokens.json");
    const ok = () => jsonResponse({ jsonrpc: "2.0", id: 2, result: {} });
    const sent = async (text: string, headers = http.headers) => {
      writeFileSync(store, text);
      return (await run({ ...http, headers, tokenStore: store }, [list], ok)).calls[0].headers.Authorization;
    };
    const saved = (expiresAt: number) => JSON.stringify({ "http://srv/mcp": { accessToken: "saved", expiresAt } });
    expect(await sent("{")).toBe("Bearer t");
    expect(await sent("[]")).toBe("Bearer t");
    expect(await sent(saved(1))).toBe("Bearer t");
    expect(await sent(saved(1), {})).toBe("Bearer saved");
    expect(await sent(saved(Date.now() + 60_000))).toBe("Bearer saved");
  });

  it("an answer with no content type is read as JSON, and an empty one is an error", async () => {
    const { written } = await run(http, [list, init], (c) =>
      JSON.parse(c.body!).id === 2
        ? new Response(JSON.stringify({ jsonrpc: "2.0", id: 2, result: {} }), { status: 200 })
        : new Response("", { status: 200 }),
    );
    expect(written).toEqual([
      { jsonrpc: "2.0", id: 2, result: {} },
      { jsonrpc: "2.0", id: 1, error: { code: -32603, message: "http://srv broke off its answer" } },
    ]);
  });
});

describe("runBridge when an answer or a stream breaks off", () => {
  const reply = { jsonrpc: "2.0", id: 2, result: { ok: true } };
  /** A stream that sends `text` and then fails. */
  const broken = (text: string) => {
    let sent = false;
    return new Response(
      new ReadableStream({
        pull(c) {
          if (sent) return c.error(new Error("reset"));
          sent = true;
          c.enqueue(enc.encode(text));
        },
      }),
      { status: 200, headers: { "content-type": "text/event-stream" } },
    );
  };

  it("answers a call whose answer breaks off with an error, and goes on", async () => {
    const { written } = await run(http, [list, list.replace('"id":2', '"id":3')], (c) =>
      JSON.parse(c.body!).id === 2 ? broken('data: {"json') : jsonResponse({ jsonrpc: "2.0", id: 3, result: {} }),
    );
    expect(written.find((w) => w.id === 2).error.message).toBe("http://srv broke off its answer: reset");
    expect(written.find((w) => w.id === 3).result).toEqual({});
  });

  it("shows no URL's query, user or password, and answers by id an error that names none", async () => {
    const error = { jsonrpc: "2.0", id: null, error: { code: -32000, message: "Bad Request" } };
    const secret = { ...http, url: "http://me:pw@srv/mcp?token=secret#x" };
    const { written, logs } = await run(secret, [list], () => jsonResponse(error, {}, 400));
    expect(written).toHaveLength(1);
    expect(written[0]).toMatchObject({ id: 2, error: { code: -32603 } });
    expect(written[0].error.message).toContain("http://srv answered HTTP 400");
    expect(logs.join()).not.toMatch(/secret|pw/);
    const odd = await run({ ...http, url: "no url" }, [list], () => Promise.reject(new Error("bad")));
    expect(odd.written[0].error.message).toBe("Could not reach the server: bad");
  });

  it("asks for an answer the server puts off, from where it was", async () => {
    let gets = 0;
    const { calls, written } = await run(http, [list], (c) => {
      if (c.method === "POST") return sseResponse("id: 1\nretry: 1\ndata:\n\n");
      gets++;
      if (gets === 1) return new Response("", { status: 503 });
      if (gets === 2) throw new Error("down");
      // The id of an event that breaks off does not count.
      if (gets === 3) return broken("id: 2\ndata:\n\nid: 3\ndata: {");
      return sseResponse(`data: ${JSON.stringify(reply)}\n\n`);
    });
    expect(written).toEqual([reply]);
    expect(calls.filter((c) => c.method === "GET").map((c) => c.headers["Last-Event-ID"])).toEqual(["1", "1", "1", "2"]);
  });

  it("asks for a slow answer until it is there, and not for one that is not wanted", async () => {
    let gets = 0;
    const slow = await run(http, [list], (c) => {
      if (c.method === "POST") return sseResponse("id: 1\nretry: 1\ndata:\n\n");
      if (++gets === 2) return new Response("", { status: 429 });
      return sseResponse(gets < 8 ? "" : `data: ${JSON.stringify(reply)}\n\n`);
    });
    expect(slow.written).toEqual([reply]);
    const cancel = JSON.stringify({ jsonrpc: "2.0", method: "notifications/cancelled", params: { requestId: 2 } });
    const { calls, written } = await run(http, [list, cancel], (c) => {
      if (c.method === "POST" && JSON.parse(c.body!).id === 2) return sseResponse("id: 1\nretry: 1\ndata:\n\n");
      return new Response(null, { status: 202 });
    });
    expect(written).toEqual([]);
    expect(calls.some((c) => c.method === "GET")).toBe(false);
    // One that is cancelled while it is asked for is not answered either.
    const late = await run(http, [list, JSON.stringify({ method: "notifications/cancelled" })], (c) =>
      c.method === "POST" ? broken("data: {") : sseResponse(""),
    );
    expect(late.written).toHaveLength(1);
  });

  it("does not wait for the end of a stream that has answered", async () => {
    const left = vi.fn();
    const open = (value: unknown, headers = {}) =>
      new Response(
        new ReadableStream({
          start: (c) => c.enqueue(enc.encode(`data: ${JSON.stringify(value)}\n\n`)),
          cancel: left,
        }),
        { status: 200, headers: { "content-type": "text/event-stream", ...headers } },
      );
    expect((await run(http, [list], () => open(reply))).written).toEqual([reply]);
    expect(left).toHaveBeenCalledTimes(1);
    // Nor does a session that replaces a lost one.
    let inits = 0;
    const { written } = await run(http, [init, list], (c) => {
      if (c.method === "DELETE") return new Response(null);
      if (JSON.parse(c.body!).id === 1) {
        return open({ jsonrpc: "2.0", id: 1, result: { protocolVersion: "v" } }, { "mcp-session-id": `s${++inits}` });
      }
      return c.headers["Mcp-Session-Id"] === "s1" ? new Response("gone", { status: 404 }) : jsonResponse(reply);
    });
    expect(written.at(-1)).toEqual(reply);
    expect(left).toHaveBeenCalledTimes(3);
  });

  it("has an event that was cut off come again", async () => {
    const { calls, written } = await run(http, [list], (c) =>
      c.method === "POST"
        ? sseResponse('id: 1\nretry: 1\ndata:\n\nid: 2\ndata: {"json')
        : sseResponse(`data: ${JSON.stringify(reply)}\n\n`),
    );
    expect(written).toEqual([reply]);
    expect(calls[1].headers["Last-Event-ID"]).toBe("1");
  });

  it("answers each call of a batch that is refused, and drops a line that says nothing", async () => {
    const batch = `[${list},${list.replace('"id":2', '"id":3')},${initialized}]`;
    const own = { jsonrpc: "2.0", id: 3, error: { code: -1, message: "no" } };
    const { written } = await run(http, [batch], () => jsonResponse([own, { ...own, id: 9 }], {}, 400));
    expect(written[0]).toEqual(own);
    expect(written).toHaveLength(2);
    expect(written[1]).toMatchObject({ id: 2, error: { code: -32603 } });
    expect((await run(http, ["null"], () => new Response(null, { status: 202 }))).written).toEqual([]);
  });

  it("shows no address that fetch names in its errors", async () => {
    const secret = { ...http, url: "http://me:pw@srv/mcp?token=secret" };
    const { written, logs } = await run(secret, [list], (c) => Promise.reject(new TypeError(`No credentials: ${c.url}`)));
    expect(written[0].error.message).toBe("Could not reach http://srv: No credentials: http://srv");
    expect(logs.join()).not.toMatch(/secret|pw/);
  });

  it("does not wait for ever for answers once the agent says no more", async () => {
    vi.resetModules();
    const timers = { setTimeout: vi.fn(async () => {}) };
    vi.doMock("node:timers/promises", () => timers);
    try {
      const { runBridge: again } = await import("../mcpBridge.js");
      const input = new PassThrough();
      input.end(list + "\n");
      await again(http, { fetch: () => new Promise(() => {}), input, output: new PassThrough(), log: () => {} });
      expect(timers.setTimeout).toHaveBeenCalledWith(300_000, undefined, expect.anything());
    } finally {
      vi.doUnmock("node:timers/promises");
    }
  });

  it("asks again when the server has not noticed the break, and not for ever", async () => {
    let gets = 0;
    const put = () => sseResponse("id: 1\nretry: 1\ndata:\n\n");
    const { written } = await run(http, [list], (c) => {
      if (c.method === "POST") return put();
      return ++gets === 1 ? new Response("", { status: 409 }) : sseResponse(`data: ${JSON.stringify(reply)}\n\n`);
    });
    expect(written).toEqual([reply]);
    vi.useFakeTimers({ toFake: ["Date"] });
    try {
      const never = await run(http, [list], (c) => {
        vi.setSystemTime(Date.now() + 1_500_000);
        return c.method === "POST" ? put() : sseResponse("");
      });
      expect(never.written[0].error.message).toBe("http://srv broke off its answer");
      expect(never.calls.filter((c) => c.method === "GET")).toHaveLength(3);
    } finally {
      vi.useRealTimers();
    }
  });

  it("has a whole message that was cut off come once", async () => {
    const news = { jsonrpc: "2.0", id: 9, method: "sampling/createMessage" };
    const event = `id: 2\ndata: ${JSON.stringify(news)}\n`;
    const { calls, written } = await run(http, [list], (c) =>
      c.method === "POST"
        ? sseResponse(`id: 1\nretry: 1\ndata:\n\n${event}`)
        : sseResponse(`data: ${JSON.stringify(reply)}\n\n`),
    );
    expect(written).toEqual([news, reply]);
    expect(calls[1].headers["Last-Event-ID"]).toBe("2");
    // An id that was cut short is none.
    const short = await run(http, [list], (c) =>
      c.method === "POST"
        ? sseResponse(`id: 1\nretry: 1\ndata:\n\ndata: ${JSON.stringify(news)}\nid: 12`)
        : sseResponse(`id: 12\ndata: ${JSON.stringify(news)}\n\ndata: ${JSON.stringify(reply)}\n\n`),
    );
    expect(short.written).toEqual([news, reply]);
    expect(short.calls[1].headers["Last-Event-ID"]).toBe("1");
    // With nothing to go on from, it is all there will be.
    const only = await run(http, [list], () => sseResponse(`data: ${JSON.stringify(reply)}\nid: 1`));
    expect(only.written).toEqual([reply]);
  });

  /** A server that takes calls with a 202, and answers as `listener` says. */
  const taking = async (listener: (line: string) => Response | Promise<Response>, lines: string[]) =>
    run(http, lines, (c) => {
      if (c.method === "GET") return listener(JSON.stringify(reply));
      return new Response(null, { status: 202 });
    });

  it("waits for an answer that comes on the stream of what the server says on its own", async () => {
    const late = (line: string) =>
      new Response(
        new ReadableStream({ start: (c) => void setTimeout(() => c.enqueue(enc.encode(`data: ${line}\n\n`)), 30) }),
        { status: 200, headers: { "content-type": "text/event-stream" } },
      );
    expect((await taking(late, [initialized, list])).written).toEqual([reply]);
    // Also when it took the call before it said that it is ready.
    const early = await run(http, [initialized, list], async (c) => {
      if (c.method === "GET") return late(JSON.stringify(reply));
      if (JSON.parse(c.body!).id === undefined) await new Promise((r) => setTimeout(r, 20));
      return new Response(null, { status: 202 });
    });
    expect(early.written).toEqual([reply]);
    const never = await run(http, [initialized, list], async (c) => {
      if (JSON.parse(c.body!).id !== undefined) return new Response(null, { status: 202 });
      await new Promise((r) => setTimeout(r, 20));
      return new Response(null, { status: 500 });
    });
    expect(never.written[0].error.message).toBe("http://srv closed its event stream before it answered");
    const refuse = async () => {
      await new Promise((r) => setTimeout(r, 30));
      return new Response(null, { status: 405 });
    };
    const { written } = await taking(refuse, [initialized, list]);
    expect(written).toHaveLength(1);
    expect(written[0].error.message).toBe("http://srv closed its event stream before it answered");
    // One that was cancelled is not waited for.
    const cancel = JSON.stringify({ jsonrpc: "2.0", method: "notifications/cancelled", params: { requestId: 2 } });
    expect((await taking(refuse, [initialized, list, cancel])).written).toEqual([]);
  });

  it("does not wait for what a lost session was to bring, nor for a server that stays away", async () => {
    const third = list.replace('"id":2', '"id":3');
    const ready = (c: Call) => JSON.parse(c.body!).method === "notifications/initialized";
    let inits = 0;
    let seen = 0;
    const { written } = await run(http, [init, initialized, list, third], async (c) => {
      if (c.method === "DELETE") return new Response(null);
      if (c.method === "GET") return new Response(null, { status: 500 });
      if (JSON.parse(c.body!).method === "initialize") {
        return jsonResponse({ jsonrpc: "2.0", id: 1, result: {} }, { "mcp-session-id": `s${++inits}` });
      }
      if (ready(c)) return new Response(null, { status: 202 });
      if (JSON.parse(c.body!).id === 2) return new Response(null, { status: 202 });
      await new Promise((r) => setTimeout(r, 20));
      return c.headers["Mcp-Session-Id"] === "s1"
        ? new Response(null, { status: 404 })
        : jsonResponse({ jsonrpc: "2.0", id: 3, result: {} });
    });
    expect(written.find((w) => w.id === 2).error.message).toContain("closed its event stream");
    expect(written.find((w) => w.id === 3).result).toEqual({});
    // Nor after the agent started over, and could not.
    const again = await run(http, [initialized, initialized, list], async (c) => {
      if (c.method === "GET") return new Response(null, { status: 405 });
      if (JSON.parse(c.body!).id === 2) await new Promise((r) => setTimeout(r, 40));
      else if (seen++) {
        await new Promise((r) => setTimeout(r, 20));
        return new Response(null, { status: 500 });
      }
      return new Response(null, { status: 202 });
    });
    expect(again.written).toHaveLength(1);
    vi.useFakeTimers({ toFake: ["Date"] });
    try {
      const away = await run(http, [initialized, list], async (c) => {
        if (c.method === "POST") return new Response(null, { status: 202 });
        await new Promise((r) => setTimeout(r, 20));
        vi.setSystemTime(Date.now() + 700_000);
        return new Response(null, { status: 503 });
      });
      expect(away.written[0].error.message).toContain("closed its event stream");
    } finally {
      vi.useRealTimers();
    }
  });

  it("sends a header once, however it is written", async () => {
    const headers = { "content-type": "text/odd", ACCEPT: "x", "X-Own": "1" };
    const { calls } = await run({ ...http, headers }, [list], () => jsonResponse(reply));
    expect(calls[0].headers).toEqual({
      "X-Own": "1",
      "Content-Type": "application/json",
      Accept: "application/json, text/event-stream",
    });
  });

  it("gives up on one the server no longer has, or never brings", async () => {
    for (const [status, asked] of [[404, 1], [500, 5]]) {
      const { calls, written } = await run(http, [list], (c) =>
        c.method === "POST" ? sseResponse("id: 1\nretry: 1\ndata:\n\n") : new Response("no", { status }),
      );
      expect(written[0].error.message).toBe("http://srv broke off its answer");
      expect(calls.filter((c) => c.method === "GET")).toHaveLength(asked);
    }
  });

  it("opens the stream of what the server says on its own again, from where it was", async () => {
    vi.useFakeTimers({ toFake: ["Date"] });
    try {
      const input = new PassThrough();
      const output = new PassThrough();
      const gets: Record<string, string>[] = [];
      const fetchImpl = vi.fn(async (_url: any, init: any = {}) => {
        if (init.method) return new Response(null, { status: 202 });
        gets.push(init.headers);
        if (gets.length === 1) {
          // It was open for a while, so the next one comes soon.
          vi.setSystemTime(Date.now() + 40_000);
          return sseResponse('id: 7\ndata: {"method":"a"}\n\n');
        }
        return new Response("none", { status: 405 });
      });
      const done = runBridge(http, { fetch: fetchImpl as any, input, output, log: () => {} });
      input.write(initialized + "\n");
      await vi.waitFor(() => expect(gets).toHaveLength(2), { timeout: 5000 });
      expect(gets[1]["Last-Event-ID"]).toBe("7");
      input.end();
      await done;
      expect(String(output.read())).toBe('{"method":"a"}\n');
    } finally {
      vi.useRealTimers();
    }
  });
});

describe("runBridge when the server drops the session", () => {
  const call = (id: number) => JSON.stringify({ jsonrpc: "2.0", id, method: "tools/call", params: { name: "task" } });
  const notFound = () => new Response("session not found\n", { status: 404 });

  /** A server that hands out S1, S2, ... and answers 404 for a session in `dead`. */
  function server(dead: Set<string>, initAnswer?: (c: Call, n: number) => Response | Promise<Response> | undefined) {
    let sessions = 0;
    let inits = 0;
    return (c: Call): Response | Promise<Response> => {
      if (c.method === "GET") return sseResponse("");
      if (c.method === "DELETE") return new Response(null, { status: 200 });
      const named = c.headers["Mcp-Session-Id"];
      const m = JSON.parse(c.body!);
      if (m.method === "initialize") {
        const own = initAnswer?.(c, inits++);
        if (own) return own;
        const sid = `S${++sessions}`;
        return sseResponse(
          `event: message\ndata: ${JSON.stringify({ jsonrpc: "2.0", id: m.id, result: { protocolVersion: "2025-11-25" } })}\n\n`,
          { "mcp-session-id": sid },
        );
      }
      if (named && dead.has(named)) return notFound();
      if (m.id === undefined) return new Response(null, { status: 202 });
      return jsonResponse({ jsonrpc: "2.0", id: m.id, result: { session: named } });
    };
  }

  it("starts a new session with the agent's handshake and sends the call again, unseen by the agent", async () => {
    const { calls, written, logs } = await run(http, [init, initialized, call(2)], server(new Set(["S1"])));
    // The agent sees one handshake answer and the call's own result: no 404.
    expect(written).toEqual([
      { jsonrpc: "2.0", id: 1, result: { protocolVersion: "2025-11-25" } },
      { jsonrpc: "2.0", id: 2, result: { session: "S2" } },
    ]);
    const posts = calls.filter((c) => c.method === "POST");
    expect(posts.map((c) => [JSON.parse(c.body!).method, c.headers["Mcp-Session-Id"]])).toEqual([
      ["initialize", undefined],
      ["notifications/initialized", "S1"],
      ["tools/call", "S1"],
      ["initialize", undefined],
      ["notifications/initialized", "S2"],
      ["tools/call", "S2"],
    ]);
    // The new handshake goes out as the agent sent it, with no stale headers.
    expect(posts[3].body).toBe(init);
    expect(posts[3].headers["MCP-Protocol-Version"]).toBeUndefined();
    expect(posts[5].headers["MCP-Protocol-Version"]).toBe("2025-11-25");
    // The push stream opens on the new session, and the session that ends is the new one.
    expect(calls.filter((c) => c.method === "GET").map((c) => c.headers["Mcp-Session-Id"])).toEqual(["S2"]);
    expect(calls.at(-1)).toMatchObject({ method: "DELETE", headers: { "Mcp-Session-Id": "S2" } });
    expect(logs).toContain("[mcp-bridge] The server no longer holds the session: starting a new one.");
  });

  it("starts one new session for calls that all met the 404", async () => {
    const { calls, written } = await run(http, [init, call(2), call(3), call(4)], server(new Set(["S1"])));
    expect(written.slice(1)).toEqual(
      expect.arrayContaining([2, 3, 4].map((id) => ({ jsonrpc: "2.0", id, result: { session: "S2" } }))),
    );
    expect(calls.filter((c) => c.body === init)).toHaveLength(2);
  });

  it("reads a handshake answered as plain JSON, and sends no initialized the agent never sent", async () => {
    // No content type, and a notification ahead of the answer.
    const answer = [
      { jsonrpc: "2.0", method: "notifications/message", params: {} },
      { jsonrpc: "2.0", id: 1, result: { protocolVersion: "2025-06-18" } },
    ];
    const { calls, written } = await run(
      http,
      [init, call(2)],
      server(new Set(["S1"]), (_c, n) =>
        n === 1 ? new Response(enc.encode(JSON.stringify(answer)), { headers: { "mcp-session-id": "J" } }) : undefined,
      ),
    );
    expect(written.at(-1)).toEqual({ jsonrpc: "2.0", id: 2, result: { session: "J" } });
    expect(calls.find((c) => c.headers["Mcp-Session-Id"] === "J" && c.method === "POST")!.headers["MCP-Protocol-Version"]).toBe(
      "2025-06-18",
    );
    expect(calls.some((c) => c.body === initialized)).toBe(false);
  });

  it("passes the 404 on when no new session can be had, and tries again on the next call", async () => {
    const dead = new Set(["S1"]);
    const { written, logs, calls } = await run(
      http,
      [init, call(2)],
      server(dead, (_c, n) => (n === 1 ? new Response("down", { status: 503 }) : undefined)),
    );
    expect(written.at(-1)).toEqual({
      jsonrpc: "2.0",
      id: 2,
      error: { code: -32603, message: "http://srv answered HTTP 404: session not found\n" },
    });
    expect(logs).toContain("[mcp-bridge] Could not start a new session: http://srv answered HTTP 503.");
    // The session it gave up on is still the one named.
    expect(calls.at(-1)).toMatchObject({ method: "DELETE", headers: { "Mcp-Session-Id": "S1" } });

    // call(3)'s 404 arrives once the first try has failed.
    const answer = server(dead, (_c, n) => (n === 1 ? Promise.reject(new Error("ECONNRESET")) : undefined));
    const again = await run(http, [init, call(2), call(3)], async (c) => {
      if (c.body === call(3) && c.headers["Mcp-Session-Id"] === "S1") await new Promise((r) => setTimeout(r, 30));
      return answer(c);
    });
    expect(again.logs).toContain("[mcp-bridge] Could not start a new session: ECONNRESET");
    // Each call met the 404 on its own, and the second one got a new session.
    expect(again.written.map((m) => m.error?.message ?? m.result?.session).sort()).toEqual([
      "S2",
      "http://srv answered HTTP 404: session not found\n",
      undefined,
    ].sort());
  });

  it("holds a message sent while the new session is being started, and sends it there", async () => {
    const input = new PassThrough();
    const output = new PassThrough();
    let out = "";
    output.on("data", (d) => (out += d));
    const calls: Call[] = [];
    const answer = server(new Set(["S1"]));
    let inits = 0;
    const fetchImpl = vi.fn(async (url: any, opts: any = {}) => {
      const c: Call = { url: String(url), method: opts.method ?? "GET", headers: { ...(opts.headers ?? {}) }, body: opts.body };
      calls.push(c);
      if (c.body === init && inits++ === 1) {
        // The new handshake is under way: the agent sends another call.
        input.write(call(3) + "\n");
        input.end();
        await new Promise((r) => setTimeout(r, 20));
      }
      return answer(c);
    });
    const done = runBridge(http, { fetch: fetchImpl as any, input, output, log: () => {} });
    input.write(init + "\n" + call(2) + "\n");
    await done;
    const written = out.trim().split("\n").map((l) => JSON.parse(l));
    expect(written.slice(1)).toEqual(
      expect.arrayContaining([2, 3].map((id) => ({ jsonrpc: "2.0", id, result: { session: "S2" } }))),
    );
    // Every call named a session: the old one, then the new one.
    for (const c of calls.filter((c) => c.method === "POST" && JSON.parse(c.body!).method === "tools/call")) {
      expect(["S1", "S2"]).toContain(c.headers["Mcp-Session-Id"]);
    }
    expect(calls.filter((c) => c.body === init)).toHaveLength(2);
  });

  it("a late answer from the replaced session does not bring it back", async () => {
    const answer = server(new Set());
    const { calls, written } = await run(http, [init, call(2), call(3)], async (c) => {
      const named = c.headers["Mcp-Session-Id"];
      if (c.body === call(2) && named === "S1") {
        await new Promise((r) => setTimeout(r, 30));
        return jsonResponse({ jsonrpc: "2.0", id: 2, result: { session: "S1" } }, { "mcp-session-id": "S1" });
      }
      if (c.body === call(3) && named === "S1") return notFound();
      return answer(c);
    });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 2, result: { session: "S1" } });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 3, result: { session: "S2" } });
    expect(calls.at(-1)).toMatchObject({ method: "DELETE", headers: { "Mcp-Session-Id": "S2" } });
  });

  it("closes a new session whose initialized failed, keeps the old one named, and tries again on the next call", async () => {
    for (const fail of [() => new Response("no", { status: 500 }), () => Promise.reject(new Error("ECONNRESET"))]) {
      const answer = server(new Set(["S1"]));
      let failures = 0;
      const { calls, written, logs } = await run(http, [init, initialized, call(2)], (c) => {
        if (c.body === initialized && c.headers["Mcp-Session-Id"] === "S2" && failures++ === 0) return fail();
        // Closing it may fail too, which changes nothing.
        if (c.method === "DELETE" && c.headers["Mcp-Session-Id"] === "S2") return Promise.reject(new Error("gone"));
        return answer(c);
      });
      expect(logs.some((l) => l.startsWith("[mcp-bridge] Could not start a new session:"))).toBe(true);
      // The agent is told of the 404; S2 is closed, never used, and no listener opened on it.
      expect(written.at(-1).error.message).toBe("http://srv answered HTTP 404: session not found\n");
      expect(calls.filter((c) => c.method === "DELETE").map((c) => c.headers["Mcp-Session-Id"])).toEqual(["S2", "S1"]);
      expect(calls.some((c) => c.method === "GET")).toBe(false);
      expect(calls.filter((c) => c.body === call(2)).map((c) => c.headers["Mcp-Session-Id"])).toEqual(["S1"]);
    }
    // The next call, still on S1, meets the 404 again and gets a new session.
    const answer = server(new Set(["S1"]));
    let failures = 0;
    const { written } = await run(http, [init, initialized, call(2), call(3)], async (c) => {
      if (c.body === call(3) && c.headers["Mcp-Session-Id"] === "S1") await new Promise((r) => setTimeout(r, 30));
      if (c.body === initialized && c.headers["Mcp-Session-Id"] === "S2" && failures++ === 0) return new Response("no", { status: 500 });
      return answer(c);
    });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 3, result: { session: "S3" } });
  });

  it("sends nothing to the new session before the agent's initialized has reached it", async () => {
    const input = new PassThrough();
    const output = new PassThrough();
    let out = "";
    output.on("data", (d) => (out += d));
    const calls: Call[] = [];
    const answer = server(new Set(["S1"]));
    let initializedDone = false;
    const fetchImpl = vi.fn(async (url: any, opts: any = {}) => {
      const c: Call = { url: String(url), method: opts.method ?? "GET", headers: { ...(opts.headers ?? {}) }, body: opts.body };
      calls.push(c);
      if (c.body !== initialized && c.headers["Mcp-Session-Id"] === "S2") expect(initializedDone).toBe(true);
      if (c.body === initialized && c.headers["Mcp-Session-Id"] === "S2") {
        // The new session is made but not yet initialized: the agent sends another call.
        input.write(call(3) + "\n");
        input.end();
        await new Promise((r) => setTimeout(r, 20));
        initializedDone = true;
      }
      return answer(c);
    });
    const done = runBridge(http, { fetch: fetchImpl as any, input, output, log: () => {} });
    input.write(init + "\n" + initialized + "\n" + call(2) + "\n");
    await done;
    const written = out.trim().split("\n").map((l) => JSON.parse(l));
    expect(written.slice(1)).toEqual(
      expect.arrayContaining([2, 3].map((id) => ({ jsonrpc: "2.0", id, result: { session: "S2" } }))),
    );
    // call(3) went to S1, met the 404, and waited for S2.
    expect(calls.filter((c) => c.body === call(3)).map((c) => c.headers["Mcp-Session-Id"])).toEqual(["S1", "S2"]);
    expect(calls.filter((c) => c.body === init)).toHaveLength(2);
  });

  it("sends a late 404 from a session replaced twice on the current one, which it leaves alone", async () => {
    const input = new PassThrough();
    const output = new PassThrough();
    let out = "";
    output.on("data", (d) => (out += d));
    const calls: Call[] = [];
    const dead = new Set(["S1"]);
    const answer = server(dead);
    const fetchImpl = vi.fn(async (url: any, opts: any = {}) => {
      const c: Call = { url: String(url), method: opts.method ?? "GET", headers: { ...(opts.headers ?? {}) }, body: opts.body };
      calls.push(c);
      const named = c.headers["Mcp-Session-Id"];
      // call(2) on S1 is slow: its 404 comes after S1 and then S2 are replaced.
      if (c.body === call(2) && named === "S1") {
        await new Promise((r) => setTimeout(r, 80));
        return notFound();
      }
      if (c.body === call(3) && named === "S2") {
        // call(3) is answered on S2: then S2 dies too, and the agent sends another call.
        const res = answer(c);
        dead.add("S2");
        input.write(call(4) + "\n");
        input.end();
        return res;
      }
      return answer(c);
    });
    const done = runBridge(http, { fetch: fetchImpl as any, input, output, log: () => {} });
    input.write(init + "\n" + call(2) + "\n" + call(3) + "\n");
    await done;
    const written = out.trim().split("\n").map((l) => JSON.parse(l));
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 2, result: { session: "S3" } });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 3, result: { session: "S2" } });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 4, result: { session: "S3" } });
    // No fourth session: S3 is kept, and closed only when the bridge ends.
    expect(calls.filter((c) => c.body === init)).toHaveLength(3);
    expect(calls.filter((c) => c.method === "DELETE").map((c) => c.headers["Mcp-Session-Id"])).toEqual(["S3"]);
  });

  it("keeps the protocol version it had when the new handshake's answer names none", async () => {
    const { calls } = await run(
      http,
      [init, call(2)],
      server(new Set(["S1"]), (_c, n) => (n === 1 ? jsonResponse({ jsonrpc: "2.0", id: 1, result: {} }, { "mcp-session-id": "N" }) : undefined)),
    );
    expect(calls.find((c) => c.body === call(2) && c.headers["Mcp-Session-Id"] === "N")!.headers["MCP-Protocol-Version"]).toBe(
      "2025-11-25",
    );
  });

  it("moves to the session a second initialize makes, with its protocol version", async () => {
    const init2 = JSON.stringify({ jsonrpc: "2.0", id: 5, method: "initialize", params: {} });
    const { calls, written } = await run(http, [init, call(2), init2, call(3)], server(new Set()));
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 2, result: { session: "S1" } });
    expect(written).toContainEqual({ jsonrpc: "2.0", id: 3, result: { session: "S2" } });
    expect(calls.at(-1)).toMatchObject({ method: "DELETE", headers: { "Mcp-Session-Id": "S2" } });
  });

  it("tries a new session once per message, and never for a handshake or with no session", async () => {
    // Every session is dead: the call sent again meets a 404 too, and that is passed on.
    const everyone = { has: () => true } as unknown as Set<string>;
    const { written, calls } = await run(http, [init, call(2)], server(everyone));
    expect(written.at(-1).error.message).toBe("http://srv answered HTTP 404: session not found\n");
    expect(calls.filter((c) => c.body === call(2))).toHaveLength(2);

    // No session named: the 404 is the server's answer to the call itself.
    const sessionless = await run(http, [call(2)], notFound);
    expect(sessionless.calls).toHaveLength(1);

    // A second handshake on a session the server dropped is answered as it is.
    const twice = await run(http, [init, init], (c, n) =>
      n === 0 ? jsonResponse({ jsonrpc: "2.0", id: 1, result: {} }, { "mcp-session-id": "S1" }) : notFound(),
    );
    expect(twice.calls.filter((c) => c.body === init)).toHaveLength(2);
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
    expect(errorSpy.mock.calls.flat().join("\n")).toContain("[mcp-bridge] http://srv answered HTTP 502");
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

  it("answers who waits with an error when the stream ends, and whoever asks later", async () => {
    let end!: () => void;
    const input = new PassThrough();
    const output = new PassThrough();
    const fetchImpl = vi.fn(async (_url: any, init: any = {}) => {
      if (init.method) {
        end();
        return new Response(null, { status: 202 });
      }
      return new Response(
        new ReadableStream({
          start(ctl) {
            ctl.enqueue(enc.encode("event: endpoint\ndata: /messages\n\n"));
            end = () => ctl.close();
          },
        }),
        { status: 200 },
      );
    });
    let out = "";
    output.on("data", (d) => (out += d));
    const done = runBridge(sse, { fetch: fetchImpl as any, input, output, log: () => {} });
    input.write(list + "\n");
    await vi.waitFor(() => expect(out).toContain("http://srv closed its event stream before it answered"));
    input.write(list.replace('"id":2', '"id":3') + "\n");
    input.end();
    await done;
    expect(JSON.parse(out.split("\n")[1])).toMatchObject({
      id: 3,
      error: { message: "Could not reach http://srv: the server closed its event stream" },
    });
  });

  it("sends what signs in only where the configured server has it sent", () => {
    const own = "https://srv:5/sse?a=b#c";
    for (const [configured, served, named, url, trusted] of [
      [own, own, "/m?s=1", "https://srv:5/m?s=1", true],
      [own, own, "m", "https://srv:5/m", true],
      [own, own, "http://srv/m", "https://srv:5/m", true],
      [own, own, "http://www.srv/m", "https://www.srv:5/m", true],
      [own, own, "https://srv:8/m", "https://srv:8/m", true],
      // The configured server may have its messages sent anywhere, but not in the clear.
      [own, own, "//other/m", "https://other/m", true],
      [own, own, "http://other/m", "http://other/m", false],
      ["http://10.0.0.1/sse", "http://10.0.0.1/sse", "http://localhost:8/m", "http://localhost:8/m", true],
      // It may have led to where it is now.
      ["http://srv/sse", "https://srv/sse", "/m", "https://srv/m", true],
      ["http://srv/sse", "https://srv/sse", "http://srv/m", "https://srv/m", true],
      ["https://srv/sse", "https://www.srv/sse", "/m", "https://www.srv/m", true],
      ["https://srv/sse", "https://eu.srv/sse", "https://eu.srv/m", "https://eu.srv/m", true],
      // Who is there may be someone else.
      ["https://srv/sse", "https://other/sse", "/m", "https://srv/m", true],
      ["https://srv/sse", "https://other/sse", "https://other/m", "https://other/m", false],
      ["https://srv/sse", "https://notsrv/sse", "https://notsrv/m", "https://notsrv/m", false],
      // A server on this machine has many names.
      ["http://localhost:8/sse", "http://localhost:8/sse", "http://0.0.0.0:8/m", "http://0.0.0.0:8/m", true],
      ["https://localhost:8/sse", "https://localhost:8/sse", "http://127.0.0.1:9/m", "http://127.0.0.1:9/m", true],
      ["http://[::1]:8/sse", "http://[::1]:8/sse", "http://127.0.1.1:9/m", "http://127.0.1.1:9/m", true],
    ] as const) {
      expect(endpointOf(configured, served, named), `${configured} ${served} ${named}`).toEqual({ url, trusted });
    }
  });

  it("sends messages to another host without what signs in, and says so", async () => {
    const reply = { jsonrpc: "2.0", id: 2, result: {} };
    let answer!: () => void;
    const { calls, written, logs } = await run({ ...sse, headers: { "X-Key": "k" } }, [list], (c) => {
      if (c.method === "POST") {
        answer();
        return new Response(null, { status: 202 });
      }
      const stream = new Response(
        new ReadableStream({
          start(ctl) {
            ctl.enqueue(enc.encode("event: endpoint\ndata: http://other/m\n\n"));
            answer = () => ctl.enqueue(enc.encode(`data: ${JSON.stringify(reply)}\n\n`));
          },
        }),
      );
      return Object.defineProperty(stream, "url", { value: "http://other/sse" });
    });
    expect(calls[0].headers["X-Key"]).toBe("k");
    expect(calls[1].url).toBe("http://other/m");
    expect(calls[1].headers["X-Key"]).toBeUndefined();
    expect(written).toEqual([reply]);
    expect(logs.join()).toContain("without what signs in");
  });

  it("answers a call once, whatever becomes of its request after that", async () => {
    for (const post of [() => new Response("no", { status: 500 }), () => Promise.reject(new Error("down"))]) {
      const reply = { jsonrpc: "2.0", id: 2, result: {} };
      const { written } = await run(sse, [list], async (c) => {
        if (c.method === "GET") return twoParts(reply);
        await new Promise((r) => setTimeout(r, 30));
        return post();
      });
      expect(written).toEqual([reply]);
    }
    function twoParts(reply: unknown) {
      return new Response(
        new ReadableStream({
          start(c) {
            c.enqueue(enc.encode("event: endpoint\ndata: /m\n\n"));
            setTimeout(() => c.enqueue(enc.encode(`data: ${JSON.stringify(reply)}\n\n`)), 5);
          },
        }),
      );
    }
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
      "Could not reach http://srv: the server closed its event stream before naming an endpoint",
      "Could not reach http://srv: the server answered 401",
      "Could not reach http://srv: down",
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
