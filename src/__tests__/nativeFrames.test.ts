import { describe, it, expect, vi } from "vitest";
import {
  BRIDGE_SUBPROTOCOL,
  LineSplitter,
  ReplayRing,
  REPLAY_MAX_BYTES,
  REPLAY_MAX_FRAMES,
  backoffMs,
  decodeControl,
  encodeControl,
  isControl,
  nativeEndpoint,
  shownAddress,
  preflightUrl,
  respawnDelayMs,
  stderrTail,
  tokenFrom,
  upgradeHeaders,
  headerSafeCwd,
  rpcShape,
  prepareSessionRequest,
  promptTextOf,
  abandonedAnswer,
  taskIdOf,
  withSessionId,
  withRequestId,
  takeTurnMeta,
  preflightVerdict,
  noteCommand,
  commandsLeftNote,
} from "../nativeFrames.js";
import { bridgeAcpServers } from "../mcpServers.js";

describe("LineSplitter", () => {
  it("splits a chunk into complete lines and keeps the rest", () => {
    const s = new LineSplitter();
    expect(s.push("a\nb")).toEqual(["a"]);
    expect(s.push("c\n")).toEqual(["bc"]);
  });

  it("tolerates CRLF", () => {
    expect(new LineSplitter().push("x\r\n")).toEqual(["x"]);
  });

  it("skips empty lines", () => {
    expect(new LineSplitter().push("\n\n")).toEqual([]);
  });

  it("drops a line that outgrows the limit before its newline, and only that line", () => {
    const onOversize = vi.fn();
    const s = new LineSplitter(4, onOversize);
    expect(s.push("ok\nabcdef")).toEqual(["ok"]);
    expect(onOversize).toHaveBeenCalledTimes(1);
    expect(s.push("ghi")).toEqual([]);
    expect(s.push("jkl\nnext\n")).toEqual(["next"]);
    expect(s.push("more\n")).toEqual(["more"]);
  });

  it("drops a completed line that exceeds maxLength in a single chunk or via multi-byte UTF-8", () => {
    const onOversize = vi.fn();
    const s = new LineSplitter(4, onOversize);
    expect(s.push("ok\ntoolong\nend\n")).toEqual(["ok", "end"]);
    expect(onOversize).toHaveBeenCalledTimes(1);
    // Two 3-byte UTF-8 characters = 6 bytes > 4 bytes
    expect(s.push("文档\nok2\n")).toEqual(["ok2"]);
    expect(onOversize).toHaveBeenCalledTimes(2);
  });

  it("does not call onOversize multiple times across multiple oversized chunks without newlines", () => {
    const onOversize = vi.fn();
    const s = new LineSplitter(4, onOversize);
    expect(s.push("abcdef")).toEqual([]);
    expect(onOversize).toHaveBeenCalledTimes(1);
    expect(s.push("ghijkl")).toEqual([]);
    expect(onOversize).toHaveBeenCalledTimes(1);
    expect(s.push("mnopqr")).toEqual([]);
    expect(onOversize).toHaveBeenCalledTimes(1);
    expect(s.push("st\nnext\n")).toEqual(["next"]);
    expect(onOversize).toHaveBeenCalledTimes(1);
  });
});

describe("control frames", () => {
  it("recognises a control frame by its prefix only", () => {
    expect(isControl('{"agentrqBridge":"ack","received":1}')).toBe(true);
    expect(isControl('{"jsonrpc":"2.0","params":{"agentrqBridge":1}}')).toBe(false);
  });

  it("writes the kind first", () => {
    expect(encodeControl({ received: 3, agentrqBridge: "ack" })).toBe('{"agentrqBridge":"ack","received":3}');
  });

  it("decodes a control frame and rejects anything else", () => {
    expect(decodeControl('{"agentrqBridge":"welcome","resumed":true}')).toEqual({
      agentrqBridge: "welcome",
      resumed: true,
    });
    expect(decodeControl('{"agentrqBridge":1}')).toBeUndefined();
    expect(decodeControl("null")).toBeUndefined();
    expect(decodeControl("{not json")).toBeUndefined();
  });

  it("names the subprotocol", () => {
    expect(BRIDGE_SUBPROTOCOL).toBe("agentrq.bridge.1");
  });
});

