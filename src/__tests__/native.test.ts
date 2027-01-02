import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { channel } from "node:diagnostics_channel";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { nativeSupported, runNative, type NativeOptions } from "../native.js";
import { setVerbose } from "../log.js";
import { pkg } from "../version.js";

class FakeSocket {
  static instances: FakeSocket[] = [];
  readyState = 0;
  bufferedAmount = 0;
  protocol = "";
  sent: string[] = [];
  closedWith?: number;
  onopen: ((ev: any) => void) | null = null;
  onmessage: ((ev: { data: unknown }) => void) | null = null;
  onclose: ((ev: { code: number; reason: string }) => void) | null = null;
  onerror: ((ev: any) => void) | null = null;

  constructor(
    public url: string,
    public init: { protocols: string[]; headers: Record<string, string> },
  ) {
    FakeSocket.instances.push(this);
  }
  send(data: string) {
    this.sent.push(data);
  }
  close(code?: number) {
    this.closedWith = code;
    this.readyState = 3;
  }
  open() {
    this.readyState = 1;
    this.onopen?.({});
    this.onerror?.({});
  }
  receive(data: unknown) {
    this.onmessage?.({ data });
  }
  welcome(extra: Record<string, unknown> = {}) {
    this.receive(JSON.stringify({ agentrqBridge: "welcome", connectionId: "AB", resumed: false, received: 0, graceSeconds: 120, ...extra }));
  }
  drop(code: number, reason = "") {
    this.readyState = 3;
    this.onclose?.({ code, reason });
  }
  controls() {
    return this.sent.filter((f) => f.startsWith('{"agentrqBridge":')).map((f) => JSON.parse(f));
  }
  data() {
    return this.sent.filter((f) => !f.startsWith('{"agentrqBridge":'));
  }
}

interface FakeChild extends EventEmitter {
  stdin: PassThrough;
  stdout: PassThrough;
  stderr: PassThrough;
  pid: number;
  kill: ReturnType<typeof vi.fn>;
  written: string[];
}

function fakeChild(): FakeChild {
  const c = new EventEmitter() as FakeChild;
  c.stdin = new PassThrough();
  c.stdout = new PassThrough();
  c.stderr = new PassThrough();
  c.pid = 42;
  c.written = [];
  c.stdin.on("data", (d) => c.written.push(String(d)));
  c.kill = vi.fn(() => c.emit("exit", null, "SIGTERM"));
  return c;
}

const flush = () => new Promise((r) => setImmediate(r));

const status = (code: number, body = "") => vi.fn(async () => new Response(body || null, { status: code }));

async function start(over: Partial<NativeOptions> = {}) {
  const children: FakeChild[] = [];
  const spawnImpl = vi.fn(() => {
    const c = fakeChild();
    children.push(c);
    return c;
  });
  const exit = vi.fn();
  const fetchImpl = (over.fetchImpl as ReturnType<typeof vi.fn>) ?? status(426);
  let finished = false;
  const done = runNative({
    acpCmdArgs: ["agent", "--acp"],
    endpoint: "wss://h/api/acp/v1",
    token: "t",
    cwd: "/work",
    WebSocketImpl: FakeSocket as any,
    spawnImpl: spawnImpl as any,
    nodeVersion: "22.0.0",
    random: () => 0.5,
    now: () => Date.now(),
    exit,
    ...over,
    fetchImpl: fetchImpl as any,
  }).then(() => {
    finished = true;
  });
  await flush();
  return {
    children,
    spawnImpl,
    exit,
    fetchImpl,
    done,
    isDone: () => finished,
    ws: () => FakeSocket.instances[FakeSocket.instances.length - 1],
  };
}

/** Starts, opens the socket and takes the first welcome. */
async function connected(over: Partial<NativeOptions> = {}) {
  const t = await start(over);
  t.ws().open();
  t.ws().welcome();
  return t;
}

let errors: ReturnType<typeof vi.spyOn>;
const printed = () => errors.mock.calls.map((c: unknown[]) => c.join(" ")).join("\n");

beforeEach(() => {
  FakeSocket.instances = [];
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"] });
  errors = vi.spyOn(console, "error").mockImplementation(() => {});
});

afterEach(async () => {
  // Stops any bridge a test left running, and its signal handlers with it.
  process.emit("SIGTERM");
  setVerbose(false);
  vi.useRealTimers();
  vi.unstubAllGlobals();
  errors.mockRestore();
});

describe("nativeSupported", () => {
  it("needs a WebSocket and Node 22", () => {
    expect(nativeSupported(FakeSocket, "22.4.0")).toBe(true);
    expect(nativeSupported(FakeSocket, "v22.4.0")).toBe(true);
    expect(nativeSupported(FakeSocket, "20.11.0")).toBe(false);
    expect(nativeSupported(FakeSocket, "v20.11.0")).toBe(false);
    expect(nativeSupported(undefined, "26.0.0")).toBe(false);
    expect(nativeSupported(FakeSocket)).toBe(Number(process.versions.node.split(".")[0]) >= 22);
  });
});

