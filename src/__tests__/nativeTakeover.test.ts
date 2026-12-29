import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { EventEmitter } from "node:events";
import { PassThrough } from "node:stream";
import { runNative } from "../native.js";

// A running turn handed from one AgentRQ connection to the next. The agent is
// a stream we write lines to, and AgentRQ a socket we send frames on.

const NEW = "agentrq.bridge.2";
const OLD = "agentrq.bridge.1";

class Server {
  static all: Server[] = [];
  readyState = 0;
  bufferedAmount = 0;
  protocol = "";
  sent: any[] = [];
  onopen: any = null;
  onmessage: any = null;
  onclose: any = null;
  onerror: any = null;
  constructor(
    public url: string,
    public init: { protocols: string[]; headers: Record<string, string> },
  ) {
    Server.all.push(this);
  }
  send(data: string) {
    this.sent.push(JSON.parse(data));
  }
  close() {
    this.readyState = 3;
  }
  says(m: unknown) {
    this.onmessage?.({ data: JSON.stringify(m) });
  }
  /** Opens speaking `protocol`, and welcomes the bridge. */
  welcomes(id: string, protocol = NEW, extra: object = {}) {
    this.protocol = protocol;
    this.readyState = 1;
    this.onopen?.({});
    this.says({ agentrqBridge: "welcome", connectionId: id, resumed: false, received: 0, graceSeconds: 120, ...extra });
  }
  answers(accepted: boolean) {
    this.says({ agentrqBridge: "turn", accepted });
  }
  offers() {
    return this.sent.filter((m) => m.agentrqBridge === "turn");
  }
  acp() {
    return this.sent.filter((m) => m.agentrqBridge === undefined);
  }
}

const flush = () => new Promise((r) => setImmediate(r));
const server = () => Server.all[Server.all.length - 1];
const update = (sessionId: string, sessionUpdate: string, more: object = {}) => ({
  jsonrpc: "2.0",
  method: "session/update",
  params: { sessionId, update: { sessionUpdate, ...more } },
});
const says = (text: string, sessionId = "S1") => update(sessionId, "agent_message_chunk", { content: { type: "text", text } });
const caughtUp = { jsonrpc: "2.0", method: "agentrq/caughtUp" };
const asks = (id: number, sessionId = "S1") => ({
  jsonrpc: "2.0",
  id,
  method: "session/request_permission",
  params: { sessionId, toolCall: { toolCallId: `c${id}` } },
});
const prompt = (id: number, turn: string | undefined, sessionId = "S1", taskId = "T1") => ({
  jsonrpc: "2.0",
  id,
  method: "session/prompt",
  params: {
    sessionId,
    prompt: [{ type: "text", text: `[Task ${taskId}] go` }],
    ...(turn ? { _meta: { "agentrq.com/turn": { taskId, turn } } } : {}),
  },
});

let toAgent: any[];
let stdout: PassThrough;
let kills: number;
let errors: ReturnType<typeof vi.spyOn>;
const printed = () => errors.mock.calls.map((c: unknown[]) => c.join(" ")).join("\n");

/** The agent writes these lines. */
async function agent(...lines: unknown[]) {
  for (const l of lines) stdout.write(JSON.stringify(l) + "\n");
  await flush();
}

/** Starts the bridge and has AgentRQ open S1, with a mode and an option, on connection A. */
async function started(protocol = NEW, agentInfo?: { name: string }) {
  void runNative({
    acpCmdArgs: ["agent"],
    endpoint: "wss://h/api/acp/v1",
    token: "t",
    cwd: "/work",
    WebSocketImpl: Server as any,
    spawnImpl: (() => {
      const c = new EventEmitter() as any;
      c.stdin = new PassThrough();
      c.stdout = stdout = new PassThrough();
      c.stderr = new PassThrough();
      c.stdin.on("data", (d: Buffer) => {
        for (const l of String(d).split("\n")) if (l) toAgent.push(JSON.parse(l));
      });
      c.kill = () => kills++;
      return c;
    }) as any,
    nodeVersion: "22.0.0",
    random: () => 0.5,
    exit: () => {},
    fetchImpl: (async () => new Response(null, { status: 426 })) as any,
  });
  await flush();
  server().welcomes("A", protocol);
  server().says({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} });
  server().says({ jsonrpc: "2.0", id: 2, method: "session/new", params: { mcpServers: [] } });
  await agent(
    { jsonrpc: "2.0", id: 1, result: { protocolVersion: 1, ...(agentInfo ? { agentInfo } : {}) } },
    { jsonrpc: "2.0", id: 2, result: { sessionId: "S1", modes: { currentModeId: "ask", availableModes: [] }, configOptions: ["o1"] } },
    update("S1", "available_commands_update", { availableCommands: ["old"] }),
    update("S1", "available_commands_update", { availableCommands: ["compact"] }),
  );
}