describe("ReplayRing", () => {
  const filled = (n: number) => {
    const r = new ReplayRing();
    for (let i = 1; i <= n; i++) r.push(`f${i}`);
    return r;
  };

  it("replays what the server has not received", () => {
    const r = filled(5);
    expect(r.sent).toBe(5);
    expect(r.after(2)).toEqual(["f3", "f4", "f5"]);
    expect(r.after(5)).toEqual([]);
  });

  it("an acknowledged frame cannot be replayed", () => {
    const r = filled(5);
    r.ack(3);
    expect(r.after(1)).toBeUndefined();
    expect(r.after(3)).toEqual(["f4", "f5"]);
    r.ack(4);
    expect(r.after(4)).toEqual(["f5"]);
  });

  it("ignores an ack beyond total frames sent", () => {
    const r = filled(3);
    r.ack(99);
    expect(r.after(0)).toEqual(["f1", "f2", "f3"]);
  });

  it("refuses a count it never sent", () => {
    expect(filled(2).after(3)).toBeUndefined();
    expect(filled(2).after(-1)).toBeUndefined();
  });

  it("overflow makes the ring unresumable", () => {
    const r = filled(REPLAY_MAX_FRAMES + 1);
    expect(r.after(0)).toBeUndefined();
    expect(r.resumable).toBe(false);
    r.push("later");
    expect(r.sent).toBe(REPLAY_MAX_FRAMES + 2);
    expect(r.after(REPLAY_MAX_FRAMES + 2)).toBeUndefined();
  });

  it("overflows on UTF-8 bytes as well as frames", () => {
    const r = new ReplayRing();
    // "é" is 1 UTF-16 code unit (.length === 1) but 2 UTF-8 bytes.
    r.push("é".repeat(REPLAY_MAX_BYTES / 2));
    expect(r.resumable).toBe(true);
    r.push("y");
    expect(r.resumable).toBe(false);
  });

  it("frees room as frames are acknowledged", () => {
    const r = new ReplayRing();
    for (let i = 1; i <= 3 * REPLAY_MAX_FRAMES; i++) {
      r.push(`f${i}`);
      r.ack(i - 1);
    }
    expect(r.resumable).toBe(true);
    expect(r.after(3 * REPLAY_MAX_FRAMES - 1)).toEqual([`f${3 * REPLAY_MAX_FRAMES}`]);
  });

  it("starts over on reset", () => {
    const r = filled(REPLAY_MAX_FRAMES + 1);
    r.reset();
    expect(r.sent).toBe(0);
    expect(r.resumable).toBe(true);
    r.push("a");
    expect(r.after(0)).toEqual(["a"]);
  });
});

describe("shownAddress", () => {
  it.each([
    ["htps://me:pw@w.example/mcp?token=secret#x", "htps://w.example/mcp"],
    ["//me:pw@w.example", "//w.example"],
    ["https://w.example/a@b", "https://w.example/a@b"],
    ["w.example?token=secret\nmore", "w.example"],
    ["no url", "no url"],
  ])("shows %j as %j", (url, shown) => {
    expect(shownAddress(url)).toBe(shown);
  });
});