describe("runNative", () => {
  it("connects with the subprotocol and headers, and no resume the first time", async () => {
    const t = await start({ agentId: "codex-acp", modelId: "m", effort: "high", modeId: "plan" });
    expect(t.ws().url).toBe("wss://h/api/acp/v1");
    expect(t.ws().init.protocols).toEqual(["agentrq.bridge.2", "agentrq.bridge.1"]);
    expect(t.ws().init.headers).toMatchObject({
      Authorization: "Bearer t",
      "X-AgentRQ-Cwd": "/work",
      "X-AgentRQ-Agent": "codex-acp",
      "X-AgentRQ-Agent-Model": "m",
      "X-AgentRQ-Agent-Effort": "high",
      "X-AgentRQ-Agent-Mode": "plan",
      "X-AgentRQ-Bridge-Version": pkg.version,
      "X-AgentRQ-Platform": `${process.platform}/${process.arch}`,
    });
    expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
    expect(t.ws().init.headers).not.toHaveProperty("X-AgentRQ-Max-Concurrency");
    expect(t.spawnImpl).toHaveBeenCalledWith(
      "agent",
      ["--acp"],
      expect.objectContaining({ stdio: ["pipe", "pipe", "pipe"], cwd: "/work", shell: false }),
    );
    expect(t.fetchImpl).toHaveBeenCalledWith(
      "https://h/api/acp/v1",
      expect.objectContaining({ headers: { Authorization: "Bearer t" }, redirect: "manual" }),
    );
  });

  it("pipes agent lines to frames and frames to agent lines", async () => {
    const t = await connected();
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":1,"result":{}}\n');
    await flush();
    expect(t.ws().data()).toEqual(['{"jsonrpc":"2.0","id":1,"result":{}}']);

    t.ws().receive('{"jsonrpc":"2.0","id":1,"method":"initialize"}');
    await flush();
    expect(t.children[0].written.join("")).toBe('{"jsonrpc":"2.0","id":1,"method":"initialize"}\n');
  });

  it("holds lines written before the welcome and sends them once it arrives", async () => {
    const t = await start();
    t.children[0].stdout.write("early\n");
    await flush();
    t.ws().open();
    expect(t.ws().sent).toEqual([]);
    t.ws().welcome();
    expect(t.ws().data()).toEqual(["early"]);
  });

  it("drops an agent line that forges a control frame", async () => {
    const t = await connected();
    t.children[0].stdout.write('{"agentrqBridge":"bye"}\n');
    await flush();
    expect(t.ws().sent).toEqual([]);
    expect(printed()).toMatch(/Dropped a line that looks like a bridge control frame/);
  });

  it("drops a line over 16 MiB and tells AgentRQ", async () => {
    const t = await connected();
    t.children[0].stdout.write("x".repeat(16 * 1024 * 1024 + 1) + "\nafter\n");
    await flush();
    expect(t.ws().data()).toEqual(["after"]);
    expect(t.ws().controls()).toEqual([
      { agentrqBridge: "stderr", lines: ["acp-gateway dropped a line over 16 MiB from the agent"] },
    ]);
  });

  it("drops a line that outgrows 16 MiB before its newline", async () => {
    const t = await connected();
    t.children[0].stdout.write("x".repeat(16 * 1024 * 1024 + 1));
    t.children[0].stdout.write("tail\nnext\n");
    await flush();
    expect(t.ws().data()).toEqual(["next"]);
    expect(printed()).toMatch(/Dropped a line over 16 MiB/);
  });

  it("drops a frame that contains a newline", async () => {
    const t = await connected();
    t.ws().receive('{"a":"x\ny"}');
    await flush();
    expect(t.children[0].written).toEqual([]);
    expect(printed()).toMatch(/contains a newline/);
    // AgentRQ counts it as sent: a resumed connection is not to send it, or what came after it, again.
    for (let i = 0; i < 63; i++) t.ws().receive(`{"n":${i}}`);
    expect(t.ws().controls()).toEqual([{ agentrqBridge: "ack", received: 64 }]);
  });

  it("drops a binary frame", async () => {
    const t = await connected();
    t.ws().receive(new ArrayBuffer(2));
    expect(printed()).toMatch(/binary frame/);
  });

  it("ignores control frames it does not know, and broken ones", async () => {
    const t = await connected();
    t.ws().receive('{"agentrqBridge":"later-kind","x":1}');
    t.ws().receive('{"agentrqBridge":nope');
    expect(t.exit).not.toHaveBeenCalled();
    expect(t.children[0].written).toEqual([]);
  });

  it("acks every 64 frames", async () => {
    const t = await connected();
    for (let i = 0; i < 64; i++) t.ws().receive(`{"n":${i}}`);
    expect(t.ws().controls()).toEqual([{ agentrqBridge: "ack", received: 64 }]);
  });

  it("acks within a second while frames flow, and not when none did", async () => {
    const t = await connected();
    vi.advanceTimersByTime(1000);
    expect(t.ws().controls()).toEqual([]);
    t.ws().receive('{"n":1}');
    vi.advanceTimersByTime(1000);
    expect(t.ws().controls()).toEqual([{ agentrqBridge: "ack", received: 1 }]);
  });

  it("resumes with what it received and replays what the server missed", async () => {
    const t = await connected();
    t.children[0].stdout.write("l1\nl2\nl3\n");
    await flush();
    t.ws().receive('{"s":1}');
    t.ws().receive('{"s":2}');
    t.ws().receive('{"agentrqBridge":"ack","received":1}');
    t.ws().drop(1006);

    vi.advanceTimersByTime(999);
    expect(FakeSocket.instances).toHaveLength(1);
    vi.advanceTimersByTime(1);
    const second = t.ws();
    expect(FakeSocket.instances).toHaveLength(2);
    expect(second.init.headers["X-AgentRQ-Resume"]).toBe("AB:2");

    second.open();
    second.welcome({ resumed: true, received: 2 });
    expect(second.data()).toEqual(["l3"]);
    expect(t.children).toHaveLength(1);
  });

  it("buffers agent lines while disconnected and replays them on resume", async () => {
    const t = await connected();
    t.ws().drop(1006);
    t.children[0].stdout.write("offline\n");
    await flush();
    vi.advanceTimersByTime(1000);
    t.ws().open();
    t.ws().welcome({ resumed: true, received: 0 });
    expect(t.ws().data()).toEqual(["offline"]);
  });

  /** Connects, has the agent answer AgentRQ's initialize, and opens a session for a prompt. */
  async function initialized() {
    const t = await connected();
    t.ws().receive('{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}');
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}\n');
    t.ws().receive('{"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"S1"}}');
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":7,"method":"session/request_permission","params":{"sessionId":"S1"}}\n');
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":8,"method":"elicitation/create","params":{}}\n');
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":9,"method":"fs/read_text_file","params":{}}\n');
    await flush();
    t.children[0].written.length = 0;
    return t;
  }

  /** Drops the connection and takes a fresh (not resumed) welcome on the next. */
  function freshReconnect(t: Awaited<ReturnType<typeof start>>) {
    t.ws().drop(1006);
    vi.advanceTimersByTime(1000);
    t.ws().open();
    t.ws().welcome({ resumed: false, connectionId: "CD" });
  }

  it("says which session agentrqd started it as, and keeps that from the agent", async () => {
    vi.stubEnv("AGENTRQ_MACHINE_SESSION", "9");
    try {
      const t = await initialized();
      expect(t.ws().init.headers["X-AgentRQ-Machine-Session"]).toBe("9");
      expect((t.spawnImpl.mock.calls as any)[0][2].env.AGENTRQ_MACHINE_SESSION).toBeUndefined();
    } finally {
      vi.unstubAllEnvs();
    }
  });

  it("a fresh welcome on a reconnect keeps the agent and its sessions", async () => {
    const t = await initialized();
    const instance = t.ws().init.headers["X-AgentRQ-Agent-Instance"];
    expect(instance).toMatch(/^[0-9a-f-]{36}$/);
    freshReconnect(t);
    await flush();

    expect(t.children).toHaveLength(1);
    expect(t.children[0].kill).not.toHaveBeenCalled();
    expect(t.ws().init.headers["X-AgentRQ-Agent-Instance"]).toBe(instance);
    expect(printed()).toMatch(/keeping the agent and its sessions/);
    // What the old connection left open is closed: its requests answered, its turns cancelled.
    expect(t.children[0].written.map((l) => JSON.parse(l))).toEqual([
      { jsonrpc: "2.0", id: 7, result: { outcome: { outcome: "cancelled" } } },
      { jsonrpc: "2.0", id: 8, result: { action: "cancel" } },
      { jsonrpc: "2.0", id: 9, error: { code: -32603, message: "AgentRQ reconnected before answering" } },
      { jsonrpc: "2.0", method: "session/cancel", params: { sessionId: "S1" } },
    ]);
  });

  it("answers a new connection's initialize from the agent's first answer", async () => {
    const t = await initialized();
    freshReconnect(t);
    await flush();
    t.children[0].written.length = 0;

    t.ws().receive('{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}');
    await flush();
    expect(t.children[0].written).toEqual([]);
    expect(t.ws().data()).toEqual(['{"jsonrpc":"2.0","id":0,"result":{"protocolVersion":1}}']);
  });

  it("keeps a new connection's request ids apart from an earlier connection's", async () => {
    const t = await initialized();
    freshReconnect(t);
    await flush();
    t.children[0].written.length = 0;

    t.ws().receive('{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/work","mcpServers":[]}}');
    await flush();
    expect(JSON.parse(t.children[0].written[0]).id).toBe("1:1");

    // The cancelled turn of the old connection answers its id 1 late: nobody asked.
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":1,"result":{"stopReason":"cancelled"}}\n');
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":"1:1","result":{"sessionId":"S2"}}\n');
    await flush();
    expect(t.ws().data()).toEqual(['{"jsonrpc":"2.0","id":1,"result":{"sessionId":"S2"}}']);
  });

  it("coalesces a second connection's initialize while the first is still in flight", async () => {
    const t = await connected();
    t.ws().receive('{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}');
    await flush();
    freshReconnect(t);
    await flush();
    t.children[0].written.length = 0;

    // A second initialize arrives while the first (id 0) has not been answered yet.
    // It should be held without sending a second initialize to the agent's stdin.
    t.ws().receive('{"jsonrpc":"2.0","id":3,"method":"initialize","params":{}}');
    await flush();
    expect(t.children[0].written).toEqual([]);

    // When the agent answers the in-flight initialize (id 0) with an error, the active
    // connection receives that error for its pending id 3, and a retry is forwarded.
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":0,"error":{"code":-32603,"message":"busy"}}\n');
    await flush();
    expect(t.ws().data()).toEqual(['{"jsonrpc":"2.0","id":3,"error":{"code":-32603,"message":"busy"}}']);

    t.ws().receive('{"jsonrpc":"2.0","id":4,"method":"initialize","params":{}}');
    await flush();
    expect(t.children[0].written).toEqual(['{"jsonrpc":"2.0","id":"1:4","method":"initialize","params":{}}\n']);

    // Reconnect again while "1:4" is in flight, and send initialize id 7 on the new connection.
    freshReconnect(t);
    await flush();
    t.children[0].written.length = 0;
    t.ws().receive('{"jsonrpc":"2.0","id":7,"method":"initialize","params":{}}');
    await flush();
    expect(t.children[0].written).toEqual([]);

    // Now the agent answers "1:4" with a result -> active connection gets id 7 answered,
    // and initResult is cached for future connections.
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":"1:4","result":{"protocolVersion":1}}\n');
    await flush();
    expect(t.ws().data()).toEqual(['{"jsonrpc":"2.0","id":7,"result":{"protocolVersion":1}}']);

    freshReconnect(t);
    t.ws().receive('{"jsonrpc":"2.0","id":8,"method":"initialize","params":{}}');
    await flush();
    expect(t.ws().data()).toEqual(['{"jsonrpc":"2.0","id":8,"result":{"protocolVersion":1}}']);
  });

  it("remembers an initialize answer that arrives after a fresh reconnect, and ignores an error answer", async () => {
    const t = await connected();
    t.ws().receive('{"jsonrpc":"2.0","id":0,"method":"initialize","params":{}}');
    await flush();
    // Agent answers initialize with an error first — must not be cached as initResult.
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":0,"error":{"code":-32603,"message":"busy"}}\n');
    await flush();

    // Send another initialize, then reconnect before the agent answers it.
    t.ws().receive('{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}');
    await flush();
    freshReconnect(t);
    await flush();
    // Now the agent answers id 1 from before the reconnect.
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}\n');
    await flush();

    t.ws().receive('{"jsonrpc":"2.0","id":9,"method":"initialize","params":{}}');
    await flush();
    expect(t.ws().data()).toContain('{"jsonrpc":"2.0","id":9,"result":{"protocolVersion":1}}');
  });

  it("rewrites params.requestId across epochs for $/cancel_request and elicitation/create", async () => {
    const t = await initialized();
    freshReconnect(t);
    await flush();
    t.children[0].written.length = 0;

    t.ws().receive('{"jsonrpc":"2.0","id":4,"method":"session/prompt","params":{"sessionId":"S1"}}');
    await flush();
    expect(JSON.parse(t.children[0].written[0]).id).toBe("1:4");

    // Agent sends elicitation/create scoped to request "1:4" -> AgentRQ sees requestId 4.
    t.children[0].stdout.write(
      '{"jsonrpc":"2.0","id":20,"method":"elicitation/create","params":{"requestId":"1:4","mode":"url","message":"hi","url":"https://x"}}\n',
    );
    await flush();
    expect(JSON.parse(t.ws().data()[0]).params.requestId).toBe(4);

    // AgentRQ sends $/cancel_request for requestId 4 -> agent receives "1:4".
    t.ws().receive('{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":4}}');
    await flush();
    expect(JSON.parse(t.children[0].written[1])).toEqual({
      jsonrpc: "2.0",
      method: "$/cancel_request",
      params: { requestId: "1:4" },
    });
  });

  it("carries a task's conversation on in its own session after the agent is kept", async () => {
    const t = await connected();
    const prompt = (id: number, sessionId: string, text: string) =>
      JSON.stringify({ jsonrpc: "2.0", id, method: "session/prompt", params: { sessionId, prompt: [{ type: "text", text }] } });
    const sent = () => t.children[0].written.map((l) => JSON.parse(l));
    t.ws().receive(prompt(1, "S1", "[Task T1] start"));
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":1,"result":{"stopReason":"end_turn"}}\n');
    await flush();
    freshReconnect(t);
    await flush();
    t.children[0].written.length = 0;

    // The new connection opened S2 for T1; its prompts reach S1, where T1's conversation is.
    t.ws().receive(prompt(2, "S2", "[Reply to task T1] more"));
    t.ws().receive('{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"S2"}}');
    t.ws().receive(prompt(3, "S3", "[Task T2] new task"));
    t.ws().receive(prompt(4, "S4", "no task header"));
    await flush();
    expect(sent().map((m) => m.params.sessionId)).toEqual(["S1", "S1", "S3", "S4"]);

    // What the agent says about S1 is what AgentRQ knows as S2.
    t.children[0].stdout.write('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S1","update":{}}}\n');
    t.children[0].stdout.write('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S3","update":{}}}\n');
    await flush();
    expect(t.ws().data().map((f) => JSON.parse(f).params.sessionId)).toEqual(["S2", "S3"]);

    // Once AgentRQ closes it, the task starts afresh in whatever session it opens next,
    // and the closed session is not cancelled on a later reconnect.
    // Trailing session/update frames emitted before the agent responds to session/close
    // still have their sessionId translated back to S2 until the close response arrives.
    t.children[0].written.length = 0;
    t.ws().sent.length = 0;
    t.ws().receive('{"jsonrpc":"2.0","id":5,"method":"session/close","params":{"sessionId":"S2"}}');
    t.ws().receive('{"jsonrpc":"2.0","id":6,"method":"session/delete","params":{"sessionId":"S4"}}');
    t.ws().receive(prompt(7, "S5", "[Task T1] again"));
    await flush();
    expect(sent().map((m) => m.params.sessionId)).toEqual(["S1", "S4", "S5"]);

    // Trailing notification on S1 while session/close ("1:5") is still in flight -> mapped to S2.
    t.children[0].stdout.write('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S1","update":{"trailing":1}}}\n');
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":"1:5","result":{}}\n');
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":"1:6","result":{}}\n');
    // After session/close has completed, S1 is no longer mapped to S2.
    t.children[0].stdout.write('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S1","update":{"afterClose":1}}}\n');
    await flush();
    expect(t.ws().data().map((f) => JSON.parse(f))).toEqual([
      { jsonrpc: "2.0", method: "session/update", params: { sessionId: "S2", update: { trailing: 1 } } },
      { jsonrpc: "2.0", id: 5, result: {} },
      { jsonrpc: "2.0", id: 6, result: {} },
      { jsonrpc: "2.0", method: "session/update", params: { sessionId: "S1", update: { afterClose: 1 } } },
    ]);

    t.children[0].written.length = 0;
    freshReconnect(t);
    await flush();
    expect(sent().map((m) => m.params.sessionId)).toEqual(["S3", "S5"]);
  });

  it("forgets every name an earlier connection had for a session", async () => {
    const t = await connected();
    const prompt = (id: number, sessionId: string) =>
      JSON.stringify({
        jsonrpc: "2.0",
        id,
        method: "session/prompt",
        params: { sessionId, prompt: [{ type: "text", text: "[Task T1] go on" }] },
      });
    t.ws().receive(prompt(1, "S1"));
    await flush();
    freshReconnect(t);
    // One connection opens two sessions for the task, one after the other.
    t.ws().receive(prompt(2, "S2"));
    t.ws().receive(prompt(3, "S3"));
    await flush();
    freshReconnect(t);
    await flush();
    t.children[0].written.length = 0;

    // The next one goes on in the older of the two.
    t.ws().receive(prompt(4, "S2"));
    t.children[0].stdout.write('{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"S1","update":{}}}\n');
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":9,"method":"session/request_permission","params":{"sessionId":"S1"}}\n');
    await flush();
    expect(t.children[0].written.map((l) => JSON.parse(l).params.sessionId)).toEqual(["S1"]);
    expect(t.ws().data().map((f) => JSON.parse(f).params.sessionId)).toEqual(["S2", "S2"]);
  });

  it("forgets the agent's requests AgentRQ has answered or the agent has cancelled", async () => {
    const t = await initialized();
    t.ws().receive('{"jsonrpc":"2.0","id":7,"result":{"outcome":{"outcome":"selected","optionId":"allow"}}}');
    t.ws().receive('{"jsonrpc":"2.0","id":8,"result":{"action":"accept"}}');
    t.children[0].stdout.write('{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":9}}\n');
    await flush();
    t.children[0].written.length = 0;
    freshReconnect(t);
    await flush();
    expect(t.children[0].written.map((l) => JSON.parse(l).method)).toEqual(["session/cancel"]);
  });

  // #130: an automatic approval can come back before the request has finished
  // going out. The verdict is the answer to the agent's own request, so it has
  // nothing to wait for here, and no timer of ours can cancel the turn later.
  it("hands the agent a verdict that arrives before the request has finished sending", async () => {
    const t = await initialized();
    const ws = t.ws();
    const sendFrame = ws.send.bind(ws);
    ws.send = (data: string) => {
      sendFrame(data);
      const m = JSON.parse(data);
      if (m.method === "session/request_permission") {
        ws.receive(JSON.stringify({ jsonrpc: "2.0", id: m.id, result: { outcome: { outcome: "selected", optionId: "allow" } } }));
      }
    };
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":10,"method":"session/request_permission","params":{"sessionId":"S1"}}\n');
    await flush();
    vi.advanceTimersByTime(31 * 60_000);
    await flush();
    expect(t.children[0].written.map((l) => JSON.parse(l))).toEqual([
      { jsonrpc: "2.0", id: 10, result: { outcome: { outcome: "selected", optionId: "allow" } } },
    ]);
  });

  it("gives the agent this process's own directory, whatever AgentRQ sends", async () => {
    const t = await connected({ cwd: "/home/文档 é" });
    t.ws().receive('{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/home/%E6%96%87%E6%A1%A3%20%C3%A9","mcpServers":[]}}');
    t.ws().receive('{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"S","cwd":"/elsewhere","mcpServers":[]}}');
    await flush();
    expect(t.children[0].written.map((l) => JSON.parse(l).params.cwd)).toEqual(["/home/文档 é", "/home/文档 é"]);
    expect(t.ws().init.headers["X-AgentRQ-Cwd"]).toBe("/home/%E6%96%87%E6%A1%A3 %C3%A9");
  });

  it("hands every session the servers from .mcp.json, as far as the agent can take them", async () => {
    const t = await connected({
      cwd: "/work",
      mcpServers: [
        { name: "agentrq-workspace", type: "http", url: "https://w/mcp?token=t" },
        { name: "files", type: "stdio", command: "npx", args: ["-y", "fs-mcp"] },
      ],
    });
    const newSession = (id: number) =>
      JSON.stringify({
        jsonrpc: "2.0",
        id,
        method: "session/new",
        params: { mcpServers: [{ type: "http", name: "agentrq-workspace", url: "https://w/mcp", headers: [] }] },
      });
    const params = () => t.children[0].written.map((l) => JSON.parse(l).params);

    // Before the agent has said anything about its transports, an http server
    // goes over as the stdio bridge, which every agent must be able to start.
    t.ws().receive(newSession(1));
    await flush();
    const first = params()[0];
    expect(first.cwd).toBe("/work");
    expect(first.mcpServers.map((s: any) => [s.name, s.type, s.args?.at(-1)])).toEqual([
      ["agentrq-workspace", undefined, "--mcp-bridge"],
      ["files", undefined, "fs-mcp"],
    ]);
    expect(first.mcpServers[0].env.slice(0, 2)).toEqual([
      { name: "ACP_GATEWAY_BRIDGE_URL", value: "https://w/mcp?token=t" },
      { name: "ACP_GATEWAY_BRIDGE_TRANSPORT", value: "http" },
    ]);

    // An agent that says it speaks http gets the server as it is, and so do
    // the servers AgentRQ names itself.
    t.ws().receive('{"jsonrpc":"2.0","id":2,"method":"initialize","params":{}}');
    t.children[0].stdout.write('{"jsonrpc":"2.0","id":2,"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":true}}}}\n');
    await flush();
    t.ws().receive(
      '{"jsonrpc":"2.0","id":3,"method":"session/new","params":{"mcpServers":[{"type":"http","name":"agentrq","url":"https://w/mcp","headers":[]}]}}',
    );
    await flush();
    expect(params()[2].mcpServers).toEqual([
      { type: "http", name: "agentrq-workspace", url: "https://w/mcp?token=t", headers: [] },
      { name: "files", command: "npx", args: ["-y", "fs-mcp"], env: [] },
      { type: "http", name: "agentrq", url: "https://w/mcp", headers: [] },
    ]);
  });

  it("bridges the servers AgentRQ names itself for an agent that does not speak http, with no .mcp.json", async () => {
    const t = await connected({ cwd: "/work" });
    const params = () => t.children[0].written.map((l) => JSON.parse(l).params);
    t.ws().receive(
      '{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"mcpServers":[{"type":"http","name":"agentrq-workspace","url":"https://w/mcp","headers":[{"name":"Authorization","value":"Bearer t"}]}]}}',
    );
    await flush();
    const [s] = params()[0].mcpServers;
    expect([s.name, s.type, s.args.at(-1)]).toEqual(["agentrq-workspace", undefined, "--mcp-bridge"]);
    expect(s.env[2]).toEqual({ name: "ACP_GATEWAY_BRIDGE_HEADERS", value: '{"Authorization":"Bearer t"}' });
    // A session request with nothing to change goes through as it came.
    t.ws().receive('{"jsonrpc":"2.0","id":2,"method":"session/new","params":{"mcpServers":[]}}');
    await flush();
    expect(params()[1].mcpServers).toEqual([]);
  });

  it("close 4001 reconnects fresh, and the fresh welcome keeps the agent", async () => {
    const t = await connected();
    t.ws().drop(4001, "grace expired");
    vi.advanceTimersByTime(1000);
    expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
    t.ws().open();
    t.ws().welcome();
    expect(t.children).toHaveLength(1);
  });

  it("a resume it cannot replay reconnects fresh and keeps the agent", async () => {
    const t = await connected();
    t.ws().drop(1006);
    vi.advanceTimersByTime(1000);
    t.ws().open();
    t.ws().welcome({ resumed: true, received: 99 });
    expect(t.children).toHaveLength(1);
    expect(FakeSocket.instances).toHaveLength(3);
    expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
    expect(printed()).toMatch(/can no longer be replayed; reconnecting/);
  });

  describe("an agent that needs a terminal login", () => {
    const refuse = (t: Awaited<ReturnType<typeof start>>) => {
      t.ws().receive(JSON.stringify({ agentrqBridge: "error", error: "auth_required", message: "run --login on this machine" }));
      t.ws().drop(4003, "auth_required");
    };

    it("is logged in at this terminal, then started again on a new connection", async () => {
      const login = vi.fn(async () => {});
      const t = await connected({ login });
      refuse(t);
      await flush();

      expect(login).toHaveBeenCalledTimes(1);
      expect(t.children[0].kill).toHaveBeenCalled();
      expect(t.children).toHaveLength(2);
      expect(FakeSocket.instances).toHaveLength(2);
      expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
      expect(t.exit).not.toHaveBeenCalled();
      expect(printed()).toMatch(/logging it in at this terminal/);
      expect(printed()).not.toMatch(/run --login on this machine/);
    });

    it("stops when the login fails", async () => {
      const t = await connected({ login: vi.fn(async () => Promise.reject(new Error("abandoned"))) });
      refuse(t);
      await t.done;
      expect(printed()).toMatch(/The login did not work: abandoned/);
      expect(t.exit).toHaveBeenCalledWith(1);
    });

    it("stops when a non-Error failure ends the login", async () => {
      const t = await connected({ login: vi.fn(async () => Promise.reject("no")) });
      refuse(t);
      await t.done;
      expect(printed()).toMatch(/The login did not work: no/);
    });

    it("is not logged in again straight after a login", async () => {
      const login = vi.fn(async () => {});
      const t = await connected({ login });
      refuse(t);
      await flush();
      t.ws().open();
      t.ws().welcome();
      refuse(t);
      await t.done;
      expect(login).toHaveBeenCalledTimes(1);
      expect(printed()).toMatch(/run --login on this machine/);
      expect(t.exit).toHaveBeenCalledWith(1);
    });

    it("does not start an agent when the bridge was stopped during the login", async () => {
      let finish!: () => void;
      const t = await connected({ login: vi.fn(() => new Promise<void>((r) => (finish = r))) });
      refuse(t);
      await flush();
      process.emit("SIGTERM");
      finish();
      await flush();
      expect(t.children).toHaveLength(1);
    });

    it("waits a moment for the old agent, which may hold what the login needs", async () => {
      const login = vi.fn(async () => {});
      const t = await connected({ login });
      t.children[0].kill.mockImplementation(() => true);
      refuse(t);
      await flush();
      expect(login).not.toHaveBeenCalled();
      vi.advanceTimersByTime(2000);
      await flush();
      expect(login).toHaveBeenCalledTimes(1);

      // Told to stop meanwhile, it does not begin.
      vi.advanceTimersByTime(6 * 60_000);
      const u = await connected({ login });
      u.children[0].kill.mockImplementation(() => true);
      refuse(u);
      process.emit("SIGTERM");
      vi.advanceTimersByTime(2000);
      await flush();
      expect(login).toHaveBeenCalledTimes(1);
    });

    it("is logged in when it exits before AgentRQ hangs up", async () => {
      const login = vi.fn(async () => {});
      const t = await connected({ login });
      t.ws().receive(JSON.stringify({ agentrqBridge: "error", code: "auth_required", message: "sign in" }));
      t.children[0].emit("exit", 1, null);
      await flush();
      expect(login).toHaveBeenCalledTimes(1);
      expect(t.children[0].kill).not.toHaveBeenCalled();
      expect(t.children).toHaveLength(2);
      expect(printed()).not.toMatch(/Starting it again/);
    });

    it("stops with AgentRQ's instructions in a shell's background", async () => {
      const login = vi.fn(async () => {});
      const t = await connected({ login, inForeground: () => false });
      refuse(t);
      await t.done;
      expect(login).not.toHaveBeenCalled();
      expect(printed()).toMatch(/run --login on this machine/);
    });

    it("stops with AgentRQ's instructions when there is no terminal", async () => {
      const t = await connected();
      refuse(t);
      await t.done;
      expect(printed()).toMatch(/run --login on this machine/);
      expect(t.exit).toHaveBeenCalledWith(1);
    });
  });

  it("ignores what a replaced agent still writes", async () => {
    const t = await connected();
    t.ws().receive('{"agentrqBridge":"restart","reason":"wedged"}');
    t.children[0].stdout.write("stale\n");
    await flush();
    expect(FakeSocket.instances.flatMap((s) => s.data())).toEqual([]);
  });

  it("the restart control frame restarts the agent and reconnects fresh", async () => {
    const t = await connected();
    t.ws().receive('{"agentrqBridge":"restart","reason":"no answer to initialize in 60 s"}');
    expect(t.children[0].kill).toHaveBeenCalled();
    expect(t.children).toHaveLength(2);
    expect(FakeSocket.instances).toHaveLength(2);
    expect(FakeSocket.instances[0].closedWith).toBe(1000);
    expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
    expect(printed()).toMatch(/no answer to initialize in 60 s/);

    // The new agent was started for this connection: its welcome does not restart it again.
    t.ws().open();
    t.ws().welcome({ connectionId: "EF" });
    expect(t.children).toHaveLength(2);
  });

  it("a restart frame without a reason still restarts", async () => {
    const t = await connected();
    t.ws().receive('{"agentrqBridge":"restart"}');
    expect(t.children).toHaveLength(2);
    expect(printed()).toMatch(/AgentRQ asked for it/);
  });

  it("close 4000 restarts the agent and reconnects fresh after the backoff", async () => {
    const t = await connected();
    t.ws().drop(4000);
    expect(t.children).toHaveLength(2);
    vi.advanceTimersByTime(1000);
    expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
    t.ws().open();
    t.ws().welcome();
    expect(t.children).toHaveLength(2);
  });

  it("does not ask to resume once its replay ring has overflowed", async () => {
    const t = await connected();
    t.ws().drop(1006);
    t.children[0].stdout.write(Array.from({ length: 1025 }, (_, i) => `l${i}`).join("\n") + "\n");
    await flush();
    vi.advanceTimersByTime(1000);
    expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
  });

  it("backs off longer after each failed reconnect, and starts again after a welcome", async () => {
    const t = await connected();
    t.ws().drop(1006);
    vi.advanceTimersByTime(1000);
    t.ws().drop(1006);
    vi.advanceTimersByTime(1999);
    expect(FakeSocket.instances).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(FakeSocket.instances).toHaveLength(3);
    t.ws().open();
    t.ws().welcome({ resumed: true, received: 0 });
    t.ws().drop(1001, "server shutting down");
    vi.advanceTimersByTime(1000);
    expect(FakeSocket.instances).toHaveLength(4);
  });

  it("a version mismatch is printed and exits 1", async () => {
    const t = await connected();
    const message = "this agent speaks ACP v2; start it with --acp-version 2";
    t.ws().receive(JSON.stringify({ agentrqBridge: "error", code: "version_mismatch", message }));
    t.ws().drop(4002);
    await t.done;
    expect(printed()).toContain(message);
    expect(t.exit).toHaveBeenCalledWith(1);
    expect(t.children[0].kill).toHaveBeenCalled();
    expect(FakeSocket.instances).toHaveLength(1);
  });

  it("a terminal login requirement is printed and exits 1", async () => {
    const t = await connected();
    const message =
      "the agent needs a terminal login: run npx -y @agentrq/acp-gateway@latest --login --agent x on this machine, then start it again";
    t.ws().receive(JSON.stringify({ agentrqBridge: "error", code: "auth_required", message }));
    t.ws().drop(4003);
    await t.done;
    expect(printed()).toContain(message);
    expect(t.exit).toHaveBeenCalledWith(1);
  });

  it("a fatal error frame exits on the close that follows, whatever its code", async () => {
    const t = await connected();
    t.ws().receive(JSON.stringify({ agentrqBridge: "error", code: "workspace_archived" }));
    t.ws().drop(1000);
    await t.done;
    expect(printed()).toContain("workspace_archived");
    expect(t.exit).toHaveBeenCalledWith(1);
  });

  it("a policy close without an error frame prints its reason and exits 1", async () => {
    const t = await connected();
    t.ws().drop(1008, "too many agent connections");
    await t.done;
    expect(printed()).toContain("AgentRQ closed the connection (1008): too many agent connections");
    expect(t.exit).toHaveBeenCalledWith(1);
  });

  it("a fatal close with no reason still says so", async () => {
    const t = await connected();
    t.ws().drop(4002);
    await t.done;
    expect(printed()).toContain("AgentRQ closed the connection (4002)");
  });

  it("a non-fatal error frame is printed and the bridge reconnects", async () => {
    const t = await connected();
    t.ws().receive(JSON.stringify({ agentrqBridge: "error", code: "server_shutdown", message: "the server is shutting down" }));
    t.ws().receive(JSON.stringify({ agentrqBridge: "error" }));
    t.ws().drop(1001);
    vi.advanceTimersByTime(1000);
    expect(printed()).toContain("the server is shutting down");
    expect(printed()).toContain("unknown error");
    expect(t.exit).not.toHaveBeenCalled();
    expect(FakeSocket.instances).toHaveLength(2);
  });

  it("an agent exit is reported and the agent respawned", async () => {
    const t = await connected();
    t.children[0].stderr.write("boom\npanic: x");
    await flush();
    t.children[0].emit("exit", 1, null);

    const first = FakeSocket.instances[0];
    expect(first.controls()).toEqual([
      { agentrqBridge: "stderr", lines: ["boom", "panic: x"] },
      { agentrqBridge: "exit", code: 1, signal: null },
    ]);
    expect(first.closedWith).toBe(1000);

    vi.advanceTimersByTime(1999);
    expect(t.children).toHaveLength(1);
    vi.advanceTimersByTime(1);
    expect(t.children).toHaveLength(2);
    expect(FakeSocket.instances).toHaveLength(2);
    expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBeUndefined();

    // The respawned agent belongs to the fresh connection: no second restart.
    t.ws().open();
    t.ws().welcome({ connectionId: "GH" });
    expect(t.children).toHaveLength(2);
  });

  it("an agent exit while disconnected cancels the pending reconnect", async () => {
    const t = await connected();
    t.ws().drop(1006);
    t.children[0].emit("exit", 0, null);
    vi.advanceTimersByTime(2000);
    expect(FakeSocket.instances).toHaveLength(2);
    expect(t.children).toHaveLength(2);
  });

  it("an agent that cannot be started counts as an exit", async () => {
    const t = await connected();
    t.children[0].emit("error", new Error("spawn agent ENOENT"));
    t.children[0].emit("exit", -2, null);
    expect(printed()).toContain("The agent could not run: spawn agent ENOENT");
    vi.advanceTimersByTime(2000);
    expect(t.children).toHaveLength(2);
  });

  it("five exits within five minutes give up", async () => {
    const t = await connected();
    for (let i = 0; i < 4; i++) {
      t.children[i].stderr.write(`last words ${i}\n`);
      await flush();
      t.children[i].emit("exit", 1, null);
      vi.advanceTimersByTime(60_000);
    }
    expect(t.children).toHaveLength(5);
    t.children[4].stderr.write("final words\n");
    await flush();
    t.children[4].emit("exit", 1, null);
    await t.done;
    expect(t.exit).toHaveBeenCalledWith(1);
    expect(printed()).toMatch(/exited 5 times within 5 minutes; giving up\. Its last output:\nfinal words/);
  });

  it("gives up without a tail when the agent said nothing", async () => {
    const t = await connected();
    for (let i = 0; i < 4; i++) {
      t.children[i].emit("exit", 1, null);
      vi.advanceTimersByTime(60_000);
    }
    t.children[4].emit("exit", 1, null);
    await t.done;
    expect(printed()).toMatch(/giving up\.$/m);
  });

  it("exits spread over more than five minutes keep respawning", async () => {
    const t = await connected();
    for (let i = 0; i < 4; i++) {
      t.children[i].emit("exit", 1, null);
      vi.advanceTimersByTime(60_000);
    }
    vi.advanceTimersByTime(120_000);
    t.children[4].emit("exit", 1, null);
    vi.advanceTimersByTime(60_000);
    expect(t.exit).not.toHaveBeenCalled();
    expect(t.children).toHaveLength(6);
  });

  it("passes the agent's stderr through under --verbose", async () => {
    setVerbose(true);
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    const t = await connected();
    t.children[0].stderr.write("debug line\r\n");
    await flush();
    expect(write).toHaveBeenCalledWith("debug line\r\n");
    write.mockRestore();
  });

  it("refuses to start on Node 20", async () => {
    vi.stubGlobal("WebSocket", undefined);
    const t = await start({ WebSocketImpl: undefined });
    await t.done;
    expect(printed()).toContain("acp-gateway needs Node 22 or newer");
    expect(t.exit).toHaveBeenCalledWith(1);
    expect(t.spawnImpl).not.toHaveBeenCalled();
    expect(t.fetchImpl).not.toHaveBeenCalled();

    const old = await start({ nodeVersion: "20.11.0" });
    await old.done;
    expect(old.spawnImpl).not.toHaveBeenCalled();
  });

  it("the preflight's 426 means go ahead", async () => {
    const t = await start();
    expect(FakeSocket.instances).toHaveLength(1);
    expect(t.children).toHaveLength(1);
  });

  it("a server it cannot reach is left to the socket's own retries", async () => {
    const t = await start({ fetchImpl: vi.fn(async () => Promise.reject(new Error("ECONNREFUSED"))) as any });
    expect(FakeSocket.instances).toHaveLength(1);
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("a bad token is reported with the server's reason, and given up on at once", async () => {
    const t = await start({ fetchImpl: status(401, "not a workspace access token\n") as any });
    await t.done;
    expect(printed()).toContain("AgentRQ refused the workspace token (HTTP 401): not a workspace access token. Giving up");
    expect(t.exit).toHaveBeenCalledWith(1);
    expect(t.spawnImpl).not.toHaveBeenCalled();
  });

  it.each([
    ["workspace is archived", "unarchive the workspace"],
    ["wrong region: this token is from another region (eu): use https://eu.example.com", "point .mcp.json (or --acp-url) at the URL it names"],
  ])("a 403 saying %s is given up on at once", async (body, advice) => {
    const t = await start({ fetchImpl: status(403, body) as any });
    await t.done;
    expect(printed()).toContain(`(HTTP 403): ${body}. Giving up: ${advice}, then start acp-gateway again.`);
    expect(t.exit).toHaveBeenCalledWith(1);
  });

  it.each([
    [404, "404 page not found", "does not offer ACP v1 (update the server), or a proxy has no server to send to yet"],
    [503, "Service Unavailable", "answers HTTP 503"],
    [502, "<html><h1>502 Bad Gateway</h1></html>", "answers HTTP 502"],
    [500, "", "answers HTTP 500"],
    [429, "ip ratelimited", "answers HTTP 429"],
    [400, "Bad Request", "Bad Request. A proxy in front of AgentRQ must pass Upgrade for /api/acp/"],
    [401, "Authorization Required", "answers HTTP 401"],
    [403, "license has expired", "answers HTTP 403"],
    [403, "", "answers HTTP 403"],
  ])("HTTP %i (%s) is said, and tried again", async (code, body, said) => {
    const t = await start({ fetchImpl: status(code, body) as any });
    expect(printed()).toContain(said);
    expect(printed()).toContain("Trying again until AgentRQ answers.");
    expect(FakeSocket.instances).toHaveLength(1);
    expect(t.children).toHaveLength(1);
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("a body that cannot be read is treated as empty", async () => {
    const res = { status: 503, text: () => Promise.reject(new Error("aborted")) };
    const t = await start({ fetchImpl: vi.fn(async () => res) as any });
    expect(printed()).toContain("answers HTTP 503 instead of offering a WebSocket upgrade. Trying again");
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("five reconnects without a welcome run the preflight again, and before every try after", async () => {
    const fetchImpl = status(426);
    const t = await start({ fetchImpl: fetchImpl as any });
    for (let i = 0; i < 4; i++) {
      t.ws().drop(1006);
      await vi.advanceTimersByTimeAsync(1000 * 2 ** i);
    }
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    t.ws().drop(1006);
    await vi.advanceTimersByTimeAsync(16_000);
    expect(fetchImpl).toHaveBeenCalledTimes(2);
    t.ws().drop(1006);
    fetchImpl.mockImplementation(async () => new Response("not a workspace access token", { status: 401 }));
    await vi.advanceTimersByTimeAsync(32_000);
    await t.done;
    expect(fetchImpl).toHaveBeenCalledTimes(3);
    expect(t.exit).toHaveBeenCalledWith(1);
    expect(FakeSocket.instances).toHaveLength(6);
  });

  it("a preflight that passes goes on to reconnect", async () => {
    const t = await start();
    for (let i = 0; i < 5; i++) {
      t.ws().drop(1006);
      await vi.advanceTimersByTimeAsync(1000 * 2 ** i);
    }
    expect(t.fetchImpl).toHaveBeenCalledTimes(2);
    expect(FakeSocket.instances).toHaveLength(6);
  });

  it("a reconnect overtaken by an agent exit during its preflight does not run", async () => {
    let answer!: (r: Response) => void;
    const fetchImpl = status(426);
    const t = await start({ fetchImpl: fetchImpl as any });
    for (let i = 0; i < 4; i++) {
      t.ws().drop(1006);
      await vi.advanceTimersByTimeAsync(1000 * 2 ** i);
    }
    t.ws().drop(1006);
    fetchImpl.mockImplementation(() => new Promise<Response>((r) => (answer = r)));
    await vi.advanceTimersByTimeAsync(16_000);
    t.children[0].emit("exit", 1, null);
    answer(new Response(null, { status: 426 }));
    await flush();
    expect(FakeSocket.instances).toHaveLength(5);
    await vi.advanceTimersByTimeAsync(2000);
    expect(FakeSocket.instances).toHaveLength(6);
  });

  it.each([[404], [426]])("a signal during a reconnect's preflight wins over its answer (%s)", async (code) => {
    let answer!: (r: Response) => void;
    const fetchImpl = status(426);
    const t = await start({ fetchImpl: fetchImpl as any });
    for (let i = 0; i < 4; i++) {
      t.ws().drop(1006);
      await vi.advanceTimersByTimeAsync(1000 * 2 ** i);
    }
    t.ws().drop(1006);
    fetchImpl.mockImplementation(() => new Promise<Response>((r) => (answer = r)));
    await vi.advanceTimersByTimeAsync(16_000);
    process.emit("SIGTERM");
    answer(new Response(null, { status: code }));
    await flush();
    await flush();
    expect(t.exit).toHaveBeenCalledTimes(1);
    expect(t.exit).toHaveBeenCalledWith(0);
    expect(FakeSocket.instances).toHaveLength(5);
  });

  it("reports only the agent's last 40 stderr lines", async () => {
    const t = await connected();
    t.children[0].stderr.write(Array.from({ length: 45 }, (_, i) => `e${i}`).join("\n") + "\n");
    await flush();
    t.children[0].emit("exit", 1, null);
    const [stderr] = FakeSocket.instances[0].controls();
    expect(stderr.lines).toHaveLength(40);
    expect(stderr.lines[0]).toBe("e5");
  });

  it("survives a broken pipe to a dying agent", async () => {
    const t = await connected();
    t.children[0].stdin.emit("error", new Error("write EPIPE"));
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("does not show what of the address signs in", async () => {
    class Throwing {
      constructor(url: string) {
        throw new SyntaxError(`Invalid URL: ${url}`);
      }
    }
    const endpoint = "wss://h/acp?key=secret";
    const fetchImpl = vi.fn(async (url: string) => Promise.reject(new TypeError(`cannot fetch ${url}`))) as any;
    const t = await start({ endpoint, fetchImpl, WebSocketImpl: Throwing as any });
    await t.done;
    expect(printed()).toContain("cannot be reached at https://h/acp (cannot fetch https://h/acp)");
    expect(printed()).toContain("Cannot connect to wss://h/acp: Invalid URL: wss://h/acp");
    expect(printed()).not.toContain("secret");
  });

  it("a socket that cannot be made is reported and exits 1", async () => {
    class Throwing {
      constructor() {
        throw new SyntaxError("Invalid URL");
      }
    }
    const t = await start({ WebSocketImpl: Throwing as any });
    await t.done;
    expect(printed()).toContain("Cannot connect to wss://h/api/acp/v1: Invalid URL");
    expect(t.exit).toHaveBeenCalledWith(1);
    expect(t.children[0].kill).toHaveBeenCalled();
  });

  it("SIGTERM says bye, closes and stops the agent", async () => {
    const t = await connected();
    process.emit("SIGTERM");
    await t.done;
    expect(FakeSocket.instances[0].controls()).toEqual([{ agentrqBridge: "bye" }]);
    expect(FakeSocket.instances[0].closedWith).toBe(1000);
    expect(t.children[0].kill).toHaveBeenCalled();
    expect(t.exit).toHaveBeenCalledWith(0);
    expect(printed()).toContain("Received SIGTERM");

    // Stopped for good: nothing it scheduled runs, and a second signal is a no-op.
    process.emit("SIGINT");
    vi.advanceTimersByTime(120_000);
    expect(t.exit).toHaveBeenCalledTimes(1);
  });

  it("SIGHUP before the socket opens still stops the agent", async () => {
    const t = await start();
    process.emit("SIGHUP");
    await t.done;
    expect(FakeSocket.instances[0].sent).toEqual([]);
    expect(t.children[0].kill).toHaveBeenCalled();
    expect(t.exit).toHaveBeenCalledWith(0);
  });

  it("a full socket pauses the agent's output", async () => {
    const t = await connected();
    const stdout = t.children[0].stdout;
    t.ws().bufferedAmount = 9 * 1024 * 1024;
    stdout.write("big\n");
    await flush();
    expect(stdout.isPaused()).toBe(true);

    t.ws().bufferedAmount = 2 * 1024 * 1024;
    vi.advanceTimersByTime(50);
    expect(stdout.isPaused()).toBe(true);

    t.ws().bufferedAmount = 0;
    vi.advanceTimersByTime(50);
    expect(stdout.isPaused()).toBe(false);
  });

  it("a dropped socket releases a paused agent", async () => {
    const t = await connected();
    t.ws().bufferedAmount = 9 * 1024 * 1024;
    t.children[0].stdout.write("big\n");
    await flush();
    t.ws().drop(1006);
    vi.advanceTimersByTime(50);
    expect(t.children[0].stdout.isPaused()).toBe(false);
  });

  it("ignores events from a socket it already replaced", async () => {
    const t = await connected();
    const old = t.ws();
    old.drop(1006);
    old.receive('{"n":1}');
    old.drop(1006);
    expect(t.children[0].written).toEqual([]);
    vi.advanceTimersByTime(1000);
    expect(FakeSocket.instances).toHaveLength(2);
  });

  it("a signal during initial preflight stops cleanly without spawning agent", async () => {
    let answer!: (r: Response) => void;
    const fetchImpl = vi.fn(() => new Promise<Response>((r) => (answer = r)));
    const t = await start({ fetchImpl: fetchImpl as any });
    process.emit("SIGTERM");
    answer(new Response(null, { status: 426 }));
    await t.done;
    expect(t.exit).toHaveBeenCalledWith(0);
    expect(t.spawnImpl).not.toHaveBeenCalled();
    expect(FakeSocket.instances).toHaveLength(0);
  });

  it("survives unexpected socket send failure without crashing", async () => {
    const t = await connected();
    t.ws().send = vi.fn(() => {
      throw new Error("WebSocket closed");
    });
    t.children[0].stdout.write("line\n");
    await flush();
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("survives unexpected socket send failure in sendControl without crashing", async () => {
    const t = await connected();
    t.ws().send = vi.fn(() => {
      throw new Error("Socket error");
    });
    t.children[0].stdout.write("x".repeat(17 * 1024 * 1024) + "\n");
    await flush();
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("prints non-verbose summaries for connection, agent readiness, tasks, permissions, elicitations, and turn completion", async () => {
    const t = await connected();
    expect(printed()).toContain("[acp-gateway] Connected to AgentRQ; waiting for tasks...");

    // 1. Agent initialization summary
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "init-1", method: "initialize", params: {} }));
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "init-1",
        result: { agentInfo: { title: "Gemini CLI", version: "1.2.3" } },
      }) + "\n",
    );
    await flush();
    expect(printed()).toContain("[acp-gateway] Agent ready: Gemini CLI v1.2.3");

    // 2. Incoming task prompt announcement
    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 10,
        method: "session/prompt",
        params: {
          sessionId: "s-1",
          prompt: [{ type: "text", text: "[Task 0lzWBUu5TV2]\nShare summaries when not in verbose mode" }],
        },
      }),
    );
    expect(printed()).toContain("[task 0lzWBUu5TV2] Share summaries when not in verbose mode");

    // 3. Tool call title remembered from session/update + permission request + verdict
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        method: "session/update",
        params: {
          sessionId: "s-1",
          update: { sessionUpdate: "tool_call", toolCallId: "tc-1", title: "Run npm test" },
        },
      }) + "\n",
    );
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "perm-1",
        method: "session/request_permission",
        params: {
          sessionId: "s-1",
          toolCall: { toolCallId: "tc-1" },
          options: [{ optionId: "allow-once", kind: "allow_once", name: "Allow" }],
        },
      }) + "\n",
    );
    await flush();
    expect(printed()).toContain("🔐 ACP Permission requested: Run npm test (ID: tc-1)");
    expect(printed()).toContain("⌛ Waiting for human approval in the agentrq dashboard...");

    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "perm-1",
        result: { outcome: { outcome: "selected", optionId: "allow-once" } },
      }),
    );
    expect(printed()).toContain("✅ Permission verdict received: allow-once");

    // Permission request with explicit title, explicit name, no toolCallId, and cancelled outcome
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "perm-title",
        method: "session/request_permission",
        params: {
          sessionId: "s-1",
          toolCall: { title: "Explicit Title" },
        },
      }) + "\n",
    );
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "perm-2",
        method: "session/request_permission",
        params: {
          sessionId: "s-1",
          toolCall: { name: "WriteFile" },
        },
      }) + "\n",
    );
    await flush();
    expect(printed()).toContain("🔐 ACP Permission requested: Explicit Title");
    expect(printed()).toContain("🔐 ACP Permission requested: WriteFile");
    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "perm-2",
        result: { outcome: { outcome: "cancelled" } },
      }),
    );
    expect(printed()).toContain("✅ Permission verdict received: cancelled");

    // Permission request with fallback Unknown Tool and response without outcome
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "perm-3",
        method: "session/request_permission",
        params: { sessionId: "s-1" },
      }) + "\n",
    );
    await flush();
    expect(printed()).toContain("🔐 ACP Permission requested: Unknown Tool");
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "perm-3", result: {} }));

    // 4. Elicitation request (with explicit mode/message and with defaults)
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "elicit-1",
        method: "elicitation/create",
        params: { sessionId: "s-1", mode: "url", message: "Authenticate with GitHub" },
      }) + "\n",
    );
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "elicit-2",
        method: "elicitation/create",
        params: { sessionId: "s-1" },
      }) + "\n",
    );
    await flush();
    expect(printed()).toContain("[acp] Elicitation requested (mode=url): Authenticate with GitHub");
    expect(printed()).toContain("[acp] Elicitation requested (mode=form): ");

    // 5. Turn completion summary
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 10,
        result: { stopReason: "end_turn" },
      }) + "\n",
    );
    await flush();
    expect(printed()).toContain("[task 0lzWBUu5TV2] Finished: end_turn");
  });

  it("handles prompt error responses, cancelled prompts, and fallback agent labels", async () => {
    const t = await start({ agentId: "", acpCmdArgs: [""] });
    t.ws().open();
    t.ws().welcome({ connectionId: "AB" });

    // Initialize with empty agentInfo and empty agentId/acpCmdArgs fallback
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} }));
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: 1, result: {} }) + "\n");
    await flush();
    expect(printed()).toContain("[acp-gateway] Agent ready");

    // Prompt that errors with message, code, or unknown
    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 20,
        method: "session/prompt",
        params: { sessionId: "s-1", prompt: [{ type: "text", text: "plain task" }] },
      }),
    );
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 20,
        error: { code: -32603, message: "rate limited" },
      }) + "\n",
    );
    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 21,
        method: "session/prompt",
        params: { sessionId: "s-1", prompt: [{ type: "text", text: "second task" }] },
      }),
    );
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 21,
        error: { code: -32001 },
      }) + "\n",
    );
    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 22,
        method: "session/prompt",
        params: { sessionId: "s-1", prompt: [{ type: "text", text: "third task" }] },
      }),
    );
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 22,
        error: {},
      }) + "\n",
    );
    // Prompt that returns neither stopReason nor error, or is cancelled via $/cancel_request
    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 23,
        method: "session/prompt",
        params: { sessionId: "s-1", prompt: [{ type: "text", text: "fourth task" }] },
      }),
    );
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: 23, result: {} }) + "\n");
    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: 24,
        method: "session/prompt",
        params: { sessionId: "s-1", prompt: [{ type: "text", text: "cancelled task" }] },
      }),
    );
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: 24 } }));
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: 24, result: { stopReason: "cancelled" } }) + "\n");
    await flush();

    expect(printed()).toContain("[task] Finished: error (rate limited)");
    expect(printed()).toContain("[task] Finished: error (-32001)");
    expect(printed()).toContain("[task] Finished: error (unknown)");
    expect(printed()).not.toContain("Finished: cancelled");
  });

  it("streams the agent's stderr during authenticate and relays a loopback OAuth redirect when interactive", async () => {
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    let resolveAsk!: (s: string) => void;
    const askUntil = vi.fn(
      (_q: string, signal: AbortSignal) =>
        new Promise<string>((resolve, reject) => {
          resolveAsk = resolve;
          signal.addEventListener("abort", () => reject(new Error("aborted")));
        }),
    );

    const t = await start({ askUntil });
    t.ws().open();
    t.ws().welcome({ connectionId: "AB" });

    // AgentRQ sends an authenticate request
    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "auth-1",
        method: "authenticate",
        params: { methodId: "google-login" },
      }),
    );
    expect(printed()).toContain("[auth] The agent requires authentication (google-login); waiting for sign-in...");

    // While authenticate is in flight, agent stderr is forwarded even without --verbose
    const oauthLine =
      "Open the following link: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43123%2Foauth-callback\n";
    t.children[0].stderr.write(oauthLine);
    await flush();
    expect(write).toHaveBeenCalledWith(oauthLine);
    expect(printed()).toContain("Signing in from a browser on another computer?");
    expect(askUntil).toHaveBeenCalledTimes(1);

    // Additional stderr chunk while already relaying does not start a second relay
    t.children[0].stderr.write("still waiting...\n");
    await flush();
    expect(askUntil).toHaveBeenCalledTimes(1);

    // Agent finishes authentication on its own (or after redirect), aborting askUntil
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "auth-1", result: {} }) + "\n");
    await flush();
    expect(printed()).toContain('[auth] Logged in with "google-login".');

    // Once authenticate is complete, stderr is no longer forwarded in non-verbose mode
    write.mockClear();
    t.children[0].stderr.write("quiet again\n");
    await flush();
    expect(write).not.toHaveBeenCalled();

    // Authenticate with default methodId and error responses (message, code, unknown)
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "auth-2", method: "authenticate", params: {} }));
    t.ws().receive(
      JSON.stringify({ jsonrpc: "2.0", id: "auth-3", method: "authenticate", params: { methodId: "oauth" } }),
    );
    t.children[0].stdout.write(
      JSON.stringify({ jsonrpc: "2.0", id: "auth-2", error: { code: -32000, message: "denied" } }) + "\n",
    );
    t.children[0].stdout.write(
      JSON.stringify({ jsonrpc: "2.0", id: "auth-3", error: { code: -32001 } }) + "\n",
    );
    t.ws().receive(
      JSON.stringify({ jsonrpc: "2.0", id: "auth-4", method: "authenticate", params: { methodId: "oauth" } }),
    );
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "auth-4", error: {} }) + "\n");
    await flush();
    expect(printed()).toContain("[auth] Authentication failed (default): denied");
    expect(printed()).toContain("[auth] Authentication failed (oauth): -32001");
    expect(printed()).toContain("[auth] Authentication failed (oauth): unknown");

    write.mockRestore();
    void resolveAsk;
  });

  it("cancels an in-flight OAuth relay prompt immediately when the agent exits", async () => {
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    let capturedSignal: AbortSignal | undefined;
    const askUntil = vi.fn(
      (_q: string, signal: AbortSignal) =>
        new Promise<string>((_resolve, reject) => {
          capturedSignal = signal;
          signal.addEventListener("abort", () => reject(new Error("aborted")));
        }),
    );

    const t = await start({ askUntil });
    t.ws().open();
    t.ws().welcome({ connectionId: "AB" });

    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "auth-exit",
        method: "authenticate",
        params: { methodId: "google-login" },
      }),
    );
    t.children[0].stderr.write(
      "Open: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43123%2Fcb\n",
    );
    await flush();
    expect(askUntil).toHaveBeenCalledTimes(1);
    expect(capturedSignal?.aborted).toBe(false);

    // Agent exits before respawn delay completes: auth prompt must abort immediately, not stay open during backoff.
    t.children[0].emit("exit", 1, null);
    await flush();
    expect(capturedSignal?.aborted).toBe(true);
    write.mockRestore();
  });

  it("bounds remembered tool call titles with LRU eviction", async () => {
    const t = await connected();

    for (let i = 0; i < 1024; i++) {
      t.children[0].stdout.write(
        JSON.stringify({
          jsonrpc: "2.0",
          method: "session/update",
          params: {
            sessionId: "s-1",
            update: { sessionUpdate: "tool_call", toolCallId: `tc-${i}`, title: `Tool ${i}` },
          },
        }) + "\n",
      );
    }
    // Refresh tc-0 so tc-1 becomes the least-recently-used entry, then insert a 1025th entry.
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        method: "session/update",
        params: {
          sessionId: "s-1",
          update: { sessionUpdate: "tool_call_update", toolCallId: "tc-0", title: "Refreshed Tool 0" },
        },
      }) + "\n",
    );
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        method: "session/update",
        params: {
          sessionId: "s-1",
          update: { sessionUpdate: "tool_call", toolCallId: "tc-1024", title: "Tool 1024" },
        },
      }) + "\n",
    );

    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "perm-evicted",
        method: "session/request_permission",
        params: { sessionId: "s-1", toolCall: { toolCallId: "tc-1" } },
      }) + "\n",
    );
    t.children[0].stdout.write(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "perm-kept",
        method: "session/request_permission",
        params: { sessionId: "s-1", toolCall: { toolCallId: "tc-0" } },
      }) + "\n",
    );
    await flush();

    expect(printed()).toContain("🔐 ACP Permission requested: Unknown Tool (ID: tc-1)");
    expect(printed()).toContain("🔐 ACP Permission requested: Refreshed Tool 0 (ID: tc-0)");
  });

  it("surfaces loopback OAuth stderr during session/new and relays when interactive", async () => {
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    let capturedSignal: AbortSignal | undefined;
    const askUntil = vi.fn(
      (_q: string, signal: AbortSignal) =>
        new Promise<string>((_resolve, reject) => {
          capturedSignal = signal;
          signal.addEventListener("abort", () => reject(new Error("aborted")));
        }),
    );

    const t = await start({ askUntil });
    t.ws().open();
    t.ws().welcome({ connectionId: "AB" });

    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-1", method: "session/new", params: { mcpServers: [] } }));
    await flush();

    // Partial chunk before newline is buffered silently rather than leaking partial lines prematurely
    t.children[0].stderr.write("Open the following link to authenticate: https://accounts.google.com/o/oauth2/v2/auth?");
    await flush();
    expect(write).not.toHaveBeenCalled();

    // Completing the line flushes buffered stderr, forwards to AgentRQ, and starts OAuth relay
    t.children[0].stderr.write("redirect_uri=http%3A%2F%2F127.0.0.1%3A43123%2Fcb\n");
    await flush();
    expect(write).toHaveBeenCalledWith(
      "Open the following link to authenticate: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43123%2Fcb\n",
    );
    expect(printed()).toContain("[auth] The agent started browser sign-in during session setup; waiting for sign-in...");
    expect(askUntil).toHaveBeenCalledTimes(1);
    expect(capturedSignal?.aborted).toBe(false);
    expect(t.ws().controls()).toEqual([
      {
        agentrqBridge: "stderr",
        lines: [
          "Open the following link to authenticate: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43123%2Fcb",
        ],
      },
      {
        agentrqBridge: "stderr",
        lines: ["[auth] The agent started browser sign-in during session setup; waiting for sign-in..."],
      },
    ]);

    // Subsequent stderr streams straight through while session/new is still waiting
    write.mockClear();
    t.children[0].stderr.write("waiting for browser...\n");
    await flush();
    expect(write).toHaveBeenCalledWith("waiting for browser...\n");

    // Completing session/new aborts the relay prompt and stops stderr forwarding
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "snew-1", result: { sessionId: "s-1" } }) + "\n");
    await flush();
    expect(capturedSignal?.aborted).toBe(true);

    write.mockClear();
    t.children[0].stderr.write("quiet after session/new\n");
    await flush();
    expect(write).not.toHaveBeenCalled();

    write.mockRestore();
  });

  it("warns when session/new triggers headless browser OAuth and reports stall timer", async () => {
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    const t = await connected();

    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-h", method: "session/new", params: { mcpServers: [] } }));
    t.children[0].stderr.write(
      "Open: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43124%2F\n",
    );
    await flush();

    expect(printed()).toContain(
      "[auth] The agent started browser sign-in during session setup, but no interactive terminal is attached; run `acp-gateway --login` to re-authenticate.",
    );

    // Extra chunk does not duplicate the warning; advancing 15s reports waiting for browser sign-in
    t.children[0].stderr.write("still waiting...\n");
    vi.advanceTimersByTime(15_000);
    await flush();

    expect(printed()).toContain("[acp-gateway] session/new is still waiting on the agent after 15 s (waiting for browser sign-in).");
    expect(t.ws().controls()).toContainEqual({
      agentrqBridge: "stderr",
      lines: ["[acp-gateway] session/new is still waiting on the agent after 15 s (waiting for browser sign-in)."],
    });

    write.mockRestore();
  });

  it("warns on silent session/new stalls, logs completion, and handles verbose OAuth detection", async () => {
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    const t = await connected();

    // Silent stall: no stderr output for 15s
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-silent", method: "session/new", params: { mcpServers: [] } }));
    vi.advanceTimersByTime(15_000);
    await flush();

    expect(printed()).toContain(
      "[acp-gateway] session/new is still waiting on the agent after 15 s (no output on stderr; if the agent is stuck on login, run `acp-gateway --login` or pass --verbose).",
    );

    vi.advanceTimersByTime(5_000);
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "snew-silent", result: { sessionId: "s-2" } }) + "\n");
    await flush();
    expect(printed()).toContain("[acp-gateway] session/new completed after 20 s.");

    // Stall after non-OAuth stderr (partial line without trailing newline)
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-log", method: "session/load", params: { sessionId: "s-2", mcpServers: [] } }));
    t.children[0].stderr.write("loading history...\r\n");
    t.children[0].stderr.write("still loading");
    vi.advanceTimersByTime(15_000);
    await flush();
    expect(write).toHaveBeenCalledWith("loading history...\r\nstill loading");
    expect(write).toHaveBeenCalledWith("\n");
    expect(printed()).toContain("[acp-gateway] session/load is still waiting on the agent after 15 s.");

    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "snew-log", result: {} }) + "\n");
    await flush();

    // Under --verbose, OAuth detection does not double-flush already streamed stderr
    setVerbose(true);
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-v", method: "session/new", params: { mcpServers: [] } }));
    t.children[0].stderr.write(
      "Open: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43125%2F\n",
    );
    await flush();
    expect(printed()).toContain("no interactive terminal is attached");

    write.mockRestore();
  });

  it("flushes stderr when session/new fails or is cancelled across epochs and stays quiet on fast opens", async () => {
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    const t = await connected();

    // Fast clean session/new writes debug stderr silently and clears its buffer
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-ok", method: "session/new", params: { mcpServers: [] } }));
    t.children[0].stderr.write("harmless init\n");
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "snew-ok", result: { sessionId: "s-ok" } }) + "\n");
    await flush();
    expect(write).not.toHaveBeenCalled();

    // Failed session/new flushes its buffered stderr and reports error message/code/unknown
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-err1", method: "session/new", params: { mcpServers: [] } }));
    t.children[0].stderr.write("token expired\n");
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "snew-err1", error: { code: -32000, message: "auth failed" } }) + "\n");
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-err2", method: "session/new", params: { mcpServers: [] } }));
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "snew-err2", error: { code: -32603 } }) + "\n");
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-err3", method: "session/new", params: { mcpServers: [] } }));
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "snew-err3", error: {} }) + "\n");
    await flush();

    expect(write).toHaveBeenCalledWith("token expired\n");
    expect(printed()).toContain("[acp-gateway] session/new failed: auth failed");
    expect(printed()).toContain("[acp-gateway] session/new failed: -32603");
    expect(printed()).toContain("[acp-gateway] session/new failed: unknown");

    // Overlapping authenticate + session/new keeps watch alive until both finish
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "auth-ov", method: "authenticate", params: { methodId: "oauth" } }));
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-ov", method: "session/new", params: { mcpServers: [] } }));
    t.children[0].stderr.write(
      "Open: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43126%2F\n",
    );
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "auth-ov", result: {} }) + "\n");
    await flush();
    expect(printed()).not.toContain("during session setup");

    // Cancelling an epoch=0 session/new flushes stderr and suppresses later stall warning
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: "snew-ov" } }));
    await flush();
    expect(printed()).toContain("[acp-gateway] session/new was cancelled while waiting on the agent.");

    // Unrelated response/cancel does not fail, and epoch > 0 cancel rewrites & clears watch
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: "unknown" } }));
    t.ws().drop(4001);
    vi.advanceTimersByTime(1000);
    t.ws().open();
    t.ws().welcome();
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: 7, method: "session/new", params: { mcpServers: [] } }));
    // Second concurrent session/new tests tidySessionOpenWatch while another remains open
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: 8, method: "session/new", params: { mcpServers: [] } }));
    t.children[0].stderr.write("\r\n");
    t.children[0].stdout.write(JSON.stringify({ jsonrpc: "2.0", id: "1:8", result: { sessionId: "s-8" } }) + "\n");
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: 7 } }));
    vi.advanceTimersByTime(15_000);
    await flush();

    expect(printed()).not.toContain("still waiting on the agent");

    write.mockRestore();
  });

  it("aborts OAuth relay and stops stderr forwarding when $/cancel_request cancels authenticate", async () => {
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    let capturedSignal: AbortSignal | undefined;
    const askUntil = vi.fn(
      (_q: string, signal: AbortSignal) =>
        new Promise<string>((_resolve, reject) => {
          capturedSignal = signal;
          signal.addEventListener("abort", () => reject(new Error("aborted")));
        }),
    );

    const t = await connected({ askUntil });
    t.ws().receive(
      JSON.stringify({
        jsonrpc: "2.0",
        id: "auth-cancel",
        method: "authenticate",
        params: { methodId: "google-login" },
      }),
    );
    t.children[0].stderr.write(
      "Open: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43127%2Fcb\n",
    );
    await flush();
    expect(askUntil).toHaveBeenCalledTimes(1);
    expect(capturedSignal?.aborted).toBe(false);

    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: "auth-cancel" } }));
    await flush();
    expect(capturedSignal?.aborted).toBe(true);

    write.mockClear();
    t.children[0].stderr.write("after cancel\n");
    await flush();
    expect(write).not.toHaveBeenCalled();

    write.mockRestore();
  });

  describe("a browser sign-in", () => {
    const page = (port: number) => `Open https://x/?redirect_uri=http%3A%2F%2F127.0.0.1%3A${port}%2Fcb\n`;
    const asks = (t: Awaited<ReturnType<typeof start>>, id: number, method: string) =>
      t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id, method, params: { mcpServers: [] } }));
    const signals: AbortSignal[] = [];
    const askUntil = (_q: string, signal: AbortSignal) => {
      signals.push(signal);
      return new Promise<string>((_, reject) => signal.addEventListener("abort", () => reject(new Error("aborted"))));
    };
    const asked = () => signals.map((signal) => !signal.aborted);

    beforeEach(() => {
      signals.length = 0;
      vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    });
    afterEach(() => void vi.mocked(process.stderr.write).mockRestore());

    const answers = (t: Awaited<ReturnType<typeof start>>, id: number | string, answer: object) =>
      t.children[0].stdout.write(`${JSON.stringify({ jsonrpc: "2.0", id, ...answer })}\n`);
    const failed = { error: { code: 1, message: "sign in" } };

    it("is asked about for the latest page, until the agent is signed in", async () => {
      const t = await connected({ askUntil });
      asks(t, 1, "session/new");
      // Much may follow it at once.
      t.children[0].stderr.write(page(1) + "x\n".repeat(9000));
      await flush();
      expect(asked()).toEqual([true]);
      expect(vi.mocked(process.stderr.write).mock.calls.join("")).toContain(page(1));
      asks(t, 2, "authenticate");
      t.children[0].stderr.write(page(2));
      await flush();
      t.children[0].stderr.write(page(2));
      await flush();
      expect(asked()).toEqual([false, true]);
      expect(printed()).toContain("Its last page, on 127.0.0.1:2,");
      answers(t, 2, { result: {} });
      await flush();
      expect(asked()).toEqual([false, false]);
    });

    it("is over with the last request that may wait for it", async () => {
      const t = await connected({ askUntil });
      asks(t, 1, "session/new");
      t.children[0].stderr.write(page(1));
      await flush();
      asks(t, 2, "session/new");
      asks(t, 3, "authenticate");
      t.ws().receive('{"jsonrpc":"2.0","method":"$/cancel_request","params":{"requestId":1}}');
      answers(t, 2, failed);
      await flush();
      expect(asked()).toEqual([true]);
      answers(t, 3, failed);
      await flush();
      expect(asked()).toEqual([false]);
    });

    it("is asked about again when the page is shown again after an answer", async () => {
      const once = vi.fn(async () => Promise.reject(new Error("gave up")));
      const t = await connected({ askUntil: once });
      asks(t, 1, "authenticate");
      t.children[0].stderr.write(page(1));
      await flush();
      expect(once).toHaveBeenCalledTimes(1);
      t.children[0].stderr.write(page(1));
      await flush();
      expect(once).toHaveBeenCalledTimes(2);
    });

    it("outlives the connection it came on", async () => {
      const t = await connected({ askUntil });
      asks(t, 1, "session/new");
      t.children[0].stderr.write(page(1));
      await flush();
      t.ws().drop(4001, "grace expired");
      vi.advanceTimersByTime(1000);
      t.ws().open();
      t.ws().welcome();
      await flush();
      expect(asked()).toEqual([true]);
      t.children[0].stderr.write(page(2));
      await flush();
      expect(asked()).toEqual([false, true]);
      expect(vi.mocked(process.stderr.write).mock.calls.join("")).toContain(page(2));
      // A new page that goes back to the same place is shown, and asked about once.
      asks(t, 2, "session/new");
      vi.mocked(process.stderr.write).mockClear();
      const told = () => t.ws().sent.join("").split("started browser sign-in").length - 1;
      const before = told();
      t.children[0].stderr.write(page(2));
      await flush();
      expect(vi.mocked(process.stderr.write).mock.calls.join("")).toContain(page(2));
      t.children[0].stderr.write(page(2));
      await flush();
      expect(told()).toBe(before + 1);
      expect(asked()).toEqual([false, true]);
      answers(t, 1, { result: { sessionId: "s" } });
      answers(t, "1:2", { result: { sessionId: "s" } });
      await flush();
      expect(asked()).toEqual([false, false]);
    });

    it("is only told of in a shell's background, where asking would suspend the gateway", async () => {
      const t = await connected({ askUntil, inForeground: () => false });
      asks(t, 1, "session/new");
      t.children[0].stderr.write(page(1));
      await flush();
      expect(asked()).toEqual([]);
      expect(printed()).toContain("no interactive terminal is attached");
    });
  });

  it("clears OAuth relay and session stall watches before terminal login and ignores replaced-agent stderr", async () => {
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    let capturedSignal: AbortSignal | undefined;
    const askUntil = vi.fn(
      (_q: string, signal: AbortSignal) =>
        new Promise<string>((_resolve, reject) => {
          capturedSignal = signal;
          signal.addEventListener("abort", () => reject(new Error("aborted")));
        }),
    );
    let finishLogin!: () => void;
    const login = vi.fn(() => new Promise<void>((r) => (finishLogin = r)));

    const t = await connected({ askUntil, login });
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-login", method: "session/new", params: { mcpServers: [] } }));
    t.children[0].stderr.write(
      "Open: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43128%2Fcb\n",
    );
    await flush();
    expect(capturedSignal?.aborted).toBe(false);

    // Server sends auth_required and closes socket: logInAndRestart must abort relay & clear stall timers before awaiting login.
    t.ws().receive(JSON.stringify({ agentrqBridge: "error", code: "auth_required", message: "sign in" }));
    t.ws().drop(4002);
    await flush();

    expect(login).toHaveBeenCalledTimes(1);
    expect(capturedSignal?.aborted).toBe(true);

    // Late stderr from the killed agent and elapsed 15s timer while login() is running must be ignored.
    write.mockClear();
    t.children[0].stderr.write("late dying stderr\n");
    vi.advanceTimersByTime(15_000);
    await flush();

    expect(write).not.toHaveBeenCalled();
    expect(printed()).not.toContain("still waiting on the agent");

    finishLogin();
    await flush();
    expect(t.children).toHaveLength(2);

    write.mockRestore();
  });

  it("ignores late stderr from a replaced agent after a bridge restart", async () => {
    const write = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
    const t = await connected();

    t.ws().receive(JSON.stringify({ agentrqBridge: "restart", reason: "upgrade" }));
    vi.advanceTimersByTime(0);
    t.ws().open();
    t.ws().welcome();
    expect(t.children).toHaveLength(2);

    // Open a session on the new agent, then emit late OAuth stderr on the replaced child: must not touch the new agent.
    t.ws().receive(JSON.stringify({ jsonrpc: "2.0", id: "snew-2", method: "session/new", params: { mcpServers: [] } }));
    write.mockClear();
    t.children[0].stderr.write(
      "Open: https://accounts.google.com/o/oauth2/v2/auth?redirect_uri=http%3A%2F%2F127.0.0.1%3A43129%2Fcb\n",
    );
    await flush();

    expect(write).not.toHaveBeenCalled();
    expect(printed()).not.toContain("started browser sign-in");

    write.mockRestore();
  });
});