/** Started, and prompted with a turn AgentRQ named. */
async function prompted(protocol = NEW) {
  await started(protocol);
  server().says(prompt(3, "100.0"));
  await flush();
}

/** The connection is lost, and the next one is not the same. */
async function moves(id: string, protocol = NEW) {
  server().onclose?.({ code: 1012, reason: "" });
  vi.advanceTimersByTime(1000);
  server().welcomes(id, protocol);
  await flush();
}

beforeEach(() => {
  Server.all = [];
  toAgent = [];
  kills = 0;
  vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout", "setInterval", "clearInterval", "Date"] });
  errors = vi.spyOn(console, "error").mockImplementation(() => {});
});

afterEach(() => {
  process.emit("SIGTERM");
  vi.useRealTimers();
  errors.mockRestore();
});

describe("a turn taken over by the next connection", () => {
  it("says there is no turn when it first connects, and only to a server that asks", async () => {
    await started();
    expect(server().sent[0]).toEqual({ agentrqBridge: "turn" });
    process.emit("SIGTERM");
    await started(OLD);
    expect(server().offers()).toEqual([]);
  });

  it("keeps AgentRQ's note about the turn from the agent, and the rest of _meta for it", async () => {
    await started();
    const p = prompt(3, "100.0") as any;
    p.params._meta.trace = "x";
    server().says(p);
    server().says(prompt(4, "101.0"));
    await flush();
    expect(toAgent.slice(-2).map((m) => m.params._meta)).toEqual([{ trace: "x" }, undefined]);
  });

  it("is replayed from its start, then goes on live, and the agent notices nothing", async () => {
    await prompted();
    const before = toAgent.length;
    await agent(says("one "), asks(7), update("S1", "usage_update", { used: 5 }), says("two "), asks(8));
    server().says({ jsonrpc: "2.0", id: 7, result: { outcome: { outcome: "selected", optionId: "ok" } } });
    await moves("B");

    expect(server().sent).toEqual([
      {
        agentrqBridge: "turn",
        connectionId: "A",
        taskId: "T1",
        sessionId: "S1",
        turn: "100.0",
        session: { modes: { currentModeId: "ask", availableModes: [] }, configOptions: ["o1"] },
      },
    ]);
    await agent(says("three "));
    expect(server().acp()).toEqual([]); // not a word until AgentRQ has answered

    server().answers(true);
    await agent(says("four "));
    // The answered request is not asked again; the open one is.
    expect(server().acp()).toEqual([
      update("S1", "available_commands_update", { availableCommands: ["compact"] }),
      update("S1", "usage_update", { used: 5 }),
      says("one "),
      says("two "),
      asks(8),
      says("three "),
      caughtUp,
      says("four "),
    ]);

    server().says({ jsonrpc: "2.0", id: 8, result: { outcome: { outcome: "selected", optionId: "ok" } } });
    await agent({ jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    expect(server().acp().at(-1)).toEqual({ jsonrpc: "2.0", id: 0, result: { stopReason: "end_turn" } });
    // Two verdicts, and nothing else: no cancel, no prompt.
    expect(toAgent.slice(before).map((m) => m.id)).toEqual([7, 8]);
    expect(kills).toBe(0);
    expect(printed()).toMatch(/took the running turn over/);
  });

  it("survives two moves within seconds, the second before the first has answered", async () => {
    await prompted();
    const before = toAgent.length;
    await agent(says("one "));
    await moves("B");
    await agent(says("two "));
    await moves("C");
    expect(server().offers()).toMatchObject([{ connectionId: "B", turn: "100.0" }]);
    server().answers(true);
    await agent(says("three "));
    await moves("D");
    expect(server().offers()).toMatchObject([{ connectionId: "C", turn: "100.0" }]);
    server().answers(true);
    await agent({ jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    expect(server().acp().slice(1)).toEqual([
      says("one "),
      says("two "),
      says("three "),
      caughtUp,
      { jsonrpc: "2.0", id: 0, result: { stopReason: "end_turn" } },
    ]);
    expect(toAgent).toHaveLength(before);
  });

  it("offers it again on a resumed connection that may not have heard, and heeds one answer", async () => {
    await prompted();
    await agent(says("one "));
    await moves("B");
    server().onclose?.({ code: 1006, reason: "" });
    vi.advanceTimersByTime(1000);
    server().welcomes("B", NEW, { resumed: true });
    expect(server().offers()).toMatchObject([{ connectionId: "A", turn: "100.0" }]);
    server().answers(true);
    const told = server().sent.length;
    server().answers(true);
    server().answers(false);
    await flush();
    expect(server().sent).toHaveLength(told);
    // Nothing is on offer any more, so a plain resume offers nothing.
    server().onclose?.({ code: 1006, reason: "" });
    vi.advanceTimersByTime(1000);
    server().welcomes("B", NEW, { resumed: true });
    expect(server().offers()).toEqual([]);
  });

  it("gives an answer that came during the move after the replay", async () => {
    await prompted();
    await agent(says("one "));
    await moves("B");
    await agent(says("two "), { jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    server().answers(true);
    const done = { jsonrpc: "2.0", id: 0, result: { stopReason: "end_turn" } };
    expect(server().acp().slice(1)).toEqual([says("one "), says("two "), caughtUp, done]);
    // AgentRQ may lose that too, and is then offered the finished turn, without
    // what the agent has said since.
    await agent(says("afterwards"));
    await moves("C");
    server().answers(true);
    expect(server().acp().slice(1)).toEqual([says("one "), says("two "), caughtUp, done]);
  });

  it("holds what the agent says after its answer until the turn was told", async () => {
    await prompted();
    await moves("B");
    await agent(says("one "), { jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } }, says("late"), asks(7), asks(8));
    await agent({ jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: 8 } });
    expect(server().acp()).toEqual([]);
    toAgent = [];
    await moves("C"); // which loses none of it
    expect(toAgent).toEqual([]);
    server().answers(true);
    expect(server().acp().slice(1)).toEqual([
      says("one "),
      caughtUp,
      { jsonrpc: "2.0", id: 0, result: { stopReason: "end_turn" } },
      says("late"),
      asks(7),
    ]);
  });

  it("replays a long turn no faster than AgentRQ takes it, so the connection can still be resumed", async () => {
    await prompted();
    const lines = Array.from({ length: 3000 }, (_, i) => says(`${i} `));
    await agent(...lines);
    await moves("B");
    server().answers(true);
    await agent(says("live"));
    expect(server().acp()).toHaveLength(512);

    // Dropped halfway, the same connection goes on where AgentRQ got to.
    server().says({ agentrqBridge: "ack", received: 300 });
    const first = server().acp();
    expect(first).toHaveLength(812);
    server().onclose?.({ code: 1006, reason: "" });
    vi.advanceTimersByTime(1000);
    expect(server().init.headers["X-AgentRQ-Resume"]).toBe("B:0");
    server().welcomes("B", NEW, { resumed: true, received: 700 });
    const got = [...first.slice(0, 700), ...server().acp()];
    while (got.length < 3003) {
      const before = server().acp().length;
      server().says({ agentrqBridge: "ack", received: got.length });
      const more = server().acp().slice(before);
      expect(more.length).toBeGreaterThan(0);
      got.push(...more);
    }
    expect(got.slice(1)).toEqual([...lines, caughtUp, says("live")]);
  });

  it("drops the rest of a replay with the connection it was for", async () => {
    await prompted();
    const lines = Array.from({ length: 600 }, (_, i) => says(`${i} `));
    await agent(...lines);
    await moves("B");
    server().answers(true);
    await moves("C");
    server().says({ agentrqBridge: "ack", received: 0 });
    expect(server().acp()).toEqual([]);
    server().answers(true);
    server().says({ agentrqBridge: "ack", received: 512 });
    expect(server().acp().slice(1)).toEqual([...lines, caughtUp]);
  });

  it("is told a question about its prompt again, but not one that names nothing", async () => {
    await prompted();
    const asksAbout = (id: number, params: object) => ({ jsonrpc: "2.0", id, method: "elicitation/create", params: { mode: "form", message: "Which?", ...params } });
    await agent(asksAbout(7, { requestId: 3 }), asksAbout(8, {}));
    toAgent = [];
    await moves("B");
    expect(toAgent).toEqual([{ jsonrpc: "2.0", id: 8, result: { action: "cancel" } }]);
    server().answers(true);
    expect(server().acp().slice(1)).toEqual([asksAbout(7, { requestId: 0 }), caughtUp]);
  });

  it("leaves out a request the agent took back while the turn was on offer", async () => {
    await prompted();
    await agent(asks(7));
    await moves("B");
    await agent({ jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: 7 } });
    server().answers(true);
    expect(server().acp().slice(1)).toEqual([caughtUp]);
    // After it, a request with the prompt's own number is still the agent's.
    await agent(asks(3), { jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: 3 } });
    expect(server().acp().at(-1).params.requestId).toBe(3);
  });

  it("passes on a Stop, before the answer and after", async () => {
    await prompted();
    await moves("B");
    const stop = { jsonrpc: "2.0", method: "session/cancel", params: { sessionId: "S1" } };
    server().says(stop);
    await flush();
    expect(toAgent.at(-1)).toEqual(stop);
    server().answers(true);
    server().says({ jsonrpc: "2.0", method: "$/cancel_request", params: { requestId: 0 } });
    await flush();
    expect(toAgent.at(-1).params).toEqual({ requestId: 3 });
  });

  it("keeps the new connection's own requests apart from the turn", async () => {
    await prompted();
    await moves("B");
    server().says({ jsonrpc: "2.0", id: 1, method: "initialize", params: {} });
    expect(server().acp()).toEqual([{ jsonrpc: "2.0", id: 1, result: { protocolVersion: 1 } }]);
    server().answers(true);
    server().says({ jsonrpc: "2.0", id: 3, method: "session/set_mode", params: { sessionId: "S1", modeId: "code" } });
    await flush();
    expect(toAgent.at(-1).id).toBe("1:3");
    await agent({ jsonrpc: "2.0", id: "1:3", result: {} });
    expect(server().acp().at(-1)).toEqual({ jsonrpc: "2.0", id: 3, result: {} });
    // An elicitation about the prompt names it as AgentRQ knows it.
    await agent({ jsonrpc: "2.0", id: 9, method: "elicitation/create", params: { requestId: 3, mode: "form" } });
    expect(server().acp().at(-1).params.requestId).toBe(0);
    // One about a request nobody knows is no part of the turn, and goes out as it is.
    await agent({ jsonrpc: "2.0", id: 10, method: "elicitation/create", params: { requestId: 99, mode: "form" } });
    expect(server().acp().at(-1).params.requestId).toBe(99);
    await moves("C");
    expect(server().offers()[0].session.modes.currentModeId).toBe("code");
    server().answers(true);
    expect(server().acp().at(-2)).toMatchObject({ id: 9, params: { requestId: 0 } });
  });

  it("describes the session as it was last changed", async () => {
    await prompted();
    server().says({ jsonrpc: "2.0", id: 4, method: "session/set_config_option", params: { sessionId: "S1", configId: "m" } });
    server().says({ jsonrpc: "2.0", id: 5, method: "session/set_mode", params: { sessionId: "S1", modeId: "no" } });
    await agent(
      { jsonrpc: "2.0", id: 4, result: { configOptions: ["o2"] } },
      { jsonrpc: "2.0", id: 5, error: { code: 1, message: "no" } },
      update("S1", "session_info_update", {}),
      update("S1", "current_mode_update", { currentModeId: "plan" }),
    );
    await moves("B");
    expect(server().offers()[0].session).toEqual({
      modes: { currentModeId: "plan", availableModes: [] },
      configOptions: ["o2"],
    });
    // A set the agent answers with nothing changes nothing.
    server().says({ jsonrpc: "2.0", id: 6, method: "session/set_config_option", params: { sessionId: "S1", configId: "m" } });
    await agent({ jsonrpc: "2.0", id: "1:6", result: null });
    // Changed after the offer was made: AgentRQ is told with the replay.
    const change = update("S1", "config_option_update", { configOptions: ["o3"] });
    await agent(change);
    server().answers(true);
    expect(server().acp()).toContainEqual(change);
    expect(server().acp().at(-1)).toEqual(caughtUp);
    await moves("C");
    expect(server().offers()[0].session.configOptions).toEqual(["o3"]);
  });

  it("goes by the name AgentRQ last gave the session", async () => {
    await prompted();
    await agent({ jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    await moves("B", OLD);
    // B opened S2 for the same task, whose conversation is in S1.
    server().says(prompt(9, "200.0", "S2"));
    await agent(says("one "));
    await moves("C");
    expect(server().offers()).toMatchObject([{ sessionId: "S2", turn: "200.0" }]);
    server().answers(true);
    expect(server().acp().slice(1)).toEqual([says("one ", "S2"), caughtUp]);
    server().says({ jsonrpc: "2.0", method: "session/cancel", params: { sessionId: "S2" } });
    await flush();
    expect(toAgent.at(-1).params.sessionId).toBe("S1");
  });

  it("leaves out what the agent says of its other sessions, and closes what they left open", async () => {
    await prompted();
    server().says({ jsonrpc: "2.0", method: "session/cancel", params: { sessionId: "S9" } });
    await agent(asks(7, "S9"), says("aside", "S9"));
    await flush();
    toAgent = [];
    await moves("B");
    expect(toAgent).toEqual([
      { jsonrpc: "2.0", id: 7, result: { outcome: { outcome: "cancelled" } } },
      { jsonrpc: "2.0", method: "session/cancel", params: { sessionId: "S9" } },
    ]);
    server().answers(true);
    expect(server().acp().slice(1)).toEqual([caughtUp]);
  });

  it("is taken over with nothing to say of a session it did not see opened", async () => {
    await started();
    server().says(prompt(3, "100.0", "S7"));
    await agent(asks(7, "S7"));
    server().says({ jsonrpc: "2.0", id: 4, method: "session/set_mode", params: { sessionId: "S7", modeId: "x" } });
    await agent({ jsonrpc: "2.0", id: 4, result: {} });
    await moves("B");
    expect(server().offers()[0]).not.toHaveProperty("session");
    server().answers(true);
    expect(server().acp()).toEqual([asks(7, "S7"), caughtUp]);
  });

  it("drops an agent line that claims the turn has caught up", async () => {
    await prompted();
    const told = server().sent.length;
    await agent(caughtUp);
    expect(server().sent).toHaveLength(told);
    expect(printed()).toMatch(/claims to be the gateway's own/);
  });
});

describe("a turn that is not taken over", () => {
  const cancelled = [
    { jsonrpc: "2.0", id: 7, result: { outcome: { outcome: "cancelled" } } },
    { jsonrpc: "2.0", method: "session/cancel", params: { sessionId: "S1" } },
  ];

  it("is cancelled when AgentRQ refuses it", async () => {
    await prompted();
    await agent(asks(7));
    toAgent = [];
    await moves("B");
    expect(toAgent).toEqual([]);
    server().answers(false);
    await agent({ jsonrpc: "2.0", id: 3, result: { stopReason: "cancelled" } });
    expect(toAgent).toEqual(cancelled);
    expect(server().acp()).toEqual([]);
    expect(printed()).toMatch(/did not take the running turn over/);
    await moves("C");
    expect(server().offers()).toEqual([{ agentrqBridge: "turn", connectionId: "B" }]);
  });

  it("is cancelled in the agent's own session, whatever AgentRQ called it", async () => {
    await prompted();
    await agent({ jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    await moves("B", OLD);
    server().says(prompt(9, "200.0", "S2"));
    await moves("C");
    server().answers(false);
    await flush();
    expect(toAgent.at(-1)).toEqual(cancelled[1]);
    // S2 means nothing any more: what the agent says of S1 goes out as S1.
    await agent(says("late"));
    expect(server().acp()).toEqual([says("late")]);
  });

  it("loses the name an older server gave its session with that server", async () => {
    await prompted(OLD);
    await agent({ jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    await moves("B", OLD);
    server().says(prompt(9, undefined, "S2"));
    await agent(says("on B"));
    expect(server().acp()).toEqual([says("on B", "S2")]);
    await moves("C", OLD);
    await agent(says("on C"));
    expect(server().acp()).toEqual([says("on C")]);
  });

  it("is cancelled at once when the next server is an older one", async () => {
    await prompted();
    await agent(asks(7));
    toAgent = [];
    await moves("B", OLD);
    expect(toAgent).toEqual(cancelled);
    expect(server().offers()).toEqual([]);
  });

  it("is cancelled when AgentRQ named no turn: an older server prompted it", async () => {
    await started(OLD);
    server().says(prompt(3, undefined));
    await agent(asks(7));
    toAgent = [];
    await moves("B");
    expect(toAgent).toEqual(cancelled);
    expect(server().offers()).toEqual([{ agentrqBridge: "turn", connectionId: "A" }]);
  });

  it("is cancelled when it said more than is kept", async () => {
    await prompted();
    const long = "x".repeat(9 * 1024 * 1024);
    await agent(says(long), says(long), says("more"));
    toAgent = [];
    await moves("B");
    expect(toAgent).toEqual(cancelled.slice(1));
    expect(server().offers()).toEqual([{ agentrqBridge: "turn", connectionId: "A" }]);
  });

  it("starts again when it outgrows what is kept while on offer", async () => {
    await prompted();
    const long = "x".repeat(9 * 1024 * 1024);
    await agent(says(long));
    await moves("B");
    await agent(asks(7), says(long));
    toAgent = [];
    server().answers(true);
    await flush();
    expect(server().url).toBeDefined();
    expect(server().sent).toEqual([]); // a connection of its own, told nothing yet
    expect(server().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
    server().welcomes("C");
    await flush();
    expect(toAgent).toEqual(cancelled);
    expect(server().sent).toEqual([{ agentrqBridge: "turn", connectionId: "B" }]);
    expect(printed()).toMatch(/said more than is kept to hand over/);
  });

  /** B's answer to the offer is lost with its socket, and the connection is resumed. */
  async function resumesUnanswered() {
    await moves("B");
    server().onclose?.({ code: 1006, reason: "" });
    vi.advanceTimersByTime(1000);
    server().welcomes("B", NEW, { resumed: true });
    toAgent = [];
  }

  it("gives way to the next prompt when the answer to its offer was lost", async () => {
    await prompted();
    await agent(asks(7));
    await resumesUnanswered();
    server().says(prompt(9, "200.0"));
    server().answers(true); // to the old offer, repeated
    await flush();
    expect(toAgent.slice(0, 2)).toEqual(cancelled);
    expect(toAgent[2]).toMatchObject({ id: "1:9", method: "session/prompt" });
    await agent(
      { jsonrpc: "2.0", id: 3, result: { stopReason: "cancelled" } },
      says("new"),
      { jsonrpc: "2.0", id: "1:9", result: { stopReason: "end_turn" } },
    );
    expect(server().acp()).toEqual([says("new"), { jsonrpc: "2.0", id: 9, result: { stopReason: "end_turn" } }]);
  });

  it("is not cancelled for the next prompt once it is over", async () => {
    await prompted();
    await agent({ jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    await resumesUnanswered();
    server().says(prompt(9, undefined));
    server().answers(false);
    await flush();
    expect(toAgent.map((m) => m.method)).toEqual(["session/prompt"]);
  });

  it("gives way to a session AgentRQ opens after a refusal that was lost", async () => {
    await prompted();
    await resumesUnanswered();
    server().says({ jsonrpc: "2.0", id: 9, method: "session/resume", params: { sessionId: "S1", mcpServers: [] } });
    server().answers(false);
    await flush();
    expect(toAgent.map((m) => m.method)).toEqual(["session/cancel", "session/resume"]);
  });

  it("opens a session under AgentRQ's own name for it once an offer is let go", async () => {
    await prompted(OLD);
    await agent({ jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    await moves("B");
    server().says(prompt(9, "200.0", "S2")); // S1 to the agent
    await moves("C");
    server().onclose?.({ code: 1006, reason: "" });
    vi.advanceTimersByTime(1000);
    server().welcomes("C", NEW, { resumed: true });
    toAgent = [];
    server().says({ jsonrpc: "2.0", id: 9, method: "session/resume", params: { sessionId: "S2", mcpServers: [] } });
    await flush();
    expect(toAgent.map((m) => [m.method, m.params.sessionId])).toEqual([["session/cancel", "S1"], ["session/resume", "S2"]]);
  });

  it("has its requests closed on a refusal, even past what is kept of it", async () => {
    await prompted();
    await moves("B");
    await agent(asks(7), says("x".repeat(17 * 1024 * 1024)));
    toAgent = [];
    server().answers(false);
    await flush();
    expect(toAgent).toEqual(cancelled);
  });

  it("closes only its own requests when it is refused", async () => {
    await prompted();
    await agent(asks(7));
    await moves("B");
    const login = { jsonrpc: "2.0", id: 8, method: "elicitation/create", params: { requestId: 99, mode: "url", message: "Log in" } };
    await agent(login);
    expect(server().acp()).toEqual([login]);
    toAgent = [];
    server().answers(false);
    await flush();
    expect(toAgent).toEqual(cancelled);
    server().says({ jsonrpc: "2.0", id: 8, result: { action: "accept" } });
    await flush();
    expect(toAgent.at(-1)).toEqual({ jsonrpc: "2.0", id: 8, result: { action: "accept" } });
  });

  it("is not kept without end while AgentRQ is away in the middle of a replay", async () => {
    await prompted();
    await agent(...Array.from({ length: 600 }, (_, i) => says(`${i} `)));
    await moves("B");
    server().answers(true);
    server().onclose?.({ code: 1006, reason: "" });
    const long = says("x".repeat(9 * 1024 * 1024));
    await agent(long, long, long, long, says("more"));
    expect(printed()).toMatch(/Too much waits behind the turn/);
    vi.advanceTimersByTime(1000);
    expect(server().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
  });

  it("is told on a new connection when AgentRQ does not keep up with a replay", async () => {
    await prompted();
    await agent(...Array.from({ length: 600 }, (_, i) => says(`${i} `)));
    await moves("B");
    server().answers(true);
    const long = says("x".repeat(9 * 1024 * 1024));
    await agent(long, long, long, long);
    expect(server().sent).toEqual([]);
    expect(server().init.headers["X-AgentRQ-Resume"]).toBeUndefined();
    server().welcomes("C");
    // The journal has not all of it either, so the task is carried on instead.
    expect(server().offers()).toEqual([{ agentrqBridge: "turn", connectionId: "B" }]);
  });

  it("is gone with an agent that exits", async () => {
    await prompted();
    server().says({ agentrqBridge: "restart", reason: "asked" });
    await flush();
    server().welcomes("B");
    expect(server().offers()).toEqual([{ agentrqBridge: "turn", connectionId: "A" }]);
  });

  it("is not a turn at all once AgentRQ closed its session", async () => {
    await prompted();
    await agent({ jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    server().says({ jsonrpc: "2.0", id: 4, method: "session/close", params: { sessionId: "S1" } });
    await agent({ jsonrpc: "2.0", id: 4, result: {} });
    await moves("B");
    server().answers(false);
    expect(server().acp()).toEqual([]);
  });
});

describe("a command Stop left running", () => {
  const CODEX = { name: "@agentclientprotocol/codex-acp" };
  // As codex-acp 2.18.0 reports them.
  const runs = (id: string, title = "sleep 60", sessionId = "S1") =>
    update(sessionId, "tool_call", {
      toolCallId: id,
      kind: "execute",
      title,
      status: "in_progress",
      rawInput: { command: `/bin/bash -lc '${title}'`, cwd: "/work" },
    });
  const ends = (id: string, status = "failed") => update("S1", "tool_call_update", { toolCallId: id, status });
  const stopped = { jsonrpc: "2.0", id: 3, result: { stopReason: "cancelled" } };
  const promptedTo = async (agentInfo?: { name: string }) => {
    await started(NEW, agentInfo);
    server().says(prompt(3, "100.0"));
    await flush();
    server().sent = [];
  };
  const texts = () => server().acp().map((m) => m.params?.update?.content?.text).filter(Boolean);

  it("is named in the turn's answer, before the turn ends", async () => {
    await promptedTo(CODEX);
    await agent(runs("a"), runs("b", "make test"), ends("b", "completed"), stopped);
    expect(texts()).toEqual([
      "\n\n⚠️ The turn was stopped, but the agent did not say that this command ended. It may still be running on the machine:\n\n```\nsleep 60\n```",
    ]);
    expect(server().acp().at(-1)).toEqual(stopped);
  });

  it("is not told of one that ended, was denied or never ran: codex-acp closes those", async () => {
    await promptedTo(CODEX);
    await agent(runs("a"), ends("a"), stopped);
    expect(texts()).toEqual([]);
  });

  it("is known by its approval request when the agent shows it as a search", async () => {
    await promptedTo(CODEX);
    const search = (id: string) =>
      update("S1", "tool_call", { toolCallId: id, kind: "search", title: `Search for '${id}'`, status: "in_progress" });
    const approval = (id: number, call: string, sessionId = "S1") => ({
      jsonrpc: "2.0",
      id,
      method: "session/request_permission",
      params: {
        sessionId,
        toolCall: { toolCallId: call, title: `Search for '${call}'`, rawInput: { command: `rg ${call} /` }, kind: "execute", status: "pending" },
      },
    });
    await agent(search("a"), approval(7, "a"), search("b"), approval(8, "b"), ends("b"), approval(9, "c", "S9"), stopped);
    expect(texts()).toHaveLength(1);
    expect(texts()[0]).toContain("```\nSearch for 'a'\n```");
    expect(texts()[0]).not.toContain("'b'");
    expect(texts()[0]).not.toContain("'c'");
  });

  it("is told of commands only, and only of this turn's session", async () => {
    await promptedTo(CODEX);
    await agent(
      update("S1", "tool_call", { toolCallId: "m", kind: "execute", title: "task", status: "in_progress", rawInput: { server: "x" } }),
      update("S1", "tool_call", { toolCallId: "r", kind: "read", title: "read", status: "in_progress", rawInput: { command: "x" } }),
      runs("o", "sleep 9", "S9"),
      stopped,
    );
    expect(texts()).toEqual([]);
  });

  it("is not told when the turn ended by itself, or of an agent that may leave any call open", async () => {
    await promptedTo(CODEX);
    await agent(runs("a"), { jsonrpc: "2.0", id: 3, result: { stopReason: "end_turn" } });
    expect(texts()).toEqual([]);
    process.emit("SIGTERM");
    for (const other of [undefined, { name: "another-agent" }]) {
      await promptedTo(other);
      await agent(runs("a"), stopped);
      expect(texts()).toEqual([]);
      process.emit("SIGTERM");
    }
  });

  it("is told once, on the connection that took the turn over", async () => {
    await promptedTo(CODEX);
    await agent(runs("a"));
    await moves("B");
    await agent(stopped);
    expect(texts()).toEqual([]);
    server().answers(true);
    await flush();
    expect(texts()).toHaveLength(1);
    expect(server().acp().at(-1)).toMatchObject({ result: { stopReason: "cancelled" } });
  });
});