describe("endpoints and tokens", () => {
  it("derives wss from https, keeps the host, replaces the path", () => {
    expect(nativeEndpoint("https://4hro0x9eslxd.mcp.agentrq.com/?token=t")).toBe(
      "wss://4hro0x9eslxd.mcp.agentrq.com/api/acp/v1",
    );
  });

  it("connects the static /mcp/workspace URL to the origin's ACP endpoint", () => {
    expect(nativeEndpoint("https://mcp.agentrq.com/mcp/workspace?token=t")).toBe("wss://mcp.agentrq.com/api/acp/v1");
    expect(nativeEndpoint("https://mcp.d/mcp/workspace")).toBe("wss://mcp.d/api/acp/v1");
    expect(nativeEndpoint("http://localhost:3911/mcp/workspace?token=t")).toBe("ws://localhost:3911/api/acp/v1");
  });

  it("keeps the scheme of a URL that names a socket already", () => {
    expect(nativeEndpoint("wss://h/mcp?token=t")).toBe("wss://h/api/acp/v1");
    expect(nativeEndpoint("ws://h/mcp")).toBe("ws://h/api/acp/v1");
  });

  it("derives ws from http for a local server", () => {
    expect(nativeEndpoint("http://localhost:3911/mcp/0kAbc?token=t#x")).toBe("ws://localhost:3911/api/acp/v1");
  });

  it("an explicit --acp-url wins and is validated as a URL", () => {
    expect(nativeEndpoint("https://h/", "wss://elsewhere/acp")).toBe("wss://elsewhere/acp");
    expect(() => nativeEndpoint("https://h/", "not a url")).toThrow();
  });

  it("turns the endpoint back into http for the preflight", () => {
    expect(preflightUrl("wss://h/api/acp/v1")).toBe("https://h/api/acp/v1");
    expect(preflightUrl("ws://localhost:3911/api/acp/v1")).toBe("http://localhost:3911/api/acp/v1");
    expect(preflightUrl("https://h/api/acp/v1")).toBe("https://h/api/acp/v1");
  });

  it("takes the token from the URL or from the Authorization header", () => {
    expect(tokenFrom({ url: "https://h/mcp/w?token=t" })).toBe("t");
    expect(tokenFrom({ url: "https://h/mcp/w", headers: { authorization: "Bearer t" } })).toBe("t");
    expect(tokenFrom({ headers: { Authorization: "Basic x" } })).toBeUndefined();
    expect(tokenFrom({})).toBeUndefined();
    expect(tokenFrom({ url: "not a url", headers: { Authorization: "Bearer t" } })).toBe("t");
  });
});

describe("upgradeHeaders", () => {
  const base = { token: "t", bridgeVersion: "0.3.0", cwd: "/work", platform: "linux/arm64" };

  it("sends only the headers it has", () => {
    expect(upgradeHeaders(base)).toEqual({
      Authorization: "Bearer t",
      "X-AgentRQ-Bridge-Version": "0.3.0",
      "X-AgentRQ-Cwd": "/work",
      "X-AgentRQ-Platform": "linux/arm64",
    });
  });

  it("sends every optional header it is given", () => {
    const headers = upgradeHeaders({
      ...base,
      agentId: "codex-acp",
      modelId: "m",
      effort: "high",
      modeId: "plan",
      permissionTimeoutMinutes: 0,
      authMethodId: "chatgpt",
      resume: { connectionId: "AB", received: 7 },
      agentInstance: "i-1",
      machineSession: "9",
    });
    expect(headers).toMatchObject({
      "X-AgentRQ-Machine-Session": "9",
      "X-AgentRQ-Agent-Instance": "i-1",
      "X-AgentRQ-Agent": "codex-acp",
      "X-AgentRQ-Agent-Model": "m",
      "X-AgentRQ-Agent-Effort": "high",
      "X-AgentRQ-Agent-Mode": "plan",
      "X-AgentRQ-Permission-Timeout": "0",
      "X-AgentRQ-Auth-Method": "chatgpt",
      "X-AgentRQ-Resume": "AB:7",
    });
    // Concurrency is gone: AgentRQ runs one task at a time per workspace.
    expect(headers).not.toHaveProperty("X-AgentRQ-Max-Concurrency");
  });
});

describe("headerSafeCwd", () => {
  it("leaves an ASCII path alone, Windows ones included", () => {
    expect(headerSafeCwd("/home/u/my project")).toBe("/home/u/my project");
    expect(headerSafeCwd("C:\\Users\\u")).toBe("C:\\Users\\u");
  });

  it("percent-encodes everything outside printable ASCII, and % itself", () => {
    expect(headerSafeCwd("/h/文档")).toBe("/h/%E6%96%87%E6%A1%A3");
    expect(headerSafeCwd("/h/é\tx%")).toBe("/h/%C3%A9%09x%25");
  });
});