describe("an AgentRQ that is away for a while", () => {
  /** Fails whatever socket is open, then waits for the next one; the wait it took, in ms. */
  const failAndWait = async () => {
    const before = FakeSocket.instances.length;
    FakeSocket.instances[before - 1].drop(1006);
    let waited = 0;
    while (FakeSocket.instances.length === before && waited < 300_000) {
      await vi.advanceTimersByTimeAsync(500);
      waited += 500;
    }
    return waited;
  };

  it("is tried for as long as it takes, with waits growing to half a minute, and connected to again", async () => {
    const fetchImpl = status(503, "Service Unavailable");
    const t = await connected();
    t.ws().drop(1001, "server shutting down");
    await vi.advanceTimersByTimeAsync(1000);
    t.fetchImpl.mockImplementation(fetchImpl);
    const waits: number[] = [];
    for (let i = 0; i < 30; i++) waits.push(await failAndWait());
    expect(waits.slice(0, 5)).toEqual([2000, 4000, 8000, 16_000, 30_000]);
    expect(Math.max(...waits)).toBe(30_000);
    expect(t.exit).not.toHaveBeenCalled();
    // Said once, not at every try.
    expect(printed().match(/answers HTTP 503/g)).toHaveLength(1);

    t.ws().open();
    t.ws().welcome({ resumed: true, received: 0 });
    expect(printed()).toContain("AgentRQ answers again.");
    expect(t.children).toHaveLength(1);
  });

  it("names why it cannot be reached, once for as long as the reason holds", async () => {
    const refused = Object.assign(new TypeError("fetch failed"), { cause: { code: "ECONNREFUSED" } });
    const t = await start({ fetchImpl: vi.fn(async () => Promise.reject(refused)) as any });
    for (let i = 0; i < 8; i++) await failAndWait();
    expect(printed().match(/cannot be reached at https:\/\/h\/api\/acp\/v1 \(ECONNREFUSED\)/g)).toHaveLength(1);
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("says the new reason when why it cannot be reached changes", async () => {
    const failing = (code: string) => async () => Promise.reject(Object.assign(new TypeError("fetch failed"), { cause: { code } }));
    const t = await start({ fetchImpl: vi.fn(failing("ECONNREFUSED")) as any });
    t.fetchImpl.mockImplementation(failing("CERT_HAS_EXPIRED"));
    for (let i = 0; i < 6; i++) await failAndWait();
    expect(printed()).toContain("(ECONNREFUSED)");
    expect(printed()).toContain("(CERT_HAS_EXPIRED)");
  });

  it.each([
    ["the machine slept", 60 * 60_000],
    ["the clock was set back", -60 * 60_000],
  ])("\"no access\" does not count the time %s", async (_, jump) => {
    const noAccess = async () => new Response("no access to this workspace", { status: 403 });
    const t = await start({ fetchImpl: vi.fn(noAccess) as any });
    for (let i = 0; i < 5; i++) await failAndWait();
    vi.setSystemTime(Date.now() + jump);
    for (let i = 0; i < 3; i++) await failAndWait();
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("\"no access\" adds nothing for a machine that sleeps again and again", async () => {
    const noAccess = async () => new Response("no access to this workspace", { status: 403 });
    const t = await start({ fetchImpl: vi.fn(noAccess) as any });
    for (let i = 0; i < 5; i++) await failAndWait();
    for (let i = 0; i < 6; i++) {
      vi.setSystemTime(Date.now() + 15 * 60_000);
      await failAndWait();
    }
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("names a failure that has no code, and one that is no Error", async () => {
    await start({ fetchImpl: vi.fn(async () => Promise.reject(new Error("The operation timed out"))) as any });
    expect(printed()).toContain("(The operation timed out)");
    process.emit("SIGTERM");
    await start({ fetchImpl: vi.fn(async () => Promise.reject("boom")) as any });
    expect(printed()).toContain("(boom)");
  });

  it("\"no access\" is believed once it has been the answer for ten minutes", async () => {
    const t = await start({ fetchImpl: status(403, "no access to this workspace\n") as any });
    expect(printed()).toContain("A server that is starting can say so too, so this is given 10 minutes");
    const began = Date.now();
    let ended = 0;
    t.exit.mockImplementation(() => (ended = Date.now() - began));
    while (!t.isDone() && Date.now() - began < 20 * 60_000) await failAndWait();
    expect(ended).toBeGreaterThanOrEqual(10 * 60_000);
    expect(ended).toBeLessThan(12 * 60_000);
    expect(printed()).toContain("no access to this workspace. Giving up: check that the workspace exists");
    expect(t.exit).toHaveBeenCalledWith(1);
  });

  it.each([
    ["another answer", async () => new Response(null, { status: 503 })],
    ["no answer", async () => Promise.reject(new Error("ECONNRESET"))],
  ])("\"no access\" is counted afresh after %s", async (_, between) => {
    const noAccess = async () => new Response("no access to this workspace", { status: 403 });
    const t = await start({ fetchImpl: vi.fn(noAccess) as any });
    const run = async (ms: number) => {
      const began = Date.now();
      while (Date.now() - began < ms) await failAndWait();
    };
    await run(9 * 60_000);
    t.fetchImpl.mockImplementation(between as any);
    await run(2 * 60_000);
    t.fetchImpl.mockImplementation(noAccess);
    await run(9 * 60_000);
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("\"no access\" is counted afresh after a welcome", async () => {
    const t = await start({ fetchImpl: status(403, "no access to this workspace") as any });
    const run = async (ms: number) => {
      const began = Date.now();
      while (Date.now() - began < ms) await failAndWait();
    };
    await run(9 * 60_000);
    t.ws().open();
    t.ws().welcome();
    await run(9 * 60_000);
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("says so when the GET passes and the socket still never comes up", async () => {
    await start();
    for (let i = 0; i < 5; i++) await failAndWait();
    // One passing GET with a failing socket is also how an outage that has just ended looks.
    expect(printed()).not.toContain("no WebSocket comes up");
    for (let i = 0; i < 3; i++) await failAndWait();
    expect(printed().match(/no WebSocket comes up/g)).toHaveLength(1);
  });

  it("does not say the socket never comes up of an outage that has just ended", async () => {
    const t = await start({ fetchImpl: status(503) as any });
    for (let i = 0; i < 8; i++) await failAndWait();
    t.fetchImpl.mockImplementation(async () => new Response(null, { status: 426 }));
    await failAndWait();
    t.ws().open();
    t.ws().welcome();
    expect(printed()).not.toContain("no WebSocket comes up");
    expect(printed()).toContain("AgentRQ answers again.");
  });

  it("a socket never welcomed is given up after 30 s and tried again", async () => {
    const t = await start();
    const hung = t.ws();
    await vi.advanceTimersByTimeAsync(29_999);
    expect(hung.closedWith).toBeUndefined();
    await vi.advanceTimersByTimeAsync(1);
    expect(hung.closedWith).toBe(1000);
    await vi.advanceTimersByTimeAsync(1000);
    expect(FakeSocket.instances).toHaveLength(2);
    // What the old one says afterwards is nobody's.
    hung.welcome();
    hung.drop(1006);
    await vi.advanceTimersByTimeAsync(1000);
    expect(FakeSocket.instances).toHaveLength(2);
  });

  it("a connection that goes silent before its first ping is given up after 5 minutes", async () => {
    const t = await connected();
    const dead = t.ws();
    await vi.advanceTimersByTimeAsync(5 * 60_000);
    expect(dead.closedWith).toBeUndefined();
    await vi.advanceTimersByTimeAsync(1000);
    expect(printed()).toContain("Nothing heard from AgentRQ for 300 s; reconnecting.");
    expect(dead.closedWith).toBe(1000);
    await vi.advanceTimersByTimeAsync(1000);
    expect(FakeSocket.instances).toHaveLength(2);
    expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBe("AB:0");
  });

  it("an upgrade that fails with an error and no close is tried again", async () => {
    const t = await start();
    t.ws().onerror?.({});
    await vi.advanceTimersByTimeAsync(1001);
    expect(FakeSocket.instances).toHaveLength(2);
    expect(t.exit).not.toHaveBeenCalled();
  });

  it("a connection whose pings stop is given up, and resumed on a new one", async () => {
    const ping = () => channel("undici:websocket:ping").publish({});
    const t = await start();
    ping(); // before the welcome: not this connection's
    t.ws().open();
    t.ws().welcome();
    await vi.advanceTimersByTimeAsync(4 * 60_000);
    expect(FakeSocket.instances).toHaveLength(1);

    for (let i = 0; i < 4; i++) {
      ping();
      await vi.advanceTimersByTimeAsync(60_000);
    }
    t.ws().receive(JSON.stringify({ agentrqBridge: "ack", received: 0 }));
    await vi.advanceTimersByTimeAsync(75_000);
    expect(FakeSocket.instances).toHaveLength(1);

    const dead = t.ws();
    await vi.advanceTimersByTimeAsync(1000);
    expect(printed()).toContain("Nothing heard from AgentRQ for 75 s; reconnecting.");
    expect(dead.closedWith).toBe(1000);
    await vi.advanceTimersByTimeAsync(1000);
    expect(FakeSocket.instances).toHaveLength(2);
    expect(t.ws().init.headers["X-AgentRQ-Resume"]).toBe("AB:0");

    // The new one has the longer wait until it has pinged.
    t.ws().open();
    t.ws().welcome({ resumed: true, received: 0 });
    await vi.advanceTimersByTimeAsync(4 * 60_000);
    expect(FakeSocket.instances).toHaveLength(2);
  });
});
