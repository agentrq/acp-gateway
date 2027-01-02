import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { setVerbose } from "../log.js";
import { Writable, Readable } from "node:stream";
import { existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { EventEmitter } from "node:events";
import * as path from "node:path";
import * as acp from "@agentclientprotocol/sdk";
import {
  AuthenticationFailed,
  createSessionWithAuth,
  isInteractiveTerminal,
  openAgentConnection,
  agentExitFailed,
  showAgentStderr,
  shouldPrintBanner,
  parseGatewayArgs,
  assertAgentRunnable,
  helpText,
  isRunnable,
  resolveOnPath,
  spawnTarget,
  needsShell,
  escapeCmdCommand,
  quoteForCmd,
  spawnArgsFor,
  terminateAgentProcess,
  printHelp,
  resolveAgentCommand,
  runListAgents,
  runAgentCommand,
  loadWorkspace,
  makeIsolatedDir,
  trustIsolatedDir,
  terminateAgentNow,
  WORKSPACE_OPTIONAL_COMMANDS,
  CLOSE_SESSION_TIMEOUT_MS,
  supportsCloseSession,
  closeSession,
  nativeOptionsFor,
  startNativeMode,
  runGateway,
  npxHolds,
  npxUnlinkedBin,
  launchFor,
  packageName,
  verifyLogin,
} from "../index.js";
import { AUTH_REQUIRED_CODE } from "../auth.js";
import { AgentNotInstalled, defaultCacheDir } from "../agentInstall.js";
import type { McpServerConfig } from "../config.js";

// Real emitters so the agent-process lifecycle handlers can be exercised.
const { spawnedAgents, everyAgent } = vi.hoisted(() => ({
  spawnedAgents: [] as any[],
  /** Those of earlier tests as well. */
  everyAgent: [] as any[],
}));

vi.mock("node:child_process", async () => {
  const { EventEmitter } = await import("node:events");
  const { Writable, Readable, PassThrough } = await import("node:stream");
  return {
    spawnSync: vi.fn(),
  spawn: vi.fn(() => {
      const child: any = new EventEmitter();
      child.stdin = new Writable({ write(chunk, encoding, callback) { callback(); } });
      child.stdout = new Readable({ read() { this.push(null); } });
      child.stderr = new PassThrough();
      child.kill = vi.fn();
      spawnedAgents.push(child);
      everyAgent.push(child);
      return child;
    }),
  };
});

/** Lets a test make the next `session/new` fail, e.g. with auth_required. */
const { newSessionError, newSessionHangs } = vi.hoisted(() => ({
  newSessionError: { value: null as unknown },
  /** Lets a test make `session/new` never answer, like an agent gone quiet. */
  newSessionHangs: { value: false },
}));

vi.mock("@agentclientprotocol/sdk", async () => {
  const actual = await vi.importActual<typeof import("@agentclientprotocol/sdk")>("@agentclientprotocol/sdk");
  return {
    ...actual,
    ClientSideConnection: vi.fn().mockImplementation(function() {
      return {
        initialize: vi.fn().mockResolvedValue({ protocolVersion: "0.1.0" }),
        newSession: vi.fn().mockImplementation(async () => {
          if (newSessionHangs.value) return new Promise(() => {});
          if (newSessionError.value) throw newSessionError.value;
          return { sessionId: "test-sess-123" };
        }),
        prompt: vi.fn().mockResolvedValue({ stopReason: "complete" }),
      };
    }),
  };
});

describe("index", () => {
  afterEach(() => setVerbose(false));
  describe("openAgentConnection", () => {
    beforeEach(() => {
      spawnedAgents.length = 0;
    });

    it("should pass clientInfo and the url elicitation capability in initialize handshake", async () => {
      const initSpy = vi.fn().mockResolvedValue({
        protocolVersion: "0.1.0",
      });
      vi.mocked(acp.ClientSideConnection).mockImplementationOnce(function () {
        return {
          initialize: initSpy,
        } as any;
      } as any);

      await openAgentConnection({
        acpCmdArgs: ["node", "agent.js"],
        label: "init-test",
      });

      expect(initSpy).toHaveBeenCalledWith(
        expect.objectContaining({
          clientInfo: expect.objectContaining({
            name: "@agentrq/acp-gateway",
            version: expect.any(String),
          }),
          clientCapabilities: expect.objectContaining({
            elicitation: { url: {} },
          }),
        }),
      );
    });

    it("waits on Windows until all an agent started is gone", () => {
      const child = { pid: 42, kill: vi.fn() };
      const run = vi.fn().mockReturnValueOnce({}).mockReturnValueOnce({ error: new Error("ENOENT") });
      terminateAgentNow(child, "win32", run as any);
      expect(run).toHaveBeenCalledWith("taskkill", ["/pid", "42", "/T", "/F"], expect.anything());
      expect(child.kill).not.toHaveBeenCalled();
      terminateAgentNow(child, "win32", run as any);
      expect(child.kill).toHaveBeenCalledTimes(1);
      for (const gone of [{ exitCode: 0 }, { exitCode: null, signalCode: "SIGKILL" }]) {
        terminateAgentNow({ ...child, ...gone }, "win32", run as any);
      }
      expect(run).toHaveBeenCalledTimes(2);
    });

    it("ends an agent that refuses the handshake", async () => {
      vi.mocked(acp.ClientSideConnection).mockImplementationOnce(function () {
        return { initialize: vi.fn().mockRejectedValue(new Error("No licence")) } as any;
      } as any);

      await expect(openAgentConnection({ acpCmdArgs: ["node", "agent.js"], label: "refuses" })).rejects.toThrow("No licence");
      expect(spawnedAgents.at(-1)!.kill).toHaveBeenCalled();
    });

    it("ends its agents when the gateway is told to end, and listens only while one runs", async () => {
      const kill = vi.spyOn(process, "kill").mockReturnValue(true);
      const allGone = () => everyAgent.forEach((agent) => agent.emit("exit", 0, null));
      allGone();
      const before = process.listenerCount("SIGTERM");
      const open = (label: string) => openAgentConnection({ acpCmdArgs: ["node", "agent.js"], label });
      await open("first");
      await open("second");
      const [first, second] = spawnedAgents.slice(-2);
      const listener = process.listeners("SIGTERM").at(0) as (signal: string) => void;
      // The terminal may be gone by now.
      const stdin = process.stdin as any;
      const { setRawMode } = stdin;
      stdin.setRawMode = vi.fn(() => { throw new Error("setRawMode EIO"); });
      listener("SIGTERM");
      expect(stdin.setRawMode).toHaveBeenCalledWith(false);
      stdin.setRawMode = setRawMode;
      expect(first.kill).toHaveBeenCalled();
      expect(second.kill).toHaveBeenCalled();
      // It dies of the signal itself, which nobody listens to any more.
      expect(process.listenerCount("SIGTERM")).toBe(before);
      expect(kill).toHaveBeenCalledWith(process.pid, "SIGTERM");
      // A bridge that is signing in listens too, and does the rest itself.
      allGone();
      kill.mockClear();
      const bridge = vi.fn();
      process.on("SIGTERM", bridge);
      await open("for the bridge");
      listener("SIGTERM");
      expect(kill).not.toHaveBeenCalled();
      process.off("SIGTERM", bridge);
      kill.mockRestore();
      allGone();
      await open("third");
      expect(process.listenerCount("SIGTERM")).toBe(before + 1);
      allGone();
      expect(process.listenerCount("SIGTERM")).toBe(before);
    });

    it("spawns an ordinary agent command directly", async () => {
      const { spawn } = await import("node:child_process");
      await openAgentConnection({
        acpCmdArgs: ["node", "agent.js"],
        label: "spawn-plain",
      });

      expect(vi.mocked(spawn)).toHaveBeenLastCalledWith(
        "node",
        ["agent.js"],
        expect.objectContaining({ shell: false }),
      );
    });

    it("resolves npx on Windows and spawns the batch file through a shell", async () => {
      // The whole reported failure in one test: the registry says "npx", the
      // machine has it as npx.cmd, and a batch file needs a shell to start.
      const { spawn } = await import("node:child_process");
      const dir = mkdtempSync(join(tmpdir(), "acp-gateway-path-"));
      writeFileSync(join(dir, "npx.cmd"), "");
      const platform = process.platform;
      Object.defineProperty(process, "platform", { value: "win32", configurable: true });
      vi.stubEnv("PATH", dir);
      vi.stubEnv("PATHEXT", ".EXE;.cmd");
      try {
        await openAgentConnection({
          acpCmdArgs: ["npx", "-y", "@zed-industries/codex-acp"],
            label: "spawn-windows",
        });
      } finally {
        Object.defineProperty(process, "platform", { value: platform, configurable: true });
        vi.unstubAllEnvs();
      }

      expect(vi.mocked(spawn)).toHaveBeenLastCalledWith(
        join(dir, "npx.cmd"),
        ['^"-y^"', '^"@zed-industries/codex-acp^"'],
        expect.objectContaining({ shell: true }),
      );
    });

    it("should report the agent's login methods and survive process failures", async () => {
      setVerbose(true);
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      vi.mocked(acp.ClientSideConnection).mockImplementationOnce(function () {
        return {
          initialize: vi.fn().mockResolvedValue({
            protocolVersion: "0.1.0",
            authMethods: [{ id: "agent-login", name: "Agent login" }],
          }),
        } as any;
      } as any);

      const agent = await openAgentConnection({
        acpCmdArgs: ["node", "agent.js"],
        label: "login",
      });
      const dispose = vi.spyOn(agent.acpClient, "dispose");

      expect(agent.initResult.authMethods).toHaveLength(1);
      expect(errorSpy.mock.calls.flat().join("\n")).toContain("Agent login (agent-login)");

      agent.process.emit("error", new Error("spawn failed"));
      agent.process.stdin.emit("error", new Error("EPIPE"));
      expect(dispose).toHaveBeenCalledTimes(1);

      errorSpy.mockRestore();
    });
  });

  describe("agent output", () => {
    function mockInit() {
      vi.mocked(acp.ClientSideConnection).mockImplementationOnce(function () {
        return {
          initialize: vi.fn().mockResolvedValue({ protocolVersion: "0.1.0" }),
        } as any;
      } as any);
    }

    it("keeps the agent's own logging off the terminal while it runs", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const writeSpy = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
      mockInit();
      const agent = await openAgentConnection({
        acpCmdArgs: ["node", "agent.js"],
        label: "list-models",
      });

      agent.process.stderr.write("I1002 Starting AGY ACP Server...\n");
      await new Promise((r) => setImmediate(r));
      agent.process.emit("exit", 0, null);

      expect(writeSpy).not.toHaveBeenCalled();
      expect(errorSpy).not.toHaveBeenCalled();
      writeSpy.mockRestore();
      errorSpy.mockRestore();
    });

    it("shows the end of the agent's logging when it fails", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      mockInit();
      const agent = await openAgentConnection({
        acpCmdArgs: ["node", "agent.js"],
        label: "task t1",
      });

      agent.process.stderr.write("E1002 credentials missing\n");
      await new Promise((r) => setImmediate(r));
      agent.process.emit("exit", 2, null);

      const printed = errorSpy.mock.calls.flat().join("\n");
      expect(printed).toContain("Agent process for task t1 exited (code=2, signal=null)");
      expect(printed).toContain("The agent's last output:\nE1002 credentials missing");
      errorSpy.mockRestore();
    });

    it("passes the agent's logging straight through under --verbose", async () => {
      setVerbose(true);
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const writeSpy = vi.spyOn(process.stderr, "write").mockImplementation(() => true);
      mockInit();
      const agent = await openAgentConnection({
        acpCmdArgs: ["node", "agent.js"],
        label: "task t1",
      });

      agent.process.stderr.write("I1002 hello\n");
      await new Promise((r) => setImmediate(r));
      agent.process.emit("exit", 0, null);

      expect(writeSpy.mock.calls.map((c) => String(c[0])).join("")).toContain("I1002 hello");
      expect(errorSpy).toHaveBeenCalledWith(
        "[acp] Agent process for task t1 exited (code=0, signal=null)",
      );
      writeSpy.mockRestore();
      errorSpy.mockRestore();
    });

    it("shows the agent's logging when it dies before the handshake", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      let child: any;
      vi.mocked(acp.ClientSideConnection).mockImplementationOnce(function () {
        child = spawnedAgents[spawnedAgents.length - 1];
        return {
          initialize: vi.fn().mockImplementation(async () => {
            child.stderr.write("E1002 fatal: no credentials\n");
            await new Promise((r) => setImmediate(r));
            throw new Error("ACP connection closed");
          }),
        } as any;
      } as any);

      await expect(
        openAgentConnection({ acpCmdArgs: ["node", "agent.js"], label: "list-models" }),
      ).rejects.toThrow("ACP connection closed");
      expect(errorSpy).toHaveBeenCalledWith(
        "[acp] The agent's last output:\nE1002 fatal: no credentials",
      );

      // Already shown, so a later failed exit does not repeat it.
      errorSpy.mockClear();
      child.emit("exit", 1, null);
      expect(errorSpy.mock.calls.flat().join("\n")).not.toContain("E1002");
      errorSpy.mockRestore();
    });

    it("tells a failed exit from a routine one", () => {
      expect(agentExitFailed(0, null)).toBe(false);
      expect(agentExitFailed(1, null)).toBe(true);
      expect(agentExitFailed(null, "SIGTERM")).toBe(false);
      expect(agentExitFailed(null, "SIGKILL")).toBe(false);
      expect(agentExitFailed(null, "SIGINT")).toBe(false);
      expect(agentExitFailed(null, "SIGSEGV")).toBe(true);
      expect(agentExitFailed(null, null)).toBe(false);
    });

    it("shows nothing when the failed agent said nothing", () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      showAgentStderr("");
      showAgentStderr("  \n");
      expect(errorSpy).not.toHaveBeenCalled();
      errorSpy.mockRestore();
    });

    it("does not repeat the agent's logging under --verbose", () => {
      setVerbose(true);
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      showAgentStderr("already printed");
      expect(errorSpy).not.toHaveBeenCalled();
      errorSpy.mockRestore();
    });
  });

  describe("shouldPrintBanner", () => {
    it("prints the Starting line only for a gateway that keeps running", () => {
      expect(shouldPrintBanner({ command: "run", json: false, verbose: false })).toBe(true);
      expect(shouldPrintBanner({ command: "list-models", json: false, verbose: false })).toBe(false);
      expect(shouldPrintBanner({ command: "list-models", json: false, verbose: true })).toBe(true);
      expect(shouldPrintBanner({ command: "run", json: true, verbose: true })).toBe(false);
    });
  });

  describe("createSessionWithAuth", () => {
    const auth = {
      methods: [{ id: "agent-login", name: "Agent login" }] as any,
      launch: { command: "node", args: ["agent.js"] },
    };

    it("should start the session directly when no login is needed", async () => {
      const connection: any = {
        newSession: vi.fn().mockResolvedValue({ sessionId: "s1" }),
        authenticate: vi.fn(),
      };

      const result = await createSessionWithAuth(connection, {} as any, auth);

      expect(result.sessionId).toBe("s1");
      expect(connection.authenticate).not.toHaveBeenCalled();
    });

    it("should surface failures that are not about authentication", async () => {
      const connection: any = {
        newSession: vi.fn().mockRejectedValue(new Error("cwd does not exist")),
        authenticate: vi.fn(),
      };

      await expect(createSessionWithAuth(connection, {} as any, auth)).rejects.toThrow(
        "cwd does not exist",
      );
      expect(connection.authenticate).not.toHaveBeenCalled();
    });

    const authRequired = () =>
      Object.assign(new Error("Authentication required"), { code: AUTH_REQUIRED_CODE });

    it("should log in and retry when the agent refuses without a login", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const connection: any = {
        newSession: vi.fn().mockRejectedValueOnce(authRequired()).mockResolvedValue({ sessionId: "s2" }),
        authenticate: vi.fn().mockResolvedValue({}),
      };

      const result = await createSessionWithAuth(connection, {} as any, auth);

      expect(result.sessionId).toBe("s2");
      expect(connection.authenticate).toHaveBeenCalledWith({ methodId: "agent-login" });
      expect(errorSpy).toHaveBeenCalledWith(
        "[auth] Agent requires authentication before a session can start.",
      );
      errorSpy.mockRestore();
    });

    it("should report a login that does not help as an authentication failure", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const connection: any = {
        newSession: vi.fn().mockRejectedValue(authRequired()),
        authenticate: vi.fn().mockResolvedValue({}),
      };

      const failure = await createSessionWithAuth(connection, {} as any, auth).catch((e) => e);

      expect(failure).toBeInstanceOf(AuthenticationFailed);
      expect(failure).toMatchObject({ name: "AuthenticationFailed", hasLogin: true });
      expect(failure.message).toBe("Authentication required");
      errorSpy.mockRestore();
    });

    it("should say when the agent offers no login at all", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const connection: any = {
        newSession: vi.fn().mockRejectedValue(authRequired()),
        authenticate: vi.fn(),
      };

      const failure = await createSessionWithAuth(connection, {} as any, { ...auth, methods: [] }).catch(
        (e) => e,
      );

      expect(failure).toBeInstanceOf(AuthenticationFailed);
      expect(failure.hasLogin).toBe(false);
      errorSpy.mockRestore();
    });

    it("should describe a failure that is not an Error", () => {
      expect(new AuthenticationFailed("no").message).toBe("no");
    });

    const namesItsLogin = () =>
      Object.assign(new Error("Authentication required"), {
        code: AUTH_REQUIRED_CODE,
        data: { details: "This agent cannot sign in over ACP. Please run `node login` then try again." },
      });

    it("should run the sign-in command an agent with no login methods names, at a terminal", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      spawnedAgents.length = 0;
      const connection: any = {
        newSession: vi.fn().mockRejectedValueOnce(namesItsLogin()).mockRejectedValueOnce(namesItsLogin()).mockResolvedValue({ sessionId: "s3" }),
        authenticate: vi.fn(),
      };

      const pending = createSessionWithAuth(connection, {} as any, { ...auth, methods: [], interactive: true });
      await vi.waitFor(() => expect(spawnedAgents.length).toBe(1));
      spawnedAgents[0].emit("exit", 0, null);

      await expect(pending).resolves.toMatchObject({ sessionId: "s3" });
      expect(errorSpy).toHaveBeenCalledWith("[auth] Logged in: the agent accepts a session.");
      errorSpy.mockRestore();
    });

    it("should not run a named sign-in command without a terminal", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      spawnedAgents.length = 0;
      const connection: any = { newSession: vi.fn().mockRejectedValue(namesItsLogin()), authenticate: vi.fn() };

      const failure = await createSessionWithAuth(connection, {} as any, { ...auth, methods: [] }).catch((e) => e);

      expect(failure).toBeInstanceOf(AuthenticationFailed);
      expect(spawnedAgents).toHaveLength(0);
      errorSpy.mockRestore();
    });
  });

  describe("verifyLogin", () => {
    let errorSpy: any;
    beforeEach(() => {
      spawnedAgents.length = 0;
      errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    });
    afterEach(() => errorSpy.mockRestore());

    const refusal = (details?: string) =>
      Object.assign(new Error("Authentication required"), { code: AUTH_REQUIRED_CODE, ...(details ? { data: { details } } : {}) });
    const agentThat = (...answers: unknown[]) => {
      const opened: any[] = [];
      const open = vi.fn(async () => {
        const answer = answers[opened.length];
        const agent = {
          connection: { newSession: vi.fn(async () => { if (answer instanceof Error) throw answer; return { sessionId: "ok" }; }) },
          process: { kill: vi.fn() },
          acpClient: { dispose: vi.fn() },
        };
        opened.push(agent);
        return agent as any;
      });
      return { open, opened };
    };
    const printed = () => errorSpy.mock.calls.flat().join("\n");

    it("says the agent is logged in only once a fresh agent accepts a session", async () => {
      const { open, opened } = agentThat("ok");
      await verifyLogin(["node", "agent.js"], undefined, { name: "Login", id: "l" }, false, open);
      expect(printed()).toContain('[auth] Logged in with "Login" (l): the agent accepts a session.');
      expect(opened[0].process.kill).toHaveBeenCalled();
      expect(opened[0].acpClient.dispose).toHaveBeenCalled();
    });

    it("has Cursor trust the empty directory the check runs in, which nobody can have trusted", async () => {
      const { open } = agentThat("ok");
      await verifyLogin(["cursor-agent", "acp"], undefined, undefined, false, open);
      expect(open).toHaveBeenCalledWith(expect.objectContaining({ acpCmdArgs: ["cursor-agent", "--trust", "acp"] }));
    });

    it("runs the sign-in command the refusal names, once, and checks again", async () => {
      const { open } = agentThat(refusal("Please run `node login`"), "ok");
      const pending = verifyLogin(["node", "agent.js"], { A: "1" }, undefined, true, open);
      await vi.waitFor(() => expect(spawnedAgents.length).toBe(1));
      spawnedAgents[0].emit("exit", 0, null);
      await pending;
      expect(open).toHaveBeenCalledTimes(2);
      expect(printed()).toContain("[auth] Logged in: the agent accepts a session.");
    });

    it("reports a sign-in the agent still refuses, naming the command to run where nobody can run it here", async () => {
      await expect(
        verifyLogin(["node", "agent.js"], undefined, undefined, false, agentThat(refusal("Please run `node login`")).open),
      ).rejects.toThrow(/still refuses to start a session after the login: Authentication required: Please run `node login`\. Run "node login"/);
      await expect(verifyLogin(["node", "agent.js"], undefined, undefined, true, agentThat(refusal()).open)).rejects.toThrow(
        /still refuses to start a session after the login: Authentication required$/,
      );
    });

    it("stops after one named sign-in that did not help", async () => {
      const { open } = agentThat(refusal("Please run `node login`"), refusal("Please run `node login`"));
      const pending = verifyLogin(["node", "agent.js"], undefined, undefined, true, open);
      await vi.waitFor(() => expect(spawnedAgents.length).toBe(1));
      spawnedAgents[0].emit("exit", 0, null);
      await expect(pending).rejects.toThrow(/still refuses/);
      expect(open).toHaveBeenCalledTimes(2);
    });

    it("passes on a failure that is not about signing in", async () => {
      await expect(
        verifyLogin(["node", "agent.js"], undefined, undefined, false, agentThat(new Error("cwd gone")).open),
      ).rejects.toThrow("cwd gone");
      const failingOpen = vi.fn().mockRejectedValue(new Error("spawn failed"));
      await expect(verifyLogin(["node"], undefined, undefined, false, failingOpen)).rejects.toThrow("spawn failed");
    });
  });

  describe("parseGatewayArgs", () => {
    it("should default to bridging tasks", () => {
      expect(parseGatewayArgs([])).toEqual({
        permissionTimeoutMs: 30 * 60_000,
        command: "run",
        allowUnverifiedAgent: false,
        json: false,
        verbose: false,
        rest: [],
      });
    });

    it("should turn on verbose output with --verbose", () => {
      expect(parseGatewayArgs(["--verbose"]).verbose).toBe(true);
      expect(parseGatewayArgs(["--verbose", "gemini"]).rest).toEqual(["gemini"]);
    });

    it("should take the permission timeout in minutes", () => {
      expect(parseGatewayArgs(["--permission-timeout", "5"]).permissionTimeoutMs).toBe(300_000);
      // Zero is a deliberate "wait indefinitely", so it must not be ignored.
      expect(parseGatewayArgs(["--permission-timeout", "0"]).permissionTimeoutMs).toBe(0);
    });

    it("should keep the default when the timeout makes no sense", () => {
      expect(parseGatewayArgs(["--permission-timeout"]).permissionTimeoutMs).toBe(30 * 60_000);
      expect(parseGatewayArgs(["--permission-timeout", "soon"]).permissionTimeoutMs).toBe(
        30 * 60_000,
      );
      expect(parseGatewayArgs(["--permission-timeout", "-5"]).permissionTimeoutMs).toBe(
        30 * 60_000,
      );
    });

    it("should read the preferred auth method", () => {
      expect(parseGatewayArgs(["--auth-method", "oauth"])).toMatchObject({
        command: "run",
        authMethodId: "oauth",
      });
      expect(parseGatewayArgs(["--auth-method"]).authMethodId).toBeUndefined();
    });

    it("should recognise the auth commands", () => {
      expect(parseGatewayArgs(["--login"])).toMatchObject({ command: "login" });
      expect(parseGatewayArgs(["--login", "oauth"])).toMatchObject({
        command: "login",
        authMethodId: "oauth",
      });
      expect(parseGatewayArgs(["--logout"]).command).toBe("logout");
      expect(parseGatewayArgs(["--list-auth-methods"]).command).toBe("list-auth-methods");
    });

    it("should keep tokens it does not recognise as the agent command", () => {
      const options = parseGatewayArgs(["--debug", "--login"]);
      expect(options.command).toBe("login");
      expect(options.rest).toEqual(["--debug"]);
    });

    it("should collect an agent command given without a -- separator", () => {
      expect(parseGatewayArgs(["gemini", "--acp"])).toMatchObject({
        rest: ["gemini", "--acp"],
      });
    });

    it("should no longer know --max-concurrency, leaving it to the agent command", () => {
      expect(parseGatewayArgs(["--max-concurrency", "4", "--", "gemini"])).not.toHaveProperty("maxConcurrency");
      expect(parseGatewayArgs(["--max-concurrency", "4", "gemini"]).rest).toEqual([
        "--max-concurrency",
        "4",
        "gemini",
      ]);
    });

    it("should read the registry options", () => {
      expect(parseGatewayArgs(["--agent", "gemini"])).toMatchObject({
        agentId: "gemini",
        command: "run",
      });
      expect(parseGatewayArgs(["--agent"]).agentId).toBeUndefined();
      expect(parseGatewayArgs(["--list-agents"]).command).toBe("list-agents");
      expect(parseGatewayArgs(["--allow-unverified-agent"]).allowUnverifiedAgent).toBe(true);
      expect(
        parseGatewayArgs(["--registry-url", "http://localhost/registry.json"]).registryUrl,
      ).toBe("http://localhost/registry.json");
      expect(parseGatewayArgs(["--registry-url"]).registryUrl).toBeUndefined();
    });

    it("should take a path to an MCP config", () => {
      expect(
        parseGatewayArgs(["--mcp-json", "/elsewhere/work-servers.json"]),
      ).toMatchObject({
        mcpJsonPath: "/elsewhere/work-servers.json",
        command: "run",
        rest: [],
      });

      // The path is consumed, so it cannot fall through into `rest` — which is
      // the agent command when no `--` was used.
      expect(
        parseGatewayArgs(["--mcp-json", "/elsewhere/servers.json", "gemini", "--acp"]).rest,
      ).toEqual(["gemini", "--acp"]);
    });

    it("should say so when --mcp-json is given no path", () => {
      // Ignoring it silently would start the gateway against whatever config
      // happened to be near the working directory — the very thing the flag
      // was typed to avoid.
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});

      expect(parseGatewayArgs(["--mcp-json"]).mcpJsonPath).toBeUndefined();

      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining("--mcp-json provided without a path"),
      );
      errorSpy.mockRestore();
    });

    it("leaves --acp-url unset unless it is given", () => {
      expect(parseGatewayArgs(["--agent", "gemini"]).acpUrl).toBeUndefined();
    });

    it("still accepts --acp-version 1, from launch scripts written before v1 was the only mode", () => {
      expect(
        parseGatewayArgs(["--acp-version", "1", "--acp-url", "wss://x/api/acp/v1", "gemini"]),
      ).toMatchObject({ command: "run", acpUrl: "wss://x/api/acp/v1", rest: ["gemini"] });
    });

    it.each([["2"], ["3"], ["v1"], [undefined]])("refuses --acp-version %s", (value) => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const exitSpy = vi.spyOn(process, "exit").mockImplementation((() => {
        throw new Error("exit");
      }) as never);

      expect(() => parseGatewayArgs(value ? ["--acp-version", value] : ["--acp-version"])).toThrow("exit");

      expect(errorSpy).toHaveBeenCalledWith("[acp-gateway] --acp-version must be 1, the only version supported");
      expect(exitSpy).toHaveBeenCalledWith(1);
      errorSpy.mockRestore();
      exitSpy.mockRestore();
    });

    it("says so when --acp-url is given no URL", () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      expect(parseGatewayArgs(["--acp-url"]).acpUrl).toBeUndefined();
      expect(errorSpy).toHaveBeenCalledWith(expect.stringContaining("--acp-url provided without a URL"));
      errorSpy.mockRestore();
    });

    it("should recognise model options", () => {
      expect(parseGatewayArgs(["--list-models"])).toMatchObject({ command: "list-models" });
      expect(parseGatewayArgs(["--model", "claude-3-7-sonnet"])).toMatchObject({
        command: "run",
        modelId: "claude-3-7-sonnet",
      });
      expect(parseGatewayArgs(["--model"]).modelId).toBeUndefined();
    });

    it("should recognise both spellings of the help flag", () => {
      expect(parseGatewayArgs(["--help"]).command).toBe("help");
      expect(parseGatewayArgs(["-h"]).command).toBe("help");
    });
  });

  describe("isRunnable", () => {
    it("finds a command on PATH", () => {
      expect(isRunnable("node", { PATH: process.env.PATH }, process.platform)).toBe(true);
    });

    it("does not find one that is not there", () => {
      expect(isRunnable("acp-gateway-no-such-command", { PATH: process.env.PATH })).toBe(false);
      expect(isRunnable("node", { PATH: "" })).toBe(false);
      expect(isRunnable("node", {})).toBe(false);
    });

    it("checks a path directly rather than searching PATH", () => {
      expect(isRunnable(process.execPath, {})).toBe(true);
      expect(isRunnable("/no/such/agent", {})).toBe(false);
    });

    it("honours PATHEXT and backslashes on Windows", () => {
      // A bare name on Windows resolves through PATHEXT, so "npx" alone finds
      // nothing while "npx.cmd" would.
      expect(isRunnable("npx", { PATH: "C:\\tools", PATHEXT: ".EXE" }, "win32")).toBe(false);
      expect(isRunnable("C:\\nope\\agent.exe", {}, "win32")).toBe(false);
    });

    it("finds a Windows command that already carries its suffix", () => {
      // The registry launches npm agents as "npx.cmd"; appending PATHEXT to
      // that would only ever look for "npx.cmd.EXE" and friends.
      const dir = mkdtempSync(join(tmpdir(), "acp-gateway-path-"));
      writeFileSync(join(dir, "npx.cmd"), "");
      expect(isRunnable("npx.cmd", { PATH: dir, PATHEXT: ".COM;.EXE;.BAT;.CMD" }, "win32")).toBe(
        true,
      );
      expect(isRunnable("npx.cmd", { PATH: dir }, "win32")).toBe(true);
      // A suffix PATHEXT does not list is still a bare name to complete.
      expect(isRunnable("npx.cmd", { PATH: dir, PATHEXT: ".EXE" }, "win32")).toBe(false);
    });

    it("still completes a bare Windows name from PATHEXT", () => {
      const dir = mkdtempSync(join(tmpdir(), "acp-gateway-path-"));
      writeFileSync(join(dir, "agent.CMD"), "");
      expect(isRunnable("agent", { PATH: dir, PATHEXT: ".EXE;.CMD" }, "win32")).toBe(true);
      expect(isRunnable("agent", { PATH: dir, PATHEXT: ".EXE" }, "win32")).toBe(false);
    });
  });

  describe("resolveOnPath", () => {
    it("returns the file a name resolves to", () => {
      const dir = mkdtempSync(join(tmpdir(), "acp-gateway-path-"));
      writeFileSync(join(dir, "npx.cmd"), "");
      expect(resolveOnPath("npx", { PATH: dir, PATHEXT: ".EXE;.cmd" }, "win32")).toBe(
        join(dir, "npx.cmd"),
      );
      expect(resolveOnPath("npx", { PATH: dir, PATHEXT: ".EXE" }, "win32")).toBeUndefined();
    });

    it("takes the first directory on PATH that has it", () => {
      const first = mkdtempSync(join(tmpdir(), "acp-gateway-path-"));
      const second = mkdtempSync(join(tmpdir(), "acp-gateway-path-"));
      writeFileSync(join(first, "agent.exe"), "");
      writeFileSync(join(second, "agent.exe"), "");
      expect(
        resolveOnPath("agent", { PATH: `${first};${second}`, PATHEXT: ".exe" }, "win32"),
      ).toBe(join(first, "agent.exe"));
    });
  });

  describe("spawnTarget", () => {
    it("leaves a command alone off Windows", () => {
      expect(spawnTarget("npx", { PATH: "/usr/bin" }, "darwin")).toBe("npx");
    });

    it("resolves the suffix a Windows runner is actually installed under", () => {
      // A stock npm install ships npx.cmd, a Volta install ships npx.exe, and
      // only one of those needs a shell to start.
      const batch = mkdtempSync(join(tmpdir(), "acp-gateway-path-"));
      writeFileSync(join(batch, "npx.cmd"), "");
      expect(spawnTarget("npx", { PATH: batch, PATHEXT: ".exe;.cmd" }, "win32")).toBe(
        join(batch, "npx.cmd"),
      );

      const shimmed = mkdtempSync(join(tmpdir(), "acp-gateway-path-"));
      writeFileSync(join(shimmed, "npx.exe"), "");
      const resolved = spawnTarget("npx", { PATH: shimmed, PATHEXT: ".exe;.cmd" }, "win32");
      expect(resolved).toBe(join(shimmed, "npx.exe"));
      expect(needsShell(resolved, "win32")).toBe(false);
    });

    it("falls back to the name when nothing on PATH matches", () => {
      expect(spawnTarget("npx", { PATH: "C:\\nowhere", PATHEXT: ".EXE" }, "win32")).toBe("npx");
      expect(spawnTarget("C:\\tools\\agent.cmd", { PATH: "" }, "win32")).toBe(
        "C:\\tools\\agent.cmd",
      );
    });
  });

  describe("needsShell", () => {
    it("asks for a shell only for Windows batch files", () => {
      expect(needsShell("npx.cmd", "win32")).toBe(true);
      expect(needsShell("C:\\tools\\Agent.BAT", "win32")).toBe(true);
      expect(needsShell("node.exe", "win32")).toBe(false);
      expect(needsShell("npx", "win32")).toBe(false);
    });

    it("never asks for one off Windows", () => {
      expect(needsShell("npx.cmd", "darwin")).toBe(false);
      expect(needsShell("npx", "linux")).toBe(false);
    });
  });

  describe("escapeCmdCommand", () => {
    it("leaves a plain program name alone", () => {
      expect(escapeCmdCommand("npx.cmd")).toBe("npx.cmd");
    });

    it("escapes what cmd.exe would otherwise act on", () => {
      // The space is escaped rather than quoted, so cmd.exe reads the whole
      // path as the program name.
      expect(escapeCmdCommand("C:\\Program Files\\nodejs\\npx.cmd")).toBe(
        "C:\\Program^ Files\\nodejs\\npx.cmd",
      );
      expect(escapeCmdCommand("a&b.cmd")).toBe("a^&b.cmd");
    });
  });

  describe("quoteForCmd", () => {
    it("quotes every argument for both parsers", () => {
      // Quoted for the agent's own argument parser, then escaped so cmd.exe
      // passes those quotes along instead of eating them.
      expect(quoteForCmd("-y")).toBe('^"-y^"');
      expect(quoteForCmd("@zed-industries/codex-acp")).toBe('^"@zed-industries/codex-acp^"');
      expect(quoteForCmd("")).toBe('^"^"');
    });

    it("neutralises whitespace and shell syntax", () => {
      expect(quoteForCmd("two words")).toBe('^"two^ words^"');
      expect(quoteForCmd("a&b|c")).toBe('^"a^&b^|c^"');
      expect(quoteForCmd("%PATH%")).toBe('^"^%PATH^%^"');
    });

    it("escapes twice for a wrapper that re-enters cmd.exe", () => {
      expect(quoteForCmd("a&b", true)).toBe('^^^"a^^^&b^^^"');
    });

    it("doubles the backslashes a quote would otherwise escape", () => {
      expect(quoteForCmd('say "hi"')).toBe('^"say^ \\^"hi\\^"^"');
      expect(quoteForCmd("C:\\dir\\")).toBe('^"C:\\dir\\\\^"');
      // A run of backslashes before a quote is doubled whole, then the quote
      // gets its own: two backslashes and a quote need five and a quote.
      expect(quoteForCmd('a\\\\"b')).toBe('^"a\\\\\\\\\\^"b^"');
    });

    it("stays fast on a long run of backslashes", () => {
      // The two regexes this replaced asked for a run of backslashes followed
      // by a quote, so a long run with no quote after it was re-tried from
      // every position in the run. 50k backslashes took long enough to matter;
      // counting the run once does not care.
      const run = "\\".repeat(50_000);

      const started = Date.now();
      const quoted = quoteForCmd(run);
      const elapsed = Date.now() - started;

      // Untouched, because nothing follows them but the closing quote — which
      // is exactly the case that doubles them.
      expect(quoted).toBe(`^"${"\\".repeat(100_000)}^"`);
      expect(elapsed).toBeLessThan(1_000);
    });
  });

  describe("spawnArgsFor", () => {
    it("passes the command through when no shell is involved", () => {
      expect(spawnArgsFor("npx", ["-y", "some pkg"], "darwin")).toEqual([
        "npx",
        ["-y", "some pkg"],
      ]);
      expect(spawnArgsFor("npx.cmd", ["-y", "codex-acp"], "linux")).toEqual([
        "npx.cmd",
        ["-y", "codex-acp"],
      ]);
    });

    it("escapes twice for an npm bin shim, which re-enters cmd.exe", () => {
      expect(
        spawnArgsFor("C:\\proj\\node_modules\\.bin\\my-agent.cmd", ["--flag"], "win32"),
      ).toEqual(["C:\\proj\\node_modules\\.bin\\my-agent.cmd", ['^^^"--flag^^^"']]);
    });

    it("escapes the command line a Windows shell would re-parse", () => {
      expect(
        spawnArgsFor("C:\\Program Files\\nodejs\\npx.cmd", ["-y", "codex-acp"], "win32"),
      ).toEqual([
        "C:\\Program^ Files\\nodejs\\npx.cmd",
        ['^"-y^"', '^"codex-acp^"'],
      ]);
    });
  });

  describe("terminateAgentProcess", () => {
    it("just kills the process off Windows", () => {
      const child = { pid: 42, kill: vi.fn() };
      const spawnImpl = vi.fn();
      terminateAgentProcess(child, "darwin", spawnImpl as any);
      expect(child.kill).toHaveBeenCalled();
      expect(spawnImpl).not.toHaveBeenCalled();
    });

    it("kills the whole tree on Windows", () => {
      const killer: any = new EventEmitter();
      killer.unref = vi.fn();
      const spawnImpl = vi.fn(() => killer);
      const child = { pid: 4242, kill: vi.fn() };

      terminateAgentProcess(child, "win32", spawnImpl as any);

      expect(spawnImpl).toHaveBeenCalledWith(
        "taskkill",
        ["/pid", "4242", "/T", "/F"],
        { stdio: "ignore" },
      );
      expect(killer.unref).toHaveBeenCalled();
      expect(child.kill).not.toHaveBeenCalled();

      // taskkill itself failing must not leave the agent running.
      killer.emit("error", new Error("not found"));
      expect(child.kill).toHaveBeenCalled();
    });

    it("falls back to a plain kill when the process has no pid", () => {
      const child = { kill: vi.fn() };
      const spawnImpl = vi.fn();
      terminateAgentProcess(child, "win32", spawnImpl as any);
      expect(child.kill).toHaveBeenCalled();
      expect(spawnImpl).not.toHaveBeenCalled();
    });

    it("does nothing when there is no process to end", () => {
      const spawnImpl = vi.fn();
      expect(() => terminateAgentProcess(undefined, "win32", spawnImpl as any)).not.toThrow();
      expect(spawnImpl).not.toHaveBeenCalled();
    });
  });

  describe("assertAgentRunnable", () => {
    it("accepts a command that exists", () => {
      expect(() => assertAgentRunnable("node", false)).not.toThrow();
    });

    it("suggests --agent when the command looks like a registry id", () => {
      expect(() => assertAgentRunnable("antigravity-acp", false)).toThrow(
        /run it with --agent antigravity-acp/,
      );
    });

    it("blames the registry when the id was already resolved", () => {
      expect(() => assertAgentRunnable("acp-gateway-no-such-runner", true)).toThrow(
        /The registry says to run it as "acp-gateway-no-such-runner", which is not installed/,
      );
    });
  });

  describe("runListAgents", () => {
    const registry = {
      version: "1.0.0",
      agents: [
        {
          id: "gemini",
          name: "Gemini CLI",
          version: "0.58.0",
          description: "Google's CLI",
          distribution: { npx: { package: "@google/gemini-cli", args: ["--acp"] } },
        },
      ],
    };

    it("should print every agent and how to run one", async () => {
      const logSpy = vi.spyOn(console, "log").mockImplementation(() => {});
      const fetchImpl = vi.fn().mockResolvedValue({ ok: true, json: async () => registry });

      await runListAgents(undefined, fetchImpl as any);

      const printed = logSpy.mock.calls.flat().join("\n");
      logSpy.mockRestore();
      expect(printed).toContain("ACP registry v1.0.0 — 1 agents");
      expect(printed).toContain("gemini");
      expect(printed).toContain("acp-gateway --agent <id>");
    });

    it("should read a registry the user pointed it at", async () => {
      const logSpy = vi.spyOn(console, "log").mockImplementation(() => {});
      const fetchImpl = vi.fn().mockResolvedValue({ ok: true, json: async () => registry });

      await runListAgents("http://localhost/registry.json", fetchImpl as any);
      logSpy.mockRestore();

      expect(fetchImpl).toHaveBeenCalledWith("http://localhost/registry.json");
    });

    it("should print a single JSON line and nothing else when asked for JSON", async () => {
      const logSpy = vi.spyOn(console, "log").mockImplementation(() => {});
      const fetchImpl = vi.fn().mockResolvedValue({ ok: true, json: async () => registry });

      await runListAgents(undefined, fetchImpl as any, true);

      // Exactly one console.log call: a caller parsing this as JSON must not
      // have to reassemble it out of several lines, or filter out the table
      // this mode exists to replace.
      const calls = logSpy.mock.calls;
      logSpy.mockRestore();
      expect(calls).toHaveLength(1);
      expect(JSON.parse(calls[0][0])).toEqual({
        agents: [{ id: "gemini", name: "Gemini CLI", runtimes: ["npx"] }],
      });
    });

    it("marks agents installing without a checksum with unverified: true in JSON output and omits the field otherwise", async () => {
      const fullRegistry = {
        version: "1.0.0",
        agents: [
          {
            id: "crow-cli",
            name: "crow-cli",
            version: "1.0.0",
            description: "Binary agent without checksum",
            distribution: {
              binary: {
                "darwin-aarch64": {
                  archive: "https://example.com/crow.tar.gz",
                  cmd: "./crow",
                },
              },
            },
          },
          {
            id: "opencode",
            name: "OpenCode",
            version: "1.0.0",
            description: "Binary agent with checksum",
            distribution: {
              binary: {
                "darwin-aarch64": {
                  archive: "https://example.com/opencode.tar.gz",
                  sha256: "a".repeat(64),
                  cmd: "./opencode",
                },
              },
            },
          },
          {
            id: "gemini",
            name: "Gemini CLI",
            version: "0.58.0",
            description: "npx agent",
            distribution: { npx: { package: "@google/gemini-cli" } },
          },
          {
            id: "fast-agent",
            name: "fast-agent",
            version: "1.0.0",
            description: "uvx agent",
            distribution: { uvx: { package: "fast-agent" } },
          },
          {
            id: "hybrid",
            name: "Hybrid",
            version: "1.0.0",
            description: "npx and binary agent without checksum",
            distribution: {
              npx: { package: "hybrid-cli" },
              binary: {
                "darwin-aarch64": {
                  archive: "https://example.com/hybrid.tar.gz",
                  cmd: "./hybrid",
                },
              },
            },
          },
          {
            id: "linux-only",
            name: "Linux Only",
            version: "1.0.0",
            description: "no build for darwin",
            distribution: {
              binary: {
                "linux-x86_64": {
                  archive: "https://example.com/linux.tar.gz",
                  cmd: "./linux",
                },
              },
            },
          },
        ],
      };

      const logSpy = vi.spyOn(console, "log").mockImplementation(() => {});
      const fetchImpl = vi.fn().mockResolvedValue({ ok: true, json: async () => fullRegistry });

      await runListAgents(undefined, fetchImpl as any, true, "darwin-aarch64");

      const calls = logSpy.mock.calls;
      logSpy.mockRestore();
      expect(calls).toHaveLength(1);
      const parsed = JSON.parse(calls[0][0]);
      expect(parsed).toEqual({
        agents: [
          { id: "crow-cli", name: "crow-cli", runtimes: ["binary"], unverified: true },
          { id: "opencode", name: "OpenCode", runtimes: ["binary"] },
          { id: "gemini", name: "Gemini CLI", runtimes: ["npx"] },
          { id: "fast-agent", name: "fast-agent", runtimes: ["uvx"] },
          { id: "hybrid", name: "Hybrid", runtimes: ["npx", "binary"] },
          { id: "linux-only", name: "Linux Only", runtimes: [] },
        ],
      });

      expect(parsed.agents[0]).toHaveProperty("unverified", true);
      expect(parsed.agents[1]).not.toHaveProperty("unverified");
      expect(parsed.agents[2]).not.toHaveProperty("unverified");
      expect(parsed.agents[3]).not.toHaveProperty("unverified");
      expect(parsed.agents[4]).not.toHaveProperty("unverified");
      expect(parsed.agents[5]).not.toHaveProperty("unverified");
    });
  });

  describe("resolveAgentCommand", () => {
    const options = (overrides: Record<string, any> = {}) => ({
      permissionTimeoutMs: 30 * 60_000,
      command: "run" as const,
      allowUnverifiedAgent: false,
      json: false,
      verbose: false,
      rest: [],
      ...overrides,
    });

    it("should use the command given after -- when no registry id was named", async () => {
      const fetchImpl = vi.fn();

      const resolved = await resolveAgentCommand(options(), ["gemini", "--acp"], fetchImpl as any);

      expect(resolved).toEqual({ command: ["gemini", "--acp"] });
      expect(fetchImpl).not.toHaveBeenCalled();
    });

    it("should resolve a registry id into the command that runs it", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const fetchImpl = vi.fn().mockResolvedValue({
        ok: true,
        json: async () => ({
          version: "1.0.0",
          agents: [
            {
              id: "gemini",
              name: "Gemini CLI",
              version: "0.58.0",
              description: "Google's CLI",
              distribution: {
                npx: { package: "@google/gemini-cli@0.58.0", args: ["--acp"], env: { K: "v" } },
              },
            },
          ],
        }),
      });

      const npxBin = vi.fn().mockResolvedValue(undefined);
      const resolved = await resolveAgentCommand(
        options({ agentId: "gemini" }),
        [],
        fetchImpl as any,
        undefined,
        npxBin,
      );
      errorSpy.mockRestore();

      expect(npxBin).toHaveBeenCalledWith("@google/gemini-cli@0.58.0", "-y");
      expect(resolved.command[0]).toMatch(/^npx/);
      expect(resolved.command.slice(1)).toEqual(["-y", "@google/gemini-cli@0.58.0", "--acp"]);
      expect(resolved.env).toEqual({ K: "v" });
    });

    it("should install nothing for a JSON model list, which is a check", async () => {
      const fetchImpl = vi.fn().mockResolvedValue({
        ok: true,
        json: async () => ({
          version: "1.0.0",
          agents: [
            {
              id: "gemini",
              name: "Gemini CLI",
              version: "0.58.0",
              description: "Google's CLI",
              distribution: { npx: { package: "@google/gemini-cli@0.58.0" } },
            },
          ],
        }),
      });
      const npxCached = vi.fn().mockResolvedValue(true);
      const npxBin = vi.fn().mockResolvedValue(undefined);

      const check = await resolveAgentCommand(
        options({ agentId: "gemini", command: "list-models", json: true }),
        [],
        fetchImpl as any,
        npxCached,
        npxBin,
      );
      expect(npxBin).toHaveBeenCalledWith("@google/gemini-cli@0.58.0", "--no");
      const listing = await resolveAgentCommand(
        options({ agentId: "gemini", command: "list-models" }),
        [],
        fetchImpl as any,
        npxCached,
        async () => undefined,
      );

      expect(check.command.slice(1)).toEqual(["--no", "@google/gemini-cli@0.58.0"]);
      expect(listing.command.slice(1)).toEqual(["-y", "@google/gemini-cli@0.58.0"]);
      expect(npxCached).toHaveBeenCalledTimes(1);
    });

    it("should surface a registry id that does not exist", async () => {
      const fetchImpl = vi.fn().mockResolvedValue({
        ok: true,
        json: async () => ({ version: "1.0.0", agents: [] }),
      });

      await expect(
        resolveAgentCommand(options({ agentId: "nope" }), [], fetchImpl as any),
      ).rejects.toThrow(/No agent "nope" in the ACP registry/);
    });
  });

  describe("loadWorkspace", () => {
    let errorSpy: any;

    beforeEach(() => {
      errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    });

    afterEach(() => {
      errorSpy.mockRestore();
    });

    /** A directory with no .mcp.json in it or in the three above it. */
    function emptyWorkspaceDir(): string {
      const root = mkdtempSync(join(tmpdir(), "acp-gw-noworkspace-"));
      const dir = join(root, "a", "b", "c", "d");
      mkdirSync(dir, { recursive: true });
      return dir;
    }

    function writeMcpJson(dir: string, name = ".mcp.json"): string {
      const file = join(dir, name);
      writeFileSync(
        file,
        JSON.stringify({ mcpServers: { "agentrq-ws": { type: "http", url: "http://localhost:1/mcp" } } }),
      );
      return file;
    }

    it("should name the commands that only deal with the agent itself", () => {
      expect([...WORKSPACE_OPTIONAL_COMMANDS].sort()).toEqual(
        ["agent-info", "list-auth-methods", "list-models", "login", "logout"],
      );
    });

    it.each(["list-models", "agent-info", "list-auth-methods", "login", "logout"] as const)(
      "should let --%s run without a .mcp.json",
      (command) => {
        const workspace = loadWorkspace(command, undefined, emptyWorkspaceDir());

        expect(workspace).toEqual({ configs: [], agentrqConfig: { name: "none", type: "http", env: {} } });
      },
    );

    it("should not read a .mcp.json that is there, when the command does not need it", () => {
      const dir = emptyWorkspaceDir();
      // Broken on purpose: had it been read, this would throw.
      writeFileSync(join(dir, ".mcp.json"), "{ not json");

      expect(loadWorkspace("list-models", undefined, dir).agentrqConfig.name).toBe("none");
    });

    it("should not read a config named with --mcp-json for a one-shot command either", () => {
      expect(loadWorkspace("login", "/nowhere/servers.json", emptyWorkspaceDir()).agentrqConfig.name).toBe("none");
    });

    it("should still require a .mcp.json to run the bridge", () => {
      expect(() => loadWorkspace("run", undefined, emptyWorkspaceDir())).toThrow(
        "Could not find .mcp.json",
      );
    });

    it("should report a --mcp-json path that is wrong", () => {
      expect(() =>
        loadWorkspace("run", "/nowhere/servers.json", emptyWorkspaceDir()),
      ).toThrow();
    });

    it("should pick the AgentRQ server from the workspace it finds", () => {
      const dir = emptyWorkspaceDir();
      writeMcpJson(dir);

      const workspace = loadWorkspace("run", undefined, dir);
      expect(workspace.agentrqConfig.name).toBe("agentrq-ws");
      expect(workspace.configs.map((c) => c.name)).toEqual(["agentrq-ws"]);
    });

    it("should read a config named with --mcp-json", () => {
      const file = writeMcpJson(emptyWorkspaceDir(), "servers.json");

      expect(loadWorkspace("run", file, emptyWorkspaceDir()).agentrqConfig.url).toBe("http://localhost:1/mcp");
    });
  });

  describe("makeIsolatedDir", () => {
    afterEach(() => vi.unstubAllEnvs());

    it("should make it where only this person may, if there is such a folder", () => {
      const own = mkdtempSync(join(tmpdir(), "acp-gateway-own-"));
      vi.stubEnv("XDG_RUNTIME_DIR", own);
      const isolated = makeIsolatedDir();
      expect(isolated.dir.startsWith(join(own, "acp-gateway-list-models-"))).toBe(true);
      isolated.remove();
      rmSync(own, { recursive: true });
    });

    it("should make an empty directory and remove it again", () => {
      vi.stubEnv("XDG_RUNTIME_DIR", "");
      const isolated = makeIsolatedDir();

      expect(existsSync(isolated.dir)).toBe(true);
      expect(isolated.dir.startsWith(tmpdir())).toBe(true);
      isolated.remove();
      expect(existsSync(isolated.dir)).toBe(false);
      // Removing twice, or after something else did, is harmless.
      expect(() => isolated.remove()).not.toThrow();
    });
  });

  describe("trustIsolatedDir", () => {
    it.each([
      "cursor-agent",
      "/home/me/.cache/cursor/dist-package/cursor-agent",
      "C:\\agents\\dist-package\\cursor-agent.cmd",
      "cursor-agent.exe",
    ])("should have Cursor trust the directory, run as %s", (cmd) => {
      expect(trustIsolatedDir([cmd, "acp"])).toEqual([cmd, "--trust", "acp"]);
    });

    it("should find a program named by a relative path from the directory it is run in", () => {
      expect(trustIsolatedDir(["./my-agent", "./config"])).toEqual([path.resolve("./my-agent"), "./config"]);
    });

    it.each(["gemini", "npx", "/opt/cursor-agent/other", "my-cursor-agent"])(
      "should leave %s as it is",
      (cmd) => {
        expect(trustIsolatedDir([cmd, "acp"])).toEqual([cmd, "acp"]);
      },
    );
  });

  describe("runAgentCommand", () => {
    const agentrqConfig: any = { env: {} };
    let logSpy: any;
    let errorSpy: any;

    function mockConnection(overrides: Record<string, any>, initResult: Record<string, any> = {}) {
      const connection: Record<string, any> = {
        initialize: vi.fn().mockResolvedValue({ protocolVersion: "0.1.0", ...initResult }),
        ...overrides,
      };
      vi.mocked(acp.ClientSideConnection).mockImplementationOnce(function () {
        return connection as any;
      } as any);
      return connection;
    }

    afterEach(() => vi.unstubAllEnvs());
    beforeEach(() => {
      spawnedAgents.length = 0;
      logSpy = vi.spyOn(console, "log").mockImplementation(() => {});
      errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    });

    it("should list the agent's login methods and shut the agent down again", async () => {
      mockConnection({}, {
        authMethods: [{ id: "agent-login", name: "Agent login" }],
        agentCapabilities: { auth: { logout: {} } },
      });

      await runAgentCommand("list-auth-methods", ["gemini", "--acp"], agentrqConfig.env);

      const printed = logSpy.mock.calls.flat().join("\n");
      expect(printed).toContain("Agent login (agent-login)");
      expect(printed).toContain("--logout");
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("shows what an agent that died in the middle of a command said last", async () => {
      const closed = new AbortController();
      const newSession = vi.fn().mockImplementation(async () => {
        const child = spawnedAgents[0];
        closed.abort();
        setTimeout(() => {
          child.stderr.write("no licence\n");
          setImmediate(() => child.emit("close", 7, null));
        }, 5);
        throw new Error("ACP connection closed");
      });
      mockConnection({ newSession, signal: closed.signal });

      await expect(runAgentCommand("list-models", ["gemini"], {})).rejects.toThrow("ACP connection closed");
      expect(errorSpy).toHaveBeenCalledWith("[acp] The agent's last output:\nno licence");
    });

    it("does not blame a living agent's logging for a command that failed", async () => {
      const newSession = vi.fn().mockImplementation(async () => {
        spawnedAgents[0].stderr.write("just logging\n");
        await new Promise((r) => setImmediate(r));
        throw new Error("no such model");
      });
      mockConnection({ newSession, signal: new AbortController().signal });

      await expect(runAgentCommand("list-models", ["gemini"], {})).rejects.toThrow("no such model");
      expect(errorSpy.mock.calls.flat().join("\n")).not.toContain("just logging");
    });

    it("should run --list-models in an empty directory of its own, and remove it after", async () => {
      vi.stubEnv("XDG_RUNTIME_DIR", "");
      // Run from the workspace's own directory, the agent would find the
      // workspace's .mcp.json there and connect to it as though it were the
      // workspace's agent.
      const { spawn } = await import("node:child_process");
      const newSession = vi.fn().mockResolvedValue({ sessionId: "m-sess", configOptions: [] });
      mockConnection({ newSession });

      await runAgentCommand("list-models", ["gemini", "--acp"], agentrqConfig.env);

      const sessionCwd = newSession.mock.calls[0][0].cwd;
      expect(sessionCwd).not.toBe(process.cwd());
      expect(sessionCwd.startsWith(tmpdir())).toBe(true);
      expect(newSession.mock.calls[0][0].mcpServers).toEqual([]);
      expect(vi.mocked(spawn)).toHaveBeenLastCalledWith(
        "gemini",
        ["--acp"],
        expect.objectContaining({ cwd: sessionCwd }),
      );
      expect(existsSync(sessionCwd)).toBe(false);
    });

    it("should trust only the --list-models directory in Cursor, never the workspace's", async () => {
      const { spawn } = await import("node:child_process");
      mockConnection({
        newSession: vi.fn().mockResolvedValue({ sessionId: "m-sess", configOptions: [] }),
      });
      await runAgentCommand("list-models", ["cursor-agent", "acp"], agentrqConfig.env, undefined, true);
      expect(vi.mocked(spawn).mock.calls.at(-1)![1]).toEqual(["--trust", "acp"]);
      // What it reports is the command it was given.
      expect(JSON.parse(logSpy.mock.calls.at(-1)![0]).agent).toBe("cursor-agent acp");

      mockConnection({});
      await runAgentCommand("agent-info", ["cursor-agent", "acp"], agentrqConfig.env);
      expect(vi.mocked(spawn).mock.calls.at(-1)![1]).toEqual(["acp"]);
    });

    it("should remove the --list-models directory when the agent fails to start", async () => {
      vi.stubEnv("XDG_RUNTIME_DIR", "");
      const { spawn } = await import("node:child_process");
      mockConnection({ initialize: vi.fn().mockRejectedValue(new Error("boom")) });

      await expect(
        runAgentCommand("list-models", ["gemini", "--acp"], agentrqConfig.env),
      ).rejects.toThrow();

      const cwd = (vi.mocked(spawn).mock.calls.at(-1)![2] as any).cwd;
      expect(cwd.startsWith(tmpdir())).toBe(true);
      expect(existsSync(cwd)).toBe(false);
    });

    it("should leave the other commands running where the gateway runs", async () => {
      const { spawn } = await import("node:child_process");
      mockConnection({});

      await runAgentCommand("agent-info", ["gemini", "--acp"], agentrqConfig.env);

      expect(vi.mocked(spawn).mock.calls.at(-1)![2]).not.toHaveProperty("cwd");
    });

    it("should list models from configOptions and cleanly close session", async () => {
      mockConnection({
        newSession: vi.fn().mockResolvedValue({
          sessionId: "m-sess",
          configOptions: [
            {
              id: "model",
              name: "Model",
              type: "select",
              currentValue: "claude-3-7-sonnet",
              options: [
                { value: "claude-3-7-sonnet", name: "Claude 3.7 Sonnet" },
                { value: "claude-3-5-haiku", name: "Claude 3.5 Haiku" },
              ],
            },
          ],
        }),
      });

      await runAgentCommand("list-models", ["gemini", "--acp"], agentrqConfig.env);

      const printed = logSpy.mock.calls.flat().join("\n");
      expect(printed).toContain("Models supported by \"gemini --acp\":");
      expect(printed).toContain("claude-3-7-sonnet");
      expect(printed).toContain("Claude 3.7 Sonnet");
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("should list models with no workspace behind it", async () => {
      mockConnection({
        newSession: vi.fn().mockResolvedValue({
          sessionId: "m-sess",
          configOptions: [
            {
              id: "model",
              name: "Model",
              type: "select",
              currentValue: "gemini-pro",
              options: [{ value: "gemini-pro", name: "Gemini Pro" }],
            },
          ],
        }),
      });

      await runAgentCommand(
        "list-models",
        ["gemini", "--acp"],
        {},
      );

      expect(logSpy.mock.calls.flat().join("\n")).toContain("gemini-pro");
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("should print models as a single JSON line when asked for JSON", async () => {
      mockConnection({
        newSession: vi.fn().mockResolvedValue({
          sessionId: "m-sess",
          configOptions: [
            {
              id: "model",
              name: "Model",
              type: "select",
              currentValue: "claude-3-7-sonnet",
              options: [
                {
                  value: "claude-3-7-sonnet",
                  name: "Claude 3.7 Sonnet",
                  description: "Balanced",
                },
                { value: "claude-3-5-haiku", name: "Claude 3.5 Haiku" },
              ],
            },
          ],
        }),
      });

      await runAgentCommand(
        "list-models",
        ["gemini", "--acp"],
        agentrqConfig.env,
        undefined,
        true,
      );

      // The most recent call, not the only one: logSpy is shared across this
      // describe's tests (recreated on the same already-mocked console.log,
      // which vitest hands back rather than a fresh spy each time), so
      // earlier tests' output is still in its history. Nothing this call logs
      // after its own JSON line, so the last entry is always this test's.
      const lastLog = logSpy.mock.calls.at(-1)?.[0];
      expect(JSON.parse(lastLog)).toEqual({
        agent: "gemini --acp",
        models: [
          {
            id: "claude-3-7-sonnet",
            name: "Claude 3.7 Sonnet",
            description: "Balanced",
            current: true,
          },
          { id: "claude-3-5-haiku", name: "Claude 3.5 Haiku", description: "", current: false },
        ],
      });
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("should report an empty JSON model list rather than the free-text fallback", async () => {
      mockConnection({
        newSession: vi.fn().mockResolvedValue({ sessionId: "m-sess", configOptions: [] }),
      });

      await runAgentCommand(
        "list-models",
        ["gemini", "--acp"],
        agentrqConfig.env,
        undefined,
        true,
      );

      const lastLog = logSpy.mock.calls.at(-1)?.[0];
      expect(JSON.parse(lastLog)).toEqual({ agent: "gemini --acp", models: [] });
    });

    // Cursor's three modes, as its session/new reports them.
    const cursorModes = {
      currentModeId: "agent",
      availableModes: [
        { id: "agent", name: "Agent", description: "Full tool access" },
        { id: "plan", name: "Plan" },
        { id: "ask", name: "Ask", description: "Read-only Q&A" },
      ],
    };

    it("should list every session mode the agent reports, and the current one, in the JSON", async () => {
      mockConnection({
        newSession: vi.fn().mockResolvedValue({ sessionId: "m-sess", configOptions: [], modes: cursorModes }),
      });

      await runAgentCommand("list-models", ["cursor", "acp"], agentrqConfig.env, undefined, true);

      expect(JSON.parse(logSpy.mock.calls.at(-1)?.[0])).toEqual({
        agent: "cursor acp",
        models: [],
        modes: [
          { id: "agent", name: "Agent", description: "Full tool access" },
          { id: "plan", name: "Plan" },
          { id: "ask", name: "Ask", description: "Read-only Q&A" },
        ],
        currentMode: "agent",
      });
    });

    it("should keep the modes in the JSON when the models cannot be read", async () => {
      const errSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      mockConnection({
        newSession: vi.fn().mockResolvedValue({ sessionId: "m-sess", configOptions: [null], modes: cursorModes }),
      });

      await runAgentCommand("list-models", ["cursor", "acp"], agentrqConfig.env, undefined, true);

      expect(JSON.parse(logSpy.mock.calls.at(-1)?.[0])).toMatchObject({
        models: [],
        currentMode: "agent",
        modes: [{ id: "agent" }, { id: "plan" }, { id: "ask" }],
      });
      errSpy.mockRestore();
    });

    it("should print the modes after the models for a person", async () => {
      mockConnection({
        newSession: vi.fn().mockResolvedValue({ sessionId: "m-sess", configOptions: [], modes: cursorModes }),
      });

      await runAgentCommand("list-models", ["cursor", "acp"], agentrqConfig.env);

      expect(logSpy.mock.calls.at(-1)?.[0]).toBe(
        "\nModes:\n\n  * agent (current) — Full tool access\n    plan\n    ask — Read-only Q&A",
      );
    });

    it("should report an agent that wants a sign-in, without starting a login, when asked for JSON", async () => {
      const connection = mockConnection(
        {
          newSession: vi.fn().mockRejectedValue(
            Object.assign(new Error("Authentication required"), { code: AUTH_REQUIRED_CODE }),
          ),
          authenticate: vi.fn(),
        },
        { authMethods: [{ id: "agent-login", name: "Agent login" }] },
      );

      await runAgentCommand("list-models", ["gemini", "--acp"], agentrqConfig.env, undefined, true);

      expect(JSON.parse(logSpy.mock.calls.at(-1)?.[0])).toEqual({
        agent: "gemini --acp",
        models: [],
        signInRequired: true,
      });
      expect(connection.authenticate).not.toHaveBeenCalled();
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("should fail a JSON model list for any other refusal", async () => {
      mockConnection({ newSession: vi.fn().mockRejectedValue(new Error("boom")) });

      await expect(
        runAgentCommand("list-models", ["gemini", "--acp"], agentrqConfig.env, undefined, true),
      ).rejects.toThrow("boom");
    });

    it("should list models from unstable_listProviders fallback", async () => {
      mockConnection({
        newSession: vi.fn().mockResolvedValue({ sessionId: "m-sess", configOptions: [] }),
        unstable_listProviders: vi.fn().mockResolvedValue({
          providers: [
            {
              providerId: "anthropic",
              supported: ["claude-sonnet"],
            },
          ],
        }),
      }, {
        agentCapabilities: { providers: true },
      });

      await runAgentCommand("list-models", ["gemini", "--acp"], agentrqConfig.env);

      const printed = logSpy.mock.calls.flat().join("\n");
      expect(printed).toContain("Configurable providers for \"gemini --acp\":");
      expect(printed).toContain("claude-sonnet");
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("should report when agent advertises no models", async () => {
      mockConnection({
        newSession: vi.fn().mockResolvedValue({ sessionId: "m-sess", configOptions: [] }),
      });

      await runAgentCommand("list-models", ["gemini", "--acp"], agentrqConfig.env);

      const printed = logSpy.mock.calls.flat().join("\n");
      expect(printed).toContain("No configurable models advertised by \"gemini --acp\".");
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("should print what the agent says it supports", async () => {
      mockConnection({}, {
        protocolVersion: 1,
        agentCapabilities: {
          loadSession: true,
          sessionCapabilities: { resume: {} },
          mcpCapabilities: { http: true },
        },
      });

      await runAgentCommand("agent-info", ["gemini", "--acp"], agentrqConfig.env);

      const printed = String(logSpy.mock.calls.at(-1)[0]);
      expect(printed).toContain("gemini --acp");
      expect(printed).toContain("ACP protocol version 1");
      expect(printed).toContain("session/resume  yes");
      expect(printed).toContain("session/close   no");
      expect(printed).toContain("http  yes");
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("should print the login methods as JSON with --json, offering terminal logins too", async () => {
      const connection = mockConnection({}, {
        authMethods: [
          { id: "agent-login", name: "Agent login" },
          { id: "cli", name: "CLI", type: "terminal", args: ["login"] },
          { id: "key", name: "Key", type: "env_var", vars: [{ name: "MY_KEY" }] },
        ],
        agentCapabilities: { auth: { logout: {} } },
      });

      await runAgentCommand("list-auth-methods", ["gemini", "--acp"], agentrqConfig.env, undefined, true);

      expect(JSON.parse(String(logSpy.mock.calls.at(-1)[0]))).toEqual({
        agent: "gemini --acp",
        authMethods: [
          { id: "agent-login", name: "Agent login", description: "", type: "agent" },
          { id: "cli", name: "CLI", description: "", type: "terminal" },
          {
            id: "key",
            name: "Key",
            description: "",
            type: "env_var",
            vars: [{ name: "MY_KEY", secret: true, optional: false }],
          },
        ],
        logout: true,
      });
      // Its reader runs a terminal login in a terminal of its own, so the
      // agent is told one can be run even though this process has none.
      expect(connection.initialize.mock.calls[0][0].clientCapabilities.auth).toEqual({ terminal: true });
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("should print an empty JSON list for an agent that needs no login", async () => {
      mockConnection({});

      await runAgentCommand("list-auth-methods", ["gemini", "--acp"], agentrqConfig.env, undefined, true);

      expect(JSON.parse(String(logSpy.mock.calls.at(-1)[0]))).toEqual({
        agent: "gemini --acp",
        authMethods: [],
        logout: false,
      });
    });

    it("should report agents that advertise no login", async () => {
      mockConnection({});

      await runAgentCommand("list-auth-methods", ["gemini", "--acp"], agentrqConfig.env);

      expect(logSpy.mock.calls.flat().join("\n")).toContain("no authentication methods");
    });

    it("should log out", async () => {
      const connection = mockConnection({ logout: vi.fn().mockResolvedValue({}) }, {
        agentCapabilities: { auth: { logout: {} } },
      });

      await runAgentCommand("logout", ["gemini", "--acp"], agentrqConfig.env);

      expect(connection.logout).toHaveBeenCalledWith({});
    });

    it("should log in with the method the user named", async () => {
      const connection = mockConnection({ authenticate: vi.fn().mockResolvedValue({}) }, {
        authMethods: [
          { id: "agent-login", name: "Agent login" },
          { id: "oauth", name: "OAuth" },
        ],
      });

      await runAgentCommand("login", ["gemini", "--acp"], agentrqConfig.env, "oauth");

      expect(connection.authenticate).toHaveBeenCalledWith({ methodId: "oauth" });
    });

    it("should check the login with a fresh agent, handing it the method used", async () => {
      mockConnection({ authenticate: vi.fn().mockResolvedValue({}) }, {
        authMethods: [{ id: "agent-login", name: "Agent login" }],
      });
      const verify = vi.fn().mockResolvedValue(undefined);

      await runAgentCommand("login", ["gemini", "--acp"], agentrqConfig.env, undefined, false, verify);

      expect(verify).toHaveBeenCalledWith(["gemini", "--acp"], agentrqConfig.env, expect.objectContaining({ id: "agent-login" }), expect.any(Boolean));
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });

    it("should still shut the agent down when the login fails", async () => {
      mockConnection({ authenticate: vi.fn() }, {
        authMethods: [{ id: "agent-login", name: "Agent login" }],
      });

      await expect(
        runAgentCommand("login", ["gemini", "--acp"], agentrqConfig.env, "missing"),
      ).rejects.toThrow(/Unknown authentication method/);
      expect(spawnedAgents[0].kill).toHaveBeenCalled();
    });
  });

  describe("nativeOptionsFor", () => {
    const ws = (agentrqConfig: McpServerConfig) => ({ configs: [agentrqConfig], agentrqConfig });
    const agentrq: McpServerConfig = {
      name: "agentrq",
      type: "http",
      url: "https://mcp.agentrq.com/mcp/workspace?token=t",
      env: { A: "1" },
    };

    it("derives the endpoint and passes every option through as a header value", () => {
      const options = parseGatewayArgs([
        "--acp-version", "1", "--agent", "codex-acp", "--model", "m", "--effort", "high", "--mode", "plan",
        "--permission-timeout", "5", "--auth-method", "chatgpt",
      ]);
      expect(nativeOptionsFor(options, ["npx", "codex-acp"], ws(agentrq), "/work")).toEqual({
        acpCmdArgs: ["npx", "codex-acp"],
        env: { A: "1" },
        endpoint: "wss://mcp.agentrq.com/api/acp/v1",
        token: "t",
        agentId: "codex-acp",
        modelId: "m",
        effort: "high",
        modeId: "plan",
        permissionTimeoutMinutes: 5,
        authMethodId: "chatgpt",
        cwd: "/work",
        mcpServers: [agentrq],
        inForeground: expect.any(Function),
      });
    });

    it("parses --effort and warns when missing a value", () => {
      const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const optsWithVal = parseGatewayArgs(["--effort", "medium"]);
      expect(optsWithVal.effort).toBe("medium");

      const optsNoVal = parseGatewayArgs(["--effort", "--verbose"]);
      expect(optsNoVal.effort).toBeUndefined();
      expect(consoleSpy).toHaveBeenCalledWith(
        "[acp] Warning: --effort provided without a level; ignoring.",
      );
      consoleSpy.mockRestore();
    });

    it("parses --mode and warns when missing a value", () => {
      const consoleSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      expect(parseGatewayArgs(["--mode", "plan"]).modeId).toBe("plan");

      expect(parseGatewayArgs(["--mode", "--verbose"]).modeId).toBeUndefined();
      expect(consoleSpy).toHaveBeenCalledWith(
        "[acp] Warning: --mode provided without a mode id; ignoring.",
      );
      consoleSpy.mockRestore();
    });

    it("names a command-line agent by its basename and honours --acp-url", () => {
      const options = parseGatewayArgs(["--acp-url", "ws://other/x"]);
      const native = nativeOptionsFor(options, ["/opt/bin/gemini", "--acp"], ws(agentrq));
      expect(native).toMatchObject({ agentId: "gemini", endpoint: "ws://other/x", cwd: process.cwd() });
    });

    it("needs the workspace token", () => {
      const options = parseGatewayArgs(["--acp-version", "1"]);
      expect(nativeOptionsFor(options, ["a"], ws({ ...agentrq, url: "https://h/" }))).toBe(
        "acp-gateway needs the workspace token from .mcp.json",
      );
    });

    it("needs no URL in .mcp.json when --acp-url names the endpoint", () => {
      const options = parseGatewayArgs(["--acp-url", "wss://x/acp"]);
      expect(
        nativeOptionsFor(options, ["a"], ws({ name: "x", type: "http", headers: { Authorization: "Bearer t" } })),
      ).toMatchObject({ endpoint: "wss://x/acp", token: "t" });
    });

    it("needs a URL, from .mcp.json or --acp-url", () => {
      const options = parseGatewayArgs(["--acp-version", "1"]);
      expect(
        nativeOptionsFor(options, ["a"], ws({ name: "x", type: "http", headers: { Authorization: "Bearer t" } })),
      ).toMatch(/needs the AgentRQ URL/);
    });

    it("explains a URL it cannot read", () => {
      const options = parseGatewayArgs(["--acp-version", "1"]);
      expect(
        nativeOptionsFor(options, ["a"], ws({ name: "x", type: "http", url: "not a url", headers: { Authorization: "Bearer t" } })),
      ).toMatch(/cannot work out the AgentRQ endpoint from "not a url"; pass --acp-url/);

      for (const url of ["//me:pw@w.example/mcp?token=secret", 5 as unknown as string]) {
        const said = nativeOptionsFor(options, ["a"], ws({ name: "x", type: "http", url, headers: { Authorization: "Bearer t" } }));
        expect(said).toMatch(/endpoint from "(an address that cannot be used|5)"; pass --acp-url/);
      }

      const badOverride = parseGatewayArgs(["--acp-url", "not a url"]);
      expect(
        nativeOptionsFor(badOverride, ["a"], ws(agentrq)),
      ).toMatch(/cannot work out the AgentRQ endpoint from "not a url"; pass --acp-url/);
    });

    it("starts native mode with those options", async () => {
      const run = vi.fn(async () => {});
      const exit = vi.fn();
      await startNativeMode(parseGatewayArgs(["--acp-version", "1"]), ["a"], ws(agentrq), run, exit);
      expect(run).toHaveBeenCalledWith(expect.objectContaining({ endpoint: "wss://mcp.agentrq.com/api/acp/v1", token: "t" }));
      expect(exit).not.toHaveBeenCalled();
    });

    it("says why native mode cannot start and exits 1", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const run = vi.fn(async () => {});
      const exit = vi.fn();
      await startNativeMode(parseGatewayArgs(["--acp-version", "1"]), ["a"], ws({ name: "x", type: "http", url: "https://h/" }), run, exit);
      expect(errorSpy).toHaveBeenCalledWith("[acp-gateway] acp-gateway needs the workspace token from .mcp.json");
      expect(exit).toHaveBeenCalledWith(1);
      expect(run).not.toHaveBeenCalled();
      errorSpy.mockRestore();
    });

    it("logs the agent in at this terminal only when there is one", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const options = parseGatewayArgs(["--auth-method", "oauth"]);
      expect((nativeOptionsFor(options, ["gemini"], ws(agentrq), "/w", false) as any).login).toBeUndefined();

      const native = nativeOptionsFor(options, [process.execPath, "agent.js"], ws(agentrq), "/w", true) as any;
      // The mocked agent offers no login methods and accepts a session as it is.
      await expect(native.login()).resolves.toBeUndefined();
      expect(errorSpy.mock.calls.flat().join("\n")).toContain("advertises no login methods");
      expect(errorSpy.mock.calls.flat().join("\n")).toContain("the agent accepts a session");
      errorSpy.mockRestore();
    });

    it("tells workspaces on the one static URL apart by their token alone", () => {
      const options = parseGatewayArgs([]);
      const url = "https://mcp.agentrq.com/mcp/workspace";
      const a = nativeOptionsFor(options, [], ws({ name: "agentrq", type: "http", url: `${url}?token=a` }));
      const b = nativeOptionsFor(options, [], ws({ name: "agentrq", type: "http", url, headers: { Authorization: "Bearer b" } }));
      expect(a).toMatchObject({ endpoint: "wss://mcp.agentrq.com/api/acp/v1", token: "a" });
      expect(b).toMatchObject({ endpoint: "wss://mcp.agentrq.com/api/acp/v1", token: "b" });
    });

    it("always connects to the ACP v1 endpoint", () => {
      const options = parseGatewayArgs([]);
      expect(nativeOptionsFor(options, [], ws(agentrq))).toMatchObject({
        endpoint: "wss://mcp.agentrq.com/api/acp/v1",
        agentId: "",
      });
    });
  });

  describe("runGateway", () => {
    let errorSpy: any;

    beforeEach(() => {
      errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    });

    afterEach(() => {
      errorSpy.mockRestore();
    });

    /** A workspace directory whose .mcp.json names an AgentRQ server. */
    function workspaceDir(): string {
      const dir = join(mkdtempSync(join(tmpdir(), "acp-gw-run-")), "a", "b", "c", "d");
      mkdirSync(dir, { recursive: true });
      writeFileSync(
        join(dir, ".mcp.json"),
        JSON.stringify({
          mcpServers: { agentrq: { type: "http", url: "https://mcp.agentrq.com/mcp/workspace?token=t", env: { A: "1" } } },
        }),
      );
      return dir;
    }

    function deps(over: Record<string, any> = {}) {
      return {
        resolve: vi.fn(async () => ({ command: [process.execPath, "agent.js"] })),
        agentCommand: vi.fn(async () => {}),
        bridge: vi.fn(async () => {}),
        exit: vi.fn(),
        startDir: workspaceDir(),
        ...over,
      };
    }

    it("bridges the agent to the workspace's ACP endpoint for run", async () => {
      const d = deps();
      const options = parseGatewayArgs([]);

      await runGateway(options, ["agent"], d);

      expect(d.resolve).toHaveBeenCalledWith(options, ["agent"]);
      expect(d.bridge).toHaveBeenCalledWith(
        options,
        [process.execPath, "agent.js"],
        {
          agentrqConfig: expect.objectContaining({ name: "agentrq", env: { A: "1" } }),
          configs: [expect.objectContaining({ name: "agentrq" })],
        },
      );
      expect(d.agentCommand).not.toHaveBeenCalled();
      expect(d.exit).not.toHaveBeenCalled();
    });

    it("adds the registry entry's env to the agent's", async () => {
      const d = deps({
        resolve: vi.fn(async () => ({ command: [process.execPath], env: { B: "2" } })),
      });

      await runGateway(parseGatewayArgs(["--agent", "x"]), [], d);

      expect((d.bridge.mock.calls[0] as any[])[2].agentrqConfig.env).toEqual({ A: "1", B: "2" });
    });

    it("runs a one-shot command without a workspace and exits 0", async () => {
      const d = deps({ startDir: tmpdir() });

      await runGateway(parseGatewayArgs(["--login", "oauth", "--json"]), ["agent"], d);

      expect(d.agentCommand).toHaveBeenCalledWith(
        "login",
        [process.execPath, "agent.js"],
        {},
        "oauth",
        true,
      );
      expect(d.bridge).not.toHaveBeenCalled();
      expect(d.exit).toHaveBeenCalledWith(0);
    });

    it("reports a failing one-shot command cleanly and exits 1", async () => {
      const d = deps({
        startDir: tmpdir(),
        agentCommand: vi.fn(async () => {
          throw new Error("No usable authentication method");
        }),
      });

      await runGateway(parseGatewayArgs(["--login"]), ["agent"], d);

      expect(errorSpy).toHaveBeenCalledWith("[acp-gateway] No usable authentication method");
      expect(d.exit).toHaveBeenCalledWith(1);
    });

    it("says why it cannot run, without a stack trace, and exits 1", async () => {
      const root = mkdtempSync(join(tmpdir(), "acp-gw-noworkspace-"));
      const dir = join(root, "a", "b", "c", "d");
      mkdirSync(dir, { recursive: true });
      const d = deps({ startDir: dir });

      await runGateway(parseGatewayArgs([]), ["agent"], d);

      expect(errorSpy.mock.calls[0][0]).toMatch(/^\[acp-gateway\] Could not find \.mcp\.json/);
      expect(d.exit).toHaveBeenCalledWith(1);
      expect(d.bridge).not.toHaveBeenCalled();
    });

    it("refuses an agent command that is not installed", async () => {
      const d = deps({
        resolve: vi.fn(async () => ({ command: ["definitely-not-an-agent-xyz"] })),
      });

      await runGateway(parseGatewayArgs([]), ["definitely-not-an-agent-xyz"], d);

      expect(errorSpy).toHaveBeenCalledWith(
        expect.stringContaining('Agent command "definitely-not-an-agent-xyz" was not found'),
      );
      expect(d.exit).toHaveBeenCalledWith(1);
    });

    it("answers an agent not installed here as JSON, and exits 0", async () => {
      const logSpy = vi.spyOn(console, "log").mockImplementation(() => {});
      const d = deps({
        startDir: tmpdir(),
        resolve: vi.fn(async () => Promise.reject(new AgentNotInstalled("antigravity-acp"))),
      });

      await runGateway(parseGatewayArgs(["--list-models", "--agent", "antigravity-acp", "--json"]), [], d);

      expect(JSON.parse(logSpy.mock.calls.at(-1)?.[0])).toEqual({
        agent: "antigravity-acp",
        models: [],
        installed: false,
      });
      expect(d.exit).toHaveBeenCalledWith(0);
      expect(d.agentCommand).not.toHaveBeenCalled();
      logSpy.mockRestore();
    });

    it("reports a failure that is not an Error as it is", async () => {
      const d = deps({ resolve: vi.fn(async () => Promise.reject("registry down")) });

      await runGateway(parseGatewayArgs([]), [], d);

      expect(errorSpy).toHaveBeenCalledWith("[acp-gateway] registry down");
      expect(d.exit).toHaveBeenCalledWith(1);
    });
  });

  describe("npxHolds", () => {
    function fakeSpawn(event: "exit" | "error", value?: number) {
      return vi.fn(() => {
        const child = new EventEmitter();
        queueMicrotask(() => child.emit(event, value));
        return child;
      }) as any;
    }

    it("asks npx to run nothing from the package, refusing to install it", async () => {
      const run = fakeSpawn("exit", 0);

      await expect(npxHolds("@google/gemini-cli@0.58.0", run)).resolves.toBe(true);
      expect(run.mock.calls[0][1]).toEqual(["--no", "-p", "@google/gemini-cli@0.58.0", "--", "node", "-e", ""]);
      expect(run.mock.calls[0][2]).toMatchObject({ stdio: "ignore", cwd: defaultCacheDir() });

      // Where it cannot have a folder of its own, it asks from here.
      vi.stubEnv("XDG_CACHE_HOME", "/dev/null/none");
      vi.stubEnv("LOCALAPPDATA", "/dev/null/none");
      await npxHolds("x@1", run);
      vi.unstubAllEnvs();
      expect(run.mock.calls[1][2].cwd).toBeUndefined();
    });

    it("takes a refusal, or no npx at all, as not held", async () => {
      await expect(npxHolds("x@1", fakeSpawn("exit", 1))).resolves.toBe(false);
      await expect(npxHolds("x@1", fakeSpawn("error"))).resolves.toBe(false);
    });
  });

  describe("npx packages whose command npm did not link", () => {
    const registry = (pkg: string, args: string[] = ["--acp"]) =>
      vi.fn().mockResolvedValue({
        ok: true,
        json: async () => ({
          version: "1.0.0",
          agents: [{ id: "cline", name: "Cline", version: "3.0.76", description: "", distribution: { npx: { package: pkg, args } } }],
        }),
      });
    const options = { permissionTimeoutMs: 1, command: "run" as const, agentId: "cline", allowUnverifiedAgent: false, json: false, verbose: false, rest: [] };

    it("runs the package's own program, with the agent's arguments, when npx would not find it", async () => {
      const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      const resolved = await resolveAgentCommand(options as any, [], registry("cline@3.0.76") as any, undefined, async () => "/n/node_modules/cline/bin/cline.js");
      expect(resolved.command).toEqual([process.execPath, "/n/node_modules/cline/bin/cline.js", "--acp"]);
      expect(errorSpy.mock.calls.flat().join("\n")).toContain("without its command");
      errorSpy.mockRestore();
    });

    function npxPrinting(pathVar: string | undefined, event: "exit" | "error" = "exit") {
      return vi.fn(() => {
        const child: any = new EventEmitter();
        child.stdout = new EventEmitter();
        queueMicrotask(() => {
          if (pathVar !== undefined) child.stdout.emit("data", Buffer.from(pathVar));
          child.emit(event, 0);
        });
        return child;
      }) as any;
    }
    const nm = path.join("/c", "_npx", "abc", "node_modules");
    const binDir = path.join(nm, ".bin");
    const pathVar = [binDir, "/usr/bin"].join(path.delimiter);

    it("finds the declared program when the link is missing", async () => {
      const run = npxPrinting(pathVar);
      const program = path.join(nm, "cline", "bin", "cline");
      const exists = (p: string) => p === program;
      const read = () => JSON.stringify({ bin: { cline: "bin/cline" } });
      await expect(npxUnlinkedBin("cline@3.0.76", "-y", run, exists, read)).resolves.toBe(program);
      await expect(npxUnlinkedBin("cline@3.0.76", "--no", run, exists, read)).resolves.toBe(program);
      expect(run.mock.calls.map(([, args, how]: any) => [args[0], how.cwd])).toEqual([["-y", undefined], ["--no", defaultCacheDir()]]);
      expect(run.mock.calls[0][1]).toEqual(expect.arrayContaining(["-y", "-p", "cline@3.0.76", "--", "node"]));
    });

    it("reads the package from disk by default", async () => {
      const fs = await import("node:fs");
      const os = await import("node:os");
      const root = fs.mkdtempSync(path.join(os.tmpdir(), "gw-npx-"));
      const modules = path.join(root, "_npx", "h", "node_modules");
      fs.mkdirSync(path.join(modules, ".bin"), { recursive: true });
      fs.mkdirSync(path.join(modules, "cline", "bin"), { recursive: true });
      fs.writeFileSync(path.join(modules, "cline", "package.json"), JSON.stringify({ bin: { cline: "bin/cline" } }));
      fs.writeFileSync(path.join(modules, "cline", "bin", "cline"), "#!/usr/bin/env node\n");
      try {
        await expect(npxUnlinkedBin("cline@3.0.76", "-y", npxPrinting(path.join(modules, ".bin")))).resolves.toBe(
          path.join(modules, "cline", "bin", "cline"),
        );
      } finally {
        fs.rmSync(root, { recursive: true, force: true });
      }
    });

    it("leaves a linked command alone", async () => {
      const exists = () => true;
      const read = () => JSON.stringify({ bin: "cli.js" });
      await expect(npxUnlinkedBin("@scope/tool@1.0.0", "-y", npxPrinting(pathVar), exists, read)).resolves.toBeUndefined();
    });

    it("reads a scoped package's single command under its own name", async () => {
      const program = path.join(nm, "@scope", "tool", "dist", "x.js");
      const exists = (p: string) => p === program;
      const read = (p: string) => {
        expect(p).toBe(path.join(nm, "@scope", "tool", "package.json"));
        return JSON.stringify({ bin: { other: "dist/x.js" } });
      };
      await expect(npxUnlinkedBin("@scope/tool@1.0.0", "-y", npxPrinting(pathVar), exists, read)).resolves.toBe(program);
    });

    it("gives up when it cannot tell: no npx, no package.json, several commands, or no program", async () => {
      const none = () => false;
      await expect(npxUnlinkedBin("x@1", "-y", npxPrinting(undefined, "error"), none, () => "{}")).resolves.toBeUndefined();
      await expect(npxUnlinkedBin("x@1", "-y", npxPrinting(pathVar), none, () => { throw new Error("ENOENT"); })).resolves.toBeUndefined();
      await expect(npxUnlinkedBin("x@1", "-y", npxPrinting(pathVar), none, () => JSON.stringify({ bin: { a: "a", b: "b" } }))).resolves.toBeUndefined();
      await expect(npxUnlinkedBin("x@1", "-y", npxPrinting(pathVar), none, () => JSON.stringify({}))).resolves.toBeUndefined();
      await expect(npxUnlinkedBin("x@1", "-y", npxPrinting(pathVar), none, () => JSON.stringify({ bin: "cli.js" }))).resolves.toBeUndefined();
    });

    it("runs a Node program under this Node, and anything else as itself", () => {
      expect(launchFor("/p/cli.mjs", () => "")).toEqual([process.execPath, "/p/cli.mjs"]);
      expect(launchFor("/p/cline", () => "#!/usr/bin/env node\n")).toEqual([process.execPath, "/p/cline"]);
      expect(launchFor("/p/tool", () => "#!/bin/sh\n")).toEqual(["/p/tool"]);
      expect(launchFor("/p/gone", () => { throw new Error("ENOENT"); })).toEqual(["/p/gone"]);
    });

    it("names a package without its version", () => {
      expect(packageName("cline@3.0.76")).toBe("cline");
      expect(packageName("@github/copilot@1.0.123")).toBe("@github/copilot");
      expect(packageName("plain")).toBe("plain");
    });
  });

  describe("helpText", () => {
    it("should explain every option the parser accepts", () => {
      const text = helpText("9.9.9");

      // Every documented flag must be one parseGatewayArgs actually handles,
      // and every flag it handles must be documented.
      const documented = [...text.matchAll(/^\s{2}(--[a-z-]+|-h)/gm)].map((m) => m[1]);
      expect(new Set(documented)).toEqual(
        new Set([
          "--agent",
          "--list-agents",
          "--agent-info",
          "--allow-unverified-agent",
          "--registry-url",
          "--list-models",
          "--json",
          "--model",
          "--effort",
          "--mode",
          "--list-auth-methods",
          "--login",
          "--logout",
          "--auth-method",
          "--mcp-login",
          "--mcp-logout",
          "--permission-timeout",
          "--mcp-json",
          "--acp-url",
          "--verbose",
          "--help",
        ]),
      );
    });

    it("should name the version and show how to run an agent both ways", () => {
      const text = helpText("9.9.9");

      expect(text).toContain("acp-gateway 9.9.9");
      expect(text).toContain("acp-gateway --agent gemini");
      expect(text).toContain("acp-gateway -- gemini --acp");
      expect(text).toContain(".mcp.json");
    });

    it("should say why an unverified agent is not installed by default", () => {
      expect(helpText()).toMatch(/no way to tell what was downloaded/);
    });
  });

  describe("printHelp", () => {
    it("should print the help text", () => {
      const logSpy = vi.spyOn(console, "log").mockImplementation(() => {});
      printHelp();
      const printed = logSpy.mock.calls.flat().join("\n");
      logSpy.mockRestore();

      expect(printed).toContain("USAGE");
      expect(printed).toContain("--list-agents");
    });
  });

  describe("isInteractiveTerminal", () => {
    it("should be true only when both stdin and stderr are a TTY", () => {
      const original = { stdin: process.stdin.isTTY, stderr: process.stderr.isTTY };
      try {
        process.stdin.isTTY = true;
        process.stderr.isTTY = true;
        expect(isInteractiveTerminal()).toBe(true);

        process.stderr.isTTY = false;
        expect(isInteractiveTerminal()).toBe(false);
      } finally {
        process.stdin.isTTY = original.stdin;
        process.stderr.isTTY = original.stderr;
      }
    });
  });

  describe("session lifecycle and clean close", () => {
    describe("supportsCloseSession", () => {
      it("returns true when close is an object {}", () => {
        expect(
          supportsCloseSession({
            sessionCapabilities: { close: {} },
          } as any),
        ).toBe(true);
      });

      it("returns true when close is boolean true", () => {
        expect(
          supportsCloseSession({
            sessionCapabilities: { close: true as any },
          } as any),
        ).toBe(true);
      });

      it("returns false when close is false", () => {
        expect(
          supportsCloseSession({
            sessionCapabilities: { close: false as any },
          } as any),
        ).toBe(false);
      });

      it("returns false when close is null or undefined", () => {
        expect(
          supportsCloseSession({
            sessionCapabilities: { close: null },
          } as any),
        ).toBe(false);
        expect(
          supportsCloseSession({
            sessionCapabilities: {},
          } as any),
        ).toBe(false);
      });

      it("returns false when sessionCapabilities or agentCapabilities is missing", () => {
        expect(supportsCloseSession({} as any)).toBe(false);
        expect(supportsCloseSession(null)).toBe(false);
        expect(supportsCloseSession(undefined)).toBe(false);
      });
    });

    describe("closeSession", () => {
      let errorSpy: any;
      beforeEach(() => {
        errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
      });
      afterEach(() => {
        errorSpy.mockRestore();
      });

      it("sends closeSession if supported, and kills process", async () => {
        const cancelTurn = vi.fn().mockResolvedValue(undefined);
        const closeSessionRpc = vi.fn().mockResolvedValue({});
        const kill = vi.fn();

        const session: any = {
          sessionId: "sess-1",
          acpClient: { cancelTurn },
          connection: { closeSession: closeSessionRpc },
          initResult: { agentCapabilities: { sessionCapabilities: { close: {} } } },
          process: { kill },
        };

        await closeSession(session);

        expect(closeSessionRpc).toHaveBeenCalledWith({ sessionId: "sess-1" });
        expect(kill).toHaveBeenCalled();
      });

      it("does not call closeSession RPC if not supported by agent", async () => {
        const cancelTurn = vi.fn().mockResolvedValue(undefined);
        const closeSessionRpc = vi.fn().mockResolvedValue({});
        const kill = vi.fn();

        const session: any = {
          sessionId: "sess-no-close",
          acpClient: { cancelTurn },
          connection: { closeSession: closeSessionRpc },
          initResult: { agentCapabilities: { sessionCapabilities: {} } },
          process: { kill },
        };

        await closeSession(session);

        expect(closeSessionRpc).not.toHaveBeenCalled();
        expect(kill).toHaveBeenCalled();
      });

      it("handles error during closeSession RPC gracefully", async () => {
        const cancelTurn = vi.fn().mockResolvedValue(undefined);
        const closeSessionRpc = vi.fn().mockRejectedValue(new Error("close RPC failed"));
        const kill = vi.fn();

        const session: any = {
          sessionId: "sess-err-close",
          acpClient: { cancelTurn },
          connection: { closeSession: closeSessionRpc },
          initResult: { agentCapabilities: { sessionCapabilities: { close: {} } } },
          process: { kill },
        };

        await closeSession(session);

        expect(closeSessionRpc).toHaveBeenCalledWith({ sessionId: "sess-err-close" });
        expect(kill).toHaveBeenCalled();
        expect(errorSpy).toHaveBeenCalledWith(
          expect.stringContaining("Failed to cleanly close session sess-err-close"),
          expect.any(Error),
        );
      });

      it("times out if closeSession RPC hangs", async () => {
        const cancelTurn = vi.fn().mockResolvedValue(undefined);
        const closeSessionRpc = vi.fn().mockImplementation(() => new Promise(() => {}));
        const kill = vi.fn();

        const session: any = {
          sessionId: "sess-hang",
          acpClient: { cancelTurn },
          connection: { closeSession: closeSessionRpc },
          initResult: { agentCapabilities: { sessionCapabilities: { close: {} } } },
          process: { kill },
        };

        await closeSession(session, 10);

        expect(kill).toHaveBeenCalled();
        expect(errorSpy).toHaveBeenCalledWith(
          expect.stringContaining("session/close for sess-hang did not complete in 10ms"),
        );
      });

      it("handles missing or throwing process.kill gracefully", async () => {
        const cancelTurn = vi.fn().mockResolvedValue(undefined);
        const session: any = {
          sessionId: "sess-no-proc",
          acpClient: { cancelTurn },
          connection: {},
          initResult: {},
          process: {
            kill: vi.fn().mockImplementation(() => {
              throw new Error("process already dead");
            }),
          },
        };

        await expect(closeSession(session)).resolves.not.toThrow();
      });
    });
  });
});