describe("the agent's name in upgradeHeaders", () => {
  const sent = (agentId: string) =>
    upgradeHeaders({ token: "t", bridgeVersion: "1", cwd: "/", platform: "linux/x64", agentId })["X-AgentRQ-Agent"];

  it("can be in any script, which a WebSocket would refuse", () => {
    expect(sent("ajan-日本")).toBe("ajan-%E6%97%A5%E6%9C%AC");
    expect(sent("100%")).toBe("100%");
  });

  it("is left out when AgentRQ would refuse it for its length", () => {
    expect(sent("日".repeat(14))).toHaveLength(126);
    expect(sent("日".repeat(15))).toBeUndefined();
  });
});

describe("rpcShape", () => {
  it("reads requests, notifications and responses", () => {
    expect(rpcShape('{"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":"/"}}')).toEqual({
      id: 1,
      method: "session/new",
      params: { cwd: "/" },
      result: undefined,
      error: undefined,
      isResponse: false,
    });
    expect(rpcShape('{"method":"session/update","params":[1]}')).toMatchObject({ params: undefined, isResponse: false });
    expect(rpcShape('{"id":"a","result":{"x":1}}')).toMatchObject({ id: "a", result: { x: 1 }, isResponse: true });
    expect(rpcShape('{"id":"b","error":{"code":-32000,"message":"boom"}}')).toMatchObject({
      id: "b",
      error: { code: -32000, message: "boom" },
      isResponse: true,
    });
    expect(rpcShape('{"id":"c","error":[1]}')).toMatchObject({ id: "c", error: undefined, isResponse: true });
    expect(rpcShape('{"id":{},"error":{}}')).toMatchObject({ id: undefined, isResponse: false });
  });

  it("is undefined for what is not a JSON-RPC object", () => {
    expect(rpcShape("not json")).toBeUndefined();
    expect(rpcShape("[1]")).toBeUndefined();
    expect(rpcShape("null")).toBeUndefined();
  });
});

describe("prepareSessionRequest", () => {
  it("puts the given directory into requests that open a session, even when none was sent", () => {
    for (const method of ["session/new", "session/load", "session/resume", "session/fork"]) {
      const out = prepareSessionRequest(JSON.stringify({ id: 1, method, params: { cwd: "/srv", mcpServers: [] } }), "/mine");
      expect(JSON.parse(out).params).toEqual({ cwd: "/mine", mcpServers: [] });
    }
    const out = prepareSessionRequest('{"id":1,"method":"session/new","params":{"mcpServers":[]}}', "/mine");
    expect(JSON.parse(out).params).toEqual({ mcpServers: [], cwd: "/mine" });
  });

  it("hands over .mcp.json's servers first, leaving out AgentRQ's of the same name", () => {
    const ours = [
      { type: "http", name: "agentrq-workspace", url: "https://w/mcp?token=t", headers: [] },
      { name: "files", command: "npx", args: [], env: [] },
    ];
    const frame = JSON.stringify({
      id: 1,
      method: "session/new",
      params: {
        mcpServers: [
          { type: "http", name: "agentrq-workspace", url: "https://w/mcp", headers: [{ name: "Authorization", value: "Bearer t" }] },
          { type: "http", name: "extra", url: "https://x", headers: [] },
        ],
      },
    });
    expect(JSON.parse(prepareSessionRequest(frame, "/mine", ours)).params.mcpServers.map((s: any) => s.name)).toEqual([
      "agentrq-workspace",
      "files",
      "extra",
    ]);
    expect(JSON.parse(prepareSessionRequest(frame, "/mine", ours)).params.mcpServers[0].url).toBe("https://w/mcp?token=t");
  });

  it("leaves out a server that was not adapted", () => {
    const frame = '{"id":1,"method":"session/new","params":{"mcpServers":[{"name":"a"},{"name":"b"}]}}';
    const out = prepareSessionRequest(frame, "/mine", [], (theirs) => theirs.slice(0, 1));
    expect(JSON.parse(out).params.mcpServers).toEqual([{ name: "a" }]);
  });

  it("gives the servers to a request that names none", () => {
    const out = prepareSessionRequest('{"id":1,"method":"session/new","params":{}}', "/mine", [{ name: "a" }]);
    expect(JSON.parse(out).params).toEqual({ cwd: "/mine", mcpServers: [{ name: "a" }] });
  });

  it("bridges a server whose name and headers are numbers JavaScript cannot hold", () => {
    const server = '{"type":"http","name":1.0,"url":"http://w/mcp","headers":[{"name":"X-Org","value":12345678901234567890},{"name":"X-All","value":[12345678901234567890]}]}';
    const frame = `{"id":1,"method":"session/new","params":{"mcpServers":[${server}]}}`;
    const out = prepareSessionRequest(frame, "/mine", [], (servers) =>
      bridgeAcpServers(servers, {}, { bridge: { command: "node", args: [] }, env: {} }),
    );
    const [bridged] = JSON.parse(out).params.mcpServers;
    expect(bridged.name).toBe("1.0");
    expect(bridged.env.at(-1).value).toBe('{"X-Org":"12345678901234567890","X-All":"[12345678901234567890]"}');
  });

  it("does not mind a message nested very deep", () => {
    const deep = "[".repeat(20_000) + "]".repeat(20_000);
    const frame = `{"id":1,"method":"session/new","params":{"big":12345678901234567890,"deep":${deep}}}`;
    expect(prepareSessionRequest(frame, "/mine")).toContain(deep);
  });

  it("leaves everything else exactly as it was", () => {
    const frames = [
      '{"id":1,"method":"session/prompt","params":{"cwd":"/srv"}}',
      '{"id":1,"method":"session/new"}',
      '{"id":1,"result":{"cwd":"/srv"}}',
      'not json "session/new"',
      '{"id":1,"method":"initialize","params":{}}',
    ];
    for (const f of frames) expect(prepareSessionRequest(f, "/mine", [{ name: "a" }])).toBe(f);
  });
});

