/**
 * mcpServers.ts
 *
 * The MCP servers from .mcp.json, in the shape ACP hands them to an agent, so
 * every session the agent opens can use them as it did under the old gateway.
 */

import type * as acp from "@agentclientprotocol/sdk";
import type { McpServerConfig, McpTransport } from "./config.js";
import { fileURLToPath } from "node:url";
import { debug } from "./log.js";
import { BRIDGE_ENV, BRIDGE_FLAG } from "./mcpBridge.js";
import { loginKey, readTokenStore, storedLogin } from "./mcpOAuth.js";

/**
 * What the agent said about a transport, if anything.
 *
 * stdio is the one transport every agent must support. For the others the
 * answer is only trustworthy when the agent actually stated it: an agent that
 * advertises no MCP capabilities at all is far more likely to be terse than to
 * be unable to reach an HTTP server, and dropping its servers on that reading
 * would take the workspace's own MCP server away from it.
 */
function transportSupport(
  transport: McpTransport,
  agentCapabilities: acp.AgentCapabilities | null | undefined,
): "required" | "declared" | "refused" | "unstated" {
  if (transport === "stdio") return "required";
  const declared = (agentCapabilities?.mcpCapabilities as Record<string, unknown> | undefined)?.[
    transport
  ];
  if (declared === true) return "declared";
  if (declared === false) return "refused";
  return "unstated";
}

/** How the agent starts the stdio bridge: this same gateway, in bridge mode. */
export interface BridgeCommand {
  command: string;
  args: string[];
}

export function defaultBridgeCommand(): BridgeCommand {
  return { command: process.execPath, args: [fileURLToPath(new URL("./index.js", import.meta.url)), BRIDGE_FLAG] };
}

export interface MapOptions {
  /** How the agent starts the bridge. */
  bridge?: BridgeCommand;
  /** The --mcp-login token file, read by the bridge for every request. */
  tokenStore?: string;
  /** ACP_GATEWAY_MCP_BRIDGE=0 hands http and sse servers over as they are. */
  env?: Record<string, string | undefined>;
}

/**
 * The servers as the agent gets them.
 *
 * An http or sse server goes over as it is only to an agent that says it
 * speaks that transport. Every other agent gets it as a stdio server, started
 * as this gateway in bridge mode (see mcpBridge.ts): stdio is the one transport
 * an ACP agent must support, while one that does not mention http may ignore
 * such a server outright. cline does, and goes without the workspace's tools.
 */
/**
 * Whether the server's Authorization header is its saved --mcp-login token.
 * Only then does the bridge read the token file again: it then picks up a
 * token refreshed after it started, and a server whose own .mcp.json header
 * was never the gateway's to replace keeps that header.
 */
function signedIn(cfg: McpServerConfig, tokenStore: string): boolean {
  const token = storedLogin(readTokenStore(tokenStore), cfg)?.accessToken;
  return token !== undefined && cfg.headers?.Authorization === `Bearer ${token}`;
}

export function mapMcpServers(
  configs: McpServerConfig[],
  agentCapabilities?: acp.AgentCapabilities | null,
  options: MapOptions = {},
): acp.McpServer[] {
  const { env = process.env, tokenStore } = options;
  const bridging = env.ACP_GATEWAY_MCP_BRIDGE !== "0";
  return configs
    .filter((cfg) => {
      const support = transportSupport(cfg.type, agentCapabilities);
      if (support === "refused" && !bridging) {
        debug(
          `[acp] Not passing MCP server "${cfg.name}" to the agent: it is ${cfg.type}, ` +
            `and the agent says it does not support that transport. Passing it anyway ` +
            `risks the agent refusing the whole session.`,
        );
        return false;
      }
      if (support === "unstated" && !bridging) {
        debug(
          `[acp] MCP server "${cfg.name}" is ${cfg.type}, which the agent does not ` +
            `advertise either way — passing it and letting the agent decide.`,
        );
      }
      return true;
    })
    .map((cfg): acp.McpServer => {
      if (cfg.type === "stdio") {
        return {
          name: cfg.name,
          command: cfg.command!,
          args: cfg.args ?? [],
          env: Object.entries(cfg.env || {}).map(([name, value]) => ({ name, value })) as any,
        };
      }
      if (bridging && transportSupport(cfg.type, agentCapabilities) !== "declared") {
        debug(
          `[acp] MCP server "${cfg.name}" is ${cfg.type}, which the agent does not say it ` +
            `supports: offering it as a stdio server, bridged by acp-gateway.`,
        );
        const bridge = options.bridge ?? defaultBridgeCommand();
        const vars: Record<string, string> = {
          [BRIDGE_ENV.url]: cfg.url!,
          [BRIDGE_ENV.transport]: cfg.type,
          [BRIDGE_ENV.headers]: JSON.stringify(cfg.headers || {}),
        };
        if (tokenStore && signedIn(cfg, tokenStore)) {
          vars[BRIDGE_ENV.tokens] = tokenStore;
          if (loginKey(cfg) !== cfg.url) vars[BRIDGE_ENV.tokenKey] = loginKey(cfg);
        }
        return {
          name: cfg.name,
          command: bridge.command,
          args: bridge.args,
          env: Object.entries(vars).map(([name, value]) => ({ name, value })) as any,
        };
      }
      return {
        type: cfg.type,
        name: cfg.name,
        url: cfg.url!,
        headers: Object.entries(cfg.headers || {}).map(([name, value]) => ({ name, value })) as any,
      };
    });
}

/** A value as text, also a number that was kept as it was written, which has no toString. */
function textOf(value: unknown): string {
  const { isRawJSON } = JSON as unknown as { isRawJSON?(value: unknown): value is { rawJSON: string } };
  return isRawJSON?.(value) ? value.rawJSON : String(value);
}

/**
 * The servers AgentRQ itself names in a session request (agentrqd starts the
 * gateway with no .mcp.json of its own), under the same rule: an http or sse
 * server the agent does not say it supports goes over as the stdio bridge, and
 * without the bridge one it refuses is left out.
 */
export function bridgeAcpServers(
  servers: unknown[],
  agentCapabilities?: acp.AgentCapabilities | null,
  options: MapOptions = {},
): unknown[] {
  return servers.flatMap((s) => {
    const server = s as { type?: unknown; name?: unknown; url?: unknown; headers?: unknown };
    if ((server?.type !== "http" && server?.type !== "sse") || typeof server.url !== "string") return [s];
    const headers = Array.isArray(server.headers)
      ? Object.fromEntries(
          (server.headers as { name?: unknown; value?: unknown }[]).map((h) => [textOf(h?.name), textOf(h?.value)]),
        )
      : {};
    return mapMcpServers(
      [{ type: server.type, name: textOf(server.name), url: server.url, headers }],
      agentCapabilities,
      options,
    );
  });
}
