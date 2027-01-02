import { describe, it, expect, vi, afterEach } from "vitest";
import { fileURLToPath } from "node:url";
import { mkdtempSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { bridgeAcpServers, defaultBridgeCommand, mapMcpServers } from "../mcpServers.js";
import { setVerbose } from "../log.js";
import { loginKey } from "../mcpOAuth.js";
import type { McpServerConfig } from "../config.js";

const HTTP = { mcpCapabilities: { http: true } } as any;
const bridge = { command: "node", args: ["/gw/index.js", "--mcp-bridge"] };
const on = { bridge, env: {} };

describe("mapMcpServers", () => {
  afterEach(() => setVerbose(false));

  it("hands an http server over as it is to an agent that says it speaks http", () => {
    const configs: McpServerConfig[] = [{
      type: "http",
      name: "test-http",
      url: "http://localhost:8000",
      env: { Authorization: "Bearer env-token" },
      headers: { Authorization: "Bearer header-token", Custom: "Header" },
    }];
    expect(mapMcpServers(configs, HTTP, on)).toEqual([{
      type: "http",
      name: "test-http",
      url: "http://localhost:8000",
      headers: [
        { name: "Authorization", value: "Bearer header-token" },
        { name: "Custom", value: "Header" },
      ],
    }]);
  });

  it("defaults headers to empty for an http server", () => {
    expect(mapMcpServers([{ type: "http", name: "h", url: "http://x" }], HTTP, on)).toEqual([
      { type: "http", name: "h", url: "http://x", headers: [] },
    ]);
  });

  it("hands an sse server over as its own transport to an agent that speaks sse", () => {
    expect(
      mapMcpServers([{ type: "sse", name: "events", url: "http://x/sse" }], { mcpCapabilities: { sse: true } } as any, on),
    ).toEqual([{ type: "sse", name: "events", url: "http://x/sse", headers: [] }]);
  });

  it("bridges an http server through stdio for an agent that never mentions http, headers in env", () => {
    const store = path.join(mkdtempSync(path.join(tmpdir(), "map-")), "mcp-oauth.json");
    writeFileSync(store, JSON.stringify({ "http://w/mcp": { accessToken: "t" } }));
    setVerbose(true);
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const configs: McpServerConfig[] = [
      { type: "http", name: "agentrq-workspace", url: "http://w/mcp", headers: { Authorization: "Bearer t" } },
    ];
    for (const caps of [undefined, {}, { mcpCapabilities: { http: false } }]) {
      expect(mapMcpServers(configs, caps as any, { ...on, tokenStore: store })).toEqual([{
        name: "agentrq-workspace",
        command: "node",
        args: ["/gw/index.js", "--mcp-bridge"],
        env: [
          { name: "ACP_GATEWAY_BRIDGE_URL", value: "http://w/mcp" },
          { name: "ACP_GATEWAY_BRIDGE_TRANSPORT", value: "http" },
          { name: "ACP_GATEWAY_BRIDGE_HEADERS", value: '{"Authorization":"Bearer t"}' },
          { name: "ACP_GATEWAY_BRIDGE_TOKENS", value: store },
        ],
      }]);
    }
    expect(errorSpy.mock.calls.flat().join("\n")).toContain("offering it as a stdio server");
    errorSpy.mockRestore();
  });

  it("names the token file only for a server signed in with --mcp-login", () => {
    const store = path.join(mkdtempSync(path.join(tmpdir(), "map-")), "mcp-oauth.json");
    writeFileSync(store, JSON.stringify({ "http://a": { accessToken: "saved" } }));
    const names = (cfg: McpServerConfig) =>
      (mapMcpServers([cfg], {} as any, { ...on, tokenStore: store })[0] as any).env.map((e: any) => e.name);
    // Its own header in .mcp.json, or no login at all: the bridge never reads the file.
    expect(names({ type: "http", name: "a", url: "http://a", headers: { Authorization: "Bearer mine" } })).not.toContain("ACP_GATEWAY_BRIDGE_TOKENS");
    expect(names({ type: "http", name: "b", url: "http://b" })).not.toContain("ACP_GATEWAY_BRIDGE_TOKENS");
    expect(names({ type: "http", name: "a", url: "http://a", headers: { Authorization: "Bearer saved" } })).toContain("ACP_GATEWAY_BRIDGE_TOKENS");
    // Its token may be newer in the file, or still on its way.
    expect(names({ type: "http", name: "a", url: "http://a", signedIn: true })).toContain("ACP_GATEWAY_BRIDGE_TOKENS");
  });

  it("tells the bridges of two workspaces on the shared URL where each one's login is", () => {
    const store = path.join(mkdtempSync(path.join(tmpdir(), "map-")), "mcp-oauth.json");
    const url = "https://mcp.d/mcp/workspace";
    const a: McpServerConfig = { type: "http", name: "w", url, source: "/a/.mcp.json" };
    const b: McpServerConfig = { type: "http", name: "w", url, source: "/b/.mcp.json" };
    writeFileSync(store, JSON.stringify({ [loginKey(a)]: { accessToken: "ta" }, [loginKey(b)]: { accessToken: "tb" } }));
    const env = (cfg: McpServerConfig) =>
      Object.fromEntries((mapMcpServers([cfg], {} as any, { ...on, tokenStore: store })[0] as any).env.map((e: any) => [e.name, e.value]));
    expect(env({ ...a, headers: { Authorization: "Bearer ta" } })).toMatchObject({ ACP_GATEWAY_BRIDGE_TOKENS: store, ACP_GATEWAY_BRIDGE_TOKEN_KEY: loginKey(a) });
    expect(env({ ...b, headers: { Authorization: "Bearer tb" } })).toMatchObject({ ACP_GATEWAY_BRIDGE_TOKEN_KEY: loginKey(b) });
    // a's token is not b's login: the bridge never reads the file for it.
    expect(env({ ...b, headers: { Authorization: "Bearer ta" } })).not.toHaveProperty("ACP_GATEWAY_BRIDGE_TOKENS");
  });

  it("bridges an sse server too, with no token file when there is none", () => {
    const [s] = mapMcpServers([{ type: "sse", name: "e", url: "http://x/sse" }], HTTP, on) as any[];
    expect(s.env).toEqual([
      { name: "ACP_GATEWAY_BRIDGE_URL", value: "http://x/sse" },
      { name: "ACP_GATEWAY_BRIDGE_TRANSPORT", value: "sse" },
      { name: "ACP_GATEWAY_BRIDGE_HEADERS", value: "{}" },
    ]);
  });

  it("with ACP_GATEWAY_MCP_BRIDGE=0 keeps the old rule: unstated passes, refused is left out", () => {
    setVerbose(true);
    const errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
    const configs: McpServerConfig[] = [
      { type: "http", name: "remote", url: "http://localhost:8000" },
      { type: "stdio", name: "local", command: "npx" },
    ];
    const off = { bridge, env: { ACP_GATEWAY_MCP_BRIDGE: "0" } };
    // An agent may refuse the whole session/new rather than skip one entry.
    expect(mapMcpServers(configs, { mcpCapabilities: { http: false, sse: false } } as any, off).map((s: any) => s.name)).toEqual(["local"]);
    expect(mapMcpServers(configs, {} as any, off)).toEqual([
      { type: "http", name: "remote", url: "http://localhost:8000", headers: [] },
      { name: "local", command: "npx", args: [], env: [] },
    ]);
    const logged = errorSpy.mock.calls.flat().join("\n");
    expect(logged).toContain('Not passing MCP server "remote"');
    expect(logged).toContain("letting the agent decide");
    errorSpy.mockRestore();
  });

  it("starts the bridge as this gateway's own script, in bridge mode, from process.env by default", () => {
    const def = defaultBridgeCommand();
    expect(def.command).toBe(process.execPath);
    expect(def.args).toEqual([fileURLToPath(new URL("../index.js", import.meta.url)), "--mcp-bridge"]);
    const [s] = mapMcpServers([{ type: "http", name: "h", url: "http://x" }]) as any[];
    expect(s.args).toEqual(def.args);
  });

  it("maps stdio servers as they are", () => {
    expect(
      mapMcpServers([{ type: "stdio", name: "s", command: "npx", args: ["-y", "pkg"], env: { API_KEY: "secret" } }], {} as any, on),
    ).toEqual([{ name: "s", command: "npx", args: ["-y", "pkg"], env: [{ name: "API_KEY", value: "secret" }] }]);
    expect(mapMcpServers([{ type: "stdio", name: "m", command: "echo" }], {} as any, on)).toEqual([
      { name: "m", command: "echo", args: [], env: [] },
    ]);
  });
});

describe("bridgeAcpServers", () => {
  it("bridges AgentRQ's own http and sse servers the agent does not speak, and leaves the rest", () => {
    const stdio = { name: "files", command: "npx", args: [], env: [] };
    const servers = [
      { type: "http", name: "agentrq", url: "http://w/mcp", headers: [{ name: "Authorization", value: "Bearer t" }] },
      { type: "sse", name: "e", url: "http://w/sse" },
      stdio,
      { type: "http", name: "nourl" },
      null,
    ];
    const out = bridgeAcpServers(servers, {} as any, on) as any[];
    expect(out[0]).toEqual({
      name: "agentrq",
      command: "node",
      args: ["/gw/index.js", "--mcp-bridge"],
      env: [
        { name: "ACP_GATEWAY_BRIDGE_URL", value: "http://w/mcp" },
        { name: "ACP_GATEWAY_BRIDGE_TRANSPORT", value: "http" },
        { name: "ACP_GATEWAY_BRIDGE_HEADERS", value: '{"Authorization":"Bearer t"}' },
      ],
    });
    expect(out[1].env[2]).toEqual({ name: "ACP_GATEWAY_BRIDGE_HEADERS", value: "{}" });
    expect(out.slice(2)).toEqual([stdio, servers[3], null]);
    // An agent that speaks http gets them untouched.
    expect(bridgeAcpServers(servers, { mcpCapabilities: { http: true, sse: true } } as any, on)).toEqual([
      { type: "http", name: "agentrq", url: "http://w/mcp", headers: [{ name: "Authorization", value: "Bearer t" }] },
      { type: "sse", name: "e", url: "http://w/sse", headers: [] },
      stdio,
      servers[3],
      null,
    ]);
  });

  it("leaves out a server the agent refuses when there is no bridge, rather than sending null for it", () => {
    const stdio = { name: "files", command: "npx", args: [], env: [] };
    const http = { type: "http", name: "agentrq", url: "http://w/mcp" };
    const refusing = { mcpCapabilities: { http: false } } as any;
    expect(bridgeAcpServers([http, stdio], refusing, { env: { ACP_GATEWAY_MCP_BRIDGE: "0" } })).toEqual([stdio]);
  });
});