describe("abandonedAnswer", () => {
  it("cancels a permission or an elicitation, and fails anything else", () => {
    expect(JSON.parse(abandonedAnswer(1, "session/request_permission")).result).toEqual({ outcome: { outcome: "cancelled" } });
    expect(JSON.parse(abandonedAnswer("e", "elicitation/create"))).toEqual({ jsonrpc: "2.0", id: "e", result: { action: "cancel" } });
    expect(JSON.parse(abandonedAnswer(2, "fs/read_text_file")).error.code).toBe(-32603);
  });
});

describe("taskIdOf and promptTextOf", () => {
  const p = (text: string) => [{ type: "text", text }];

  it("reads the task from AgentRQ's message headers", () => {
    expect(taskIdOf(p("[Task 0kU6mhKzQ6j]\nRemove legacy"))).toBe("0kU6mhKzQ6j");
    expect(taskIdOf(p("  [Reply to task abc] hi"))).toBe("abc");
    expect(taskIdOf(p("[Response to task x-1] action=text"))).toBe("x-1");
    expect(taskIdOf(p("[Task reassigned to agent] 0kAbc"))).toBe("0kAbc");
  });

  it("takes nothing that is not a header at the start", () => {
    expect(taskIdOf(p("see [Task abc]"))).toBeUndefined();
    expect(taskIdOf(p("plain"))).toBeUndefined();
    expect(taskIdOf([{ type: "image" }])).toBeUndefined();
    expect(taskIdOf([])).toBeUndefined();
    expect(taskIdOf(undefined)).toBeUndefined();
  });

  it("extracts prompt text and strips leading task header", () => {
    expect(promptTextOf(p("[Task 0kU6mhKzQ6j]\nRemove legacy"))).toBe("Remove legacy");
    expect(promptTextOf(p("[Task reassigned to agent] 0kAbc"))).toBe("[Task reassigned to agent] 0kAbc");
    expect(promptTextOf([{ type: "text", text: "Hello" }, { type: "image" }, { type: "text", text: "World" }])).toBe(
      "Hello\nWorld",
    );
    expect(promptTextOf("not an array")).toBe("");
    expect(promptTextOf([null])).toBe("");
  });
});

describe("withSessionId and withRequestId", () => {
  it("leaves numbers no double can hold as they were written", () => {
    const frame = '{"params":{"sessionId":"a","n":12345678901234567890,"e":1e400,"f":1.5,"s":"12345678901234567890"}}';
    expect(withSessionId(frame, "b")).toBe(frame.replace('"a"', '"b"'));
    for (const n of ["9007199254740993", "1735689600.123456789", "900719925474099.25", "0.12345678901234567", "1E5", "-0", "-0.0"]) {
      expect(withRequestId(`{"params":{"requestId":1,"n":${n}}}`, 2)).toBe(`{"params":{"requestId":2,"n":${n}}}`);
    }
  });

  it("replaces only the session id", () => {
    expect(JSON.parse(withSessionId('{"id":1,"params":{"sessionId":"a","x":1}}', "b"))).toEqual({
      id: 1,
      params: { sessionId: "b", x: 1 },
    });
  });

  it("replaces only the requestId in params", () => {
    expect(JSON.parse(withRequestId('{"method":"$/cancel_request","params":{"requestId":7,"x":1}}', "1:7"))).toEqual({
      method: "$/cancel_request",
      params: { requestId: "1:7", x: 1 },
    });
  });
});

describe("delays", () => {
  it("backs off from one second to half a minute", () => {
    const half = () => 0.5;
    expect([0, 1, 4, 5, 20].map((a) => backoffMs(a, half))).toEqual([1000, 2000, 16000, 30000, 30000]);
  });

  it("jitters by a fifth either way", () => {
    expect(backoffMs(0, () => 0)).toBe(800);
    expect(backoffMs(0, () => 1)).toBe(1200);
    const d = backoffMs(0);
    expect(d).toBeGreaterThanOrEqual(800);
    expect(d).toBeLessThanOrEqual(1200);
  });

  it("respawns after two seconds, doubling to a minute", () => {
    expect([0, 1, 2, 3, 10].map(respawnDelayMs)).toEqual([2000, 2000, 4000, 8000, 60000]);
  });
});

describe("stderrTail", () => {
  it("keeps the last 40 lines", () => {
    const lines = Array.from({ length: 50 }, (_, i) => `l${i}`);
    expect(stderrTail(lines)).toEqual(lines.slice(10));
  });

  it("keeps within 8 KiB, dropping the oldest", () => {
    const big = "x".repeat(3000);
    expect(stderrTail([big, big, big, "end"])).toEqual([big, big, "end"]);
  });

  it("handles empty lines without error", () => {
    expect(stderrTail([])).toEqual([]);
  });

  it("preserves lines when within line count and byte size limits", () => {
    const lines = ["line 1", "line 2", "line 3"];
    expect(stderrTail(lines)).toEqual(["line 1", "line 2", "line 3"]);
  });
});

describe("takeTurnMeta", () => {
  const of = (params: object) => JSON.stringify({ params });
  it("takes only AgentRQ's note, and reads only one it understands", () => {
    const text = of({ prompt: "about agentrq.com/turn" });
    expect(takeTurnMeta(text)).toEqual({ frame: text });
    expect(takeTurnMeta(of({ _meta: { "agentrq.com/turn": "x" } }))).toEqual({ frame: of({}) });
    expect(takeTurnMeta(of({ _meta: { a: 1, "agentrq.com/turn": { taskId: "T", turn: "1.0" } } }))).toEqual({
      frame: of({ _meta: { a: 1 } }),
      taskId: "T",
      turn: "1.0",
    });
  });
});

describe("preflightVerdict", () => {
  const url = "https://h/api/acp/v1";
  const kind = (status: number, body = "", authenticate = "") => preflightVerdict(url, status, authenticate, body).kind;

  it("goes ahead on the upgrade AgentRQ asks for", () => {
    expect(preflightVerdict(url, 426, "", "this endpoint only speaks WebSocket")).toEqual({ kind: "ok", message: "" });
  });

  it("believes a refusal that is AgentRQ's own and will not change", () => {
    expect(kind(401, "not a workspace access token\n")).toBe("never");
    expect(kind(401, "a workspace access token is required", 'Bearer realm="agentrq"')).toBe("never");
    expect(kind(403, "workspace is archived")).toBe("never");
    expect(kind(403, "wrong region: this token is from another region (eu): use https://x")).toBe("never");
  });

  it("is unsure of \"no access\", which a failed lookup answers too", () => {
    expect(kind(403, "no access to this workspace")).toBe("unsure");
  });

  it("tries again after anything else, whoever answers", () => {
    expect(kind(401, "<html>Authorization Required</html>", 'Basic realm="proxy"')).toBe("later");
    expect(kind(403, '{"error":{"message":"This server\'s license has expired."}}')).toBe("later");
    expect(kind(400, "workspace is archived")).toBe("later");
    for (const status of [200, 301, 400, 404, 408, 421, 429, 500, 502, 503, 504]) expect(kind(status)).toBe("later");
  });

  it.each([302, 401, 403, 407, 429])("does not put HTTP %i down to the upgrade", (status) => {
    expect(preflightVerdict(url, status, "", "no").message).not.toContain("pass Upgrade");
  });

  it("shows no more of a page than a log line needs", () => {
    const { message } = preflightVerdict(url, 502, "", `<html>\n  <body>${"x".repeat(1000)}</body>`);
    expect(message).toContain("<html> <body>xxx");
    expect(message.length).toBeLessThan(300);
    expect(message).not.toContain("\n");
    expect(message).not.toContain("pass Upgrade");
  });
});

describe("commands a stopped turn left running", () => {
  const cancelled = { stopReason: "cancelled" };

  it("keeps those that started, by the agent's title or else the command itself", () => {
    const commands = new Map<string, string>();
    const start = { sessionUpdate: "tool_call", kind: "execute", status: "in_progress", rawInput: { command: "ls" } };
    noteCommand(commands, { ...start, toolCallId: "a", title: "list" });
    noteCommand(commands, { ...start, toolCallId: "b" });
    noteCommand(commands, { ...start, toolCallId: 5 });
    noteCommand(commands, { ...start, toolCallId: "c", rawInput: null });
    noteCommand(commands, { ...start, toolCallId: "d", status: "pending" });
    noteCommand(commands, { ...start, toolCallId: "e", sessionUpdate: "plan" });
    expect([...commands]).toEqual([["a", "list"], ["b", "ls"]]);
    noteCommand(commands, { sessionUpdate: "tool_call_update", toolCallId: "a", status: "completed" });
    expect([...commands.keys()]).toEqual(["b"]);
  });

  it("keeps a command shown as a read or a search, but no other such call", () => {
    const commands = new Map<string, string>();
    const search = { sessionUpdate: "tool_call", kind: "search", status: "in_progress", title: "Search for 'foo' in /" };
    noteCommand(commands, { ...search, toolCallId: "a", name: "exec_command" });
    noteCommand(commands, { ...search, toolCallId: "b" });
    noteCommand(commands, { ...search, toolCallId: "c", name: "exec_command", title: undefined });
    expect([...commands]).toEqual([["a", "Search for 'foo' in /"]]);
  });

  it("says nothing without a stop or without a command", () => {
    expect(commandsLeftNote(cancelled, new Map())).toBeUndefined();
    expect(commandsLeftNote({ stopReason: "end_turn" }, new Map([["a", "ls"]]))).toBeUndefined();
    expect(commandsLeftNote(undefined, new Map([["a", "ls"]]))).toBeUndefined();
  });

  it("shows a few, shortened, in fences the command cannot close", () => {
    const note = commandsLeftNote(cancelled, new Map(["echo ```x```", "y".repeat(400), "3", "4", "5", "6", "7"].map((c, i) => [String(i), c])))!;
    expect(note).toContain("did not say that these commands ended. They may still be running");
    expect(note).toContain("````\necho ```x```\n````");
    expect(note).toContain(`${"y".repeat(300)}…\n`);
    expect(note.endsWith("```\n5\n```\n\nand 2 more")).toBe(true);
  });
});
