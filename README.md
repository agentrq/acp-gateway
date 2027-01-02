# @agentrq/acp-gateway

Agent Client Protocol Gateway to remotely access your agents in AgentRQ.

## Overview

`@agentrq/acp-gateway` connects an [Agent Client Protocol (ACP)](https://agentclientprotocol.com) agent (e.g., Gemini, Codex) to an agentrq workspace. AgentRQ speaks ACP v1 itself; the gateway runs the agent on your machine and pipes its ACP stream to AgentRQ over a WebSocket.

It:

1. Reads your workspace's `.mcp.json` for the AgentRQ server's URL and token.
2. Starts the agent — a command you give, or one from the ACP registry.
3. Pipes the agent's stdio to AgentRQ's `/api/acp/v1` endpoint, line for line, without parsing it.
4. Resumes dropped connections and restarts an agent that dies.

## Prerequisites

- **Linux** or **Windows** on x64 or arm64, or **macOS** on Apple silicon. Intel Macs can use
  [version 0.5](#new-in-060).
- **Node.js** >= 22 with **npm** or **yarn**, which install and start the gateway. It is a program of its own, written in Rust.
- An [ACP-compatible agent](https://agentclientprotocol.com) (e.g., Gemini CLI)
- An [agentrq](https://agentrq.com/?utm_source=github) workspace whose server offers ACP v1 (`/api/acp/v1`)

## Installation

Run it without installing it:

```bash
npx @agentrq/acp-gateway@latest -- gemini --acp
```

Or install it, for the command `acp-gateway` that the examples below use:

```bash
npm install -g @agentrq/acp-gateway
```

npm fetches the program for your platform as an optional package of its own, so do not leave out optional packages
(`--omit=optional`).

## Current Version

`0.6.0`

### New in 0.6.0

The gateway is rewritten in Rust. Commands, options, `.mcp.json`, saved sign-ins and installed agents stay as they
are, and it needs far less memory: about 6 MB instead of 80 to 90 MB.

- **Intel Macs are no longer supported.** Version 0.5 goes on working there: `npx @agentrq/acp-gateway@0.5`.
- **`--mcp-login` is stricter.** It refuses an authorization server whose published description names another server,
  and one at a private address (such as `192.168.1.5`), unless the MCP server's own URL has a private IP address as
  well. A token in the server's `headers` in `.mcp.json` works in these cases.

### Earlier

**Breaking change in 0.5.0:** the `--max-concurrency` / `--maxConcurrency` flag is removed. AgentRQ runs one
task at a time per workspace, so there is no limit to set. Drop the flag from launch scripts: it is no longer a
gateway option, so without a `--` it is taken as the start of the agent command (`acp-gateway --max-concurrency 4
gemini --acp` now tries to run `--max-concurrency`). With `--max-concurrency N -- <agent>` (the form earlier releases
documented) or with `--agent X --max-concurrency N`, the flag is now silently ignored, and AgentRQ runs one task at
a time regardless.

## Usage

### Quick Start

Run `acp-gateway` from your agentrq workspace root (the directory containing `.mcp.json`):

```bash
# From workspace root
acp-gateway -- gemini --acp
```

Or with a custom command:

```bash
acp-gateway -- your-acp-agent --flag1 --flag2
```

### CLI Options

You can specify gateway options before the `--` separator:

- `--agent <registry-id>`: Runs an agent from the ACP registry instead of a command you supply yourself.
- `--list-agents`: Prints every agent in the registry and how each one can run on this machine, then exits.
- `--list-models`: Prints the models supported by the agent, then exits. With `--json` it is a check that changes nothing on the machine: an agent not installed here yet is answered with `"installed": false` rather than downloaded, and one that wants a sign-in with `"signInRequired": true` rather than a login. That is how a program tells whether an agent is ready. It also lists the agent's session modes, as `"modes"` and `"currentMode"`, when the agent has any.
- `--model <model-id>`: Selects the model a session starts on. It can be changed while running from the agentrq interface.
- `--effort <level>`: Selects the agent's initial reasoning effort level (e.g. `low`, `medium`, `high`).
- `--mode <mode-id>`: Selects the session mode each new session starts in, one of those `--list-models` prints. AgentRQ applies it.
- `--allow-unverified-agent`: Installs a registry binary that publishes no checksum. Off by default.
- `--registry-url <url>`: Reads a different registry index (for pinning, or for testing).
- `--mcp-json <path>`: Reads an MCP config in addition to the one found near the working directory, so the gateway can run from outside its workspace. The path is to the file itself and the filename need not be `.mcp.json`; a directory is taken to mean the `.mcp.json` inside it. Where both files define a server under the same name, the one named here wins. A path that cannot be read is an error rather than a quiet fall back to the directory.
- `--auth-method <id>`: The authentication method to use when the agent asks for a login. Defaults to picking one automatically.
- `--verbose`: Prints everything — the connection to AgentRQ, the agent's own logs, and what the one-shot commands exchange with the agent. Without it the gateway only prints warnings and errors; the agent's logs are kept back and shown only if it fails. Commands that print something and exit, like `--list-models`, print just that.
- `--help` / `-h`: Explains every option, with examples. Also shown when `acp-gateway` is run with nothing to do.
- `--list-auth-methods`: Prints the login methods the agent advertises, then exits. With `--json`, prints them for a program to read.
- `--login [method-id]`: Logs in to the agent, then exits. A login counts only once a freshly started agent accepts a session: one that reports success without signing anyone in fails with what the agent says instead. When a login method's description, or the agent's refusal, names the agent's own sign-in command ("Run `kilo auth login` in the terminal", "Please run `auggie login`"), that command is run at the terminal first, from the same package or install as the agent.
- `--logout`: Ends the agent's authenticated state, then exits (only for agents that support logout).
- `--mcp-login <name>`: Signs the gateway in to the `.mcp.json` server `<name>` when that server wants an OAuth login, then exits. See [MCP Servers That Need a Login](#mcp-servers-that-need-a-login).
- `--mcp-logout <name>`: Forgets the saved login for that server, then exits.
- `--acp-url <url>`: The ACP endpoint, for a deployment where it cannot be worked out from `.mcp.json`.
- `--acp-version 1`: Still accepted so existing launch scripts keep working, but it changes nothing: ACP v1 is the only protocol. Any other version is refused.

Example:
```bash
acp-gateway --mcp-json ~/work/.mcp.json -- gemini --acp
```

### Running an Agent from the Registry

The [ACP registry](https://github.com/agentclientprotocol/registry) lists agents that implement the
protocol, and `acp-gateway` can run one by name — no installing or wiring up by hand:

```bash
acp-gateway --list-agents          # see what's published
acp-gateway --agent gemini         # run one
```

Registry entries are distributed in three ways, and the gateway prefers them in this order:

| Distribution | How it runs | Downloads anything? |
|---|---|---|
| `npx` | `npx -y <package> <args>` | No — npm fetches and verifies the package |
| `uvx` | `uvx <package> <args>` | No — uv fetches and verifies the package |
| `binary` | Archive is downloaded, checked, unpacked and cached | Yes |

Package distributions come first because npm and PyPI verify what they serve. A binary is only used
when it is the agent's only distribution.

**Binaries are verified before they run.** The registry's `sha256` for the archive is optional, and
roughly half of the published binary targets omit it. Where there is no checksum the gateway refuses
to install rather than run something it cannot vouch for:

```
The ACP registry publishes no sha256 for "antigravity-acp" on this platform, so the download
cannot be verified. Re-run with --allow-unverified-agent to install it anyway, or install the
agent yourself and pass it after --.
```

Registry binaries run to hundreds of megabytes, so a download reports itself as it goes:

```
[registry] Downloading antigravity-acp 1.0.4 from https://.../agy_acp_server.zip
[registry] antigravity-acp 1.0.4 [███████████░░░░░░░░░░░░░░░░░░░░░] 35% 229.6 MB/656.0 MB 25.5 MB/s
```

The bar redraws one line in place and only appears on a terminal; run under a supervisor, with output
piped to a log, the download stays silent apart from the lines above and below it.

Downloads are cached per agent, version and platform, so each build is fetched once:

| Platform | Cache location |
|---|---|
| macOS / Linux | `$XDG_CACHE_HOME/acp-gateway/agents`, else `~/.cache/acp-gateway/agents` |
| Windows | `%LOCALAPPDATA%\acp-gateway\agents` |

Archives are unpacked with the system's own `tar` (and `unzip` for zips on Linux, whose
`tar` cannot read them), so no archive libraries are added as dependencies.

### Authentication

Agents that require a login advertise their login methods during the ACP handshake, and refuse to open a
session until one has been used. `acp-gateway` handles that the same way an editor such as Zed does.

List what an agent offers:

```bash
acp-gateway --list-auth-methods -- gemini --acp
```

Log in ahead of time — with no method id, you are asked to pick one:

```bash
acp-gateway --login -- gemini --acp
acp-gateway --login oauth-personal -- gemini --acp   # or name the method directly
```

Log out again:

```bash
acp-gateway --logout -- gemini --acp
```

Nothing has to be done up front, though: if an agent refuses the first session because it needs a login,
`acp-gateway` logs in and retries by itself.

There are three kinds of method:

- **Agent** methods — the agent runs the login itself (a browser flow, an API key it already holds). These
  need nobody present, so they are chosen first and work in an unattended gateway.
- **Terminal** methods — the agent's own binary is re-run interactively so you can log in at a TUI.
  `acp-gateway` only offers to run these when it has a real terminal to hand over.
- **API key** methods (`env_var`) — the agent reads a key from the environment variables the method names.
  There is nothing to run: set them where the gateway starts, and the agent gets them. `--login` with one
  of these says which variables to set.

`--list-auth-methods --json` prints the methods as JSON, for a program that runs the login itself, such as
AgentRQ's own sign-in:

```bash
acp-gateway --list-auth-methods --json -- my-agent --acp
```

```json
{"agent":"my-agent --acp","authMethods":[{"id":"login","name":"Log in","description":"","type":"terminal"},{"id":"api-key","name":"API key","description":"","type":"env_var","vars":[{"name":"MY_AGENT_API_KEY","secret":true,"optional":false}]}],"logout":false}
```

`type` is `agent`, `terminal` or `env_var`; `vars` comes with `env_var` methods only, and `link`, where to get
a key, when the agent gives one. A listing asked for with `--json` offers terminal methods too, since its
reader runs them in a terminal of its own.

Some agent methods sign in through a browser and send it back to a server the agent runs on `127.0.0.1`
(antigravity's Google login does). If you open the link on another computer, its last page will not load,
because `127.0.0.1` there is your own computer. When `acp-gateway` runs in a terminal, it notices that kind of
link and asks for the address the browser ended up on. Paste it, and the gateway sends it to the agent on its
own machine to finish the login.

Credentials are never stored by the gateway; the agent keeps its own, exactly as it does under an editor.

### MCP Servers That Need a Login

ACP lets a client hand an agent an MCP server with fixed headers (http, sse) or env vars (stdio), and
nothing more. There is no way for the agent to ask anyone to sign in. So a server in `.mcp.json` that wants an
OAuth login would leave the agent without its tools. `acp-gateway` runs that login itself, once:

```bash
acp-gateway --mcp-login linear
```

It follows the [MCP authorization spec](https://modelcontextprotocol.io/specification/2025-06-18/basic/authorization):

1. It discovers the authorization server from the server's `401` challenge (`resource_metadata`) or its
   `/.well-known/oauth-protected-resource` document. Servers that publish neither get the older spec's
   `/authorize`, `/token` and `/register` defaults.
2. It registers itself as a client (dynamic client registration) and signs in with PKCE (S256), `state` and
   the server's `resource`.
3. It prints the sign-in address. The browser comes back to a one-time server on `127.0.0.1`. If you sign in
   on another computer, that last page will not load. Paste its address at the terminal instead, as with
   agent logins.

The tokens are saved per server URL in `$XDG_CONFIG_HOME/acp-gateway/mcp-oauth.json`, else
`~/.config/acp-gateway/mcp-oauth.json` (`%APPDATA%\acp-gateway\mcp-oauth.json` on Windows), readable only by you.
AgentRQ's `/mcp/workspace` URL is the same for every workspace, so a sign-in there is saved for the `.mcp.json` file
and entry it was made for: each workspace keeps its own, and `--mcp-logout` signs out only that entry. A login an
older gateway saved there under the URL alone is not used, since nothing says which workspace it is for: sign in once
more for each entry. It is left in the file, so an older gateway still finds it, until `--mcp-logout` for an entry at
that URL removes it too. The file is named by its real path, so a symlink to it finds the same sign-in; moving or
renaming the project folder means signing in again.
From then on, every session the gateway opens hands the agent that server with an
`Authorization: Bearer` header. The gateway refreshes the token before it expires, for as long as it runs.

On start-up, an http or sse server with no saved login and no `Authorization` header of its own is asked once
whether it lets the gateway in. If it answers `401`, the gateway says so instead of the tools quietly going
missing:

```
[mcp] MCP server "linear" needs a login, so the agent will not get its tools. Sign in once with: acp-gateway --mcp-login linear
```

A login that has expired and cannot be refreshed is reported the same way. Tokens are only sent to the MCP
server itself and to its authorization server's token endpoint. They are never printed and never sent to
AgentRQ. `acp-gateway --mcp-logout linear` forgets them. A server with an `Authorization` header in
`.mcp.json` keeps that header, and the AgentRQ server is never touched.

### HTTP MCP Servers for Agents That Only Speak stdio

An ACP agent says at `initialize` which MCP transports it takes besides stdio, the one every agent must
support (`mcpCapabilities.http`, `mcpCapabilities.sse`). An http or sse server — from `.mcp.json`, or one AgentRQ
offers, such as the workspace's own — goes to the agent as it is only when the agent says it speaks that
transport. Every other agent gets it as a **stdio** server: the command is this same gateway,
`acp-gateway --mcp-bridge`, which relays each JSON-RPC line to the server over streamable HTTP (or the older sse
transport) and each answer back. It keeps the server's `Mcp-Session-Id` and protocol version, reads answers sent as
JSON or as an event stream, relays what the server sends on its own, and ends the session when the agent closes it.

That includes an agent that says nothing either way. Such an agent may ignore an http server outright — cline does,
and then goes looking for the workspace's tools by hand — while stdio is the one transport it cannot refuse.

What the bridge needs reaches it in environment variables, never in its arguments, so a token never shows in `ps`:
`ACP_GATEWAY_BRIDGE_URL`, `ACP_GATEWAY_BRIDGE_TRANSPORT`, `ACP_GATEWAY_BRIDGE_HEADERS` (a JSON object, the
`Authorization` header included) and, for a server signed in with `--mcp-login`, `ACP_GATEWAY_BRIDGE_TOKENS`, the
token file, read again for every request so a token the gateway refreshes reaches a bridge already running.

`ACP_GATEWAY_MCP_BRIDGE=0` turns the bridge off: http and sse servers are then passed as they are to an agent that
says nothing about them, and left out for one that says it does not support them.

### Configuration

`acp-gateway` searches for `.mcp.json` starting in the current working directory and up to 3 parent directories.

The gateway connects to the AgentRQ server's `/api/acp/v1` endpoint, using its `url` (and `?token=`) or `Authorization: Bearer` header — not to the MCP server itself. Every server in the file, the AgentRQ one included, is also handed to the agent in each session it opens, so it can use them as MCP tools.

`--list-models`, `--agent-info`, `--list-auth-methods`, `--login` and `--logout` only deal with the agent itself, so they never read a workspace config. `--list-models` runs the agent in an empty temporary directory, so the agent does not pick up the workspace's `.mcp.json` and get taken for the workspace's agent. Cursor is told to trust that directory, and only that one: your project's folder is still yours to trust.

`--mcp-json <path>` names a config directly, wherever it lives and whatever it is called. It is read *as well as* whatever the search finds, with the named file winning any name collision — so a gateway started from somewhere other than its workspace still connects to the right one.

Example `.mcp.json`:

```json
{
  "mcpServers": {
    "agentrq": {
      "type": "http",
      "url": "https://mcp.agentrq.com/mcp/workspace?token=<token>"
    }
  }
}
```

The URL no longer names the workspace: it ends in `/mcp/workspace`, and the token says which workspace it is. The
older per-workspace addresses (`<id>.mcp.agentrq.com`, `/mcp/<id>`) are gone; copy the new `url` from the
workspace's setup in AgentRQ and keep the token. The gateway connects to whatever host that URL names.

`acp-gateway` connects through the first HTTP server (with a `url`) it finds under these names, in this order:

1. `agentrq-workspace`
2. `agentrq-<11-character workspace id>`, e.g. `agentrq-0an2BXTfpGj`
3. `acp-gateway`

If none is there, it takes any server with `agentrq` in its name, and then the first HTTP server with a `url`.

## How It Works

```
┌─────────────┐   ACP v1 (stdio)   ┌─────────────┐   ACP v1 (WebSocket)   ┌─────────────────────┐
│  ACP Agent  │ ◄────────────────► │ acp-gateway │ ◄────────────────────► │ AgentRQ /api/acp/v1 │
└─────────────┘                    └─────────────┘                        └─────────────────────┘
```

AgentRQ is the ACP client and the gateway translates nothing. It starts the agent (a registry id or the command
after `--`) and moves lines: each line the agent writes becomes one WebSocket text frame to AgentRQ, and each
frame AgentRQ sends becomes one line on the agent's stdin. It reads only the JSON-RPC envelope, for the working
directory and to keep the agent across a new connection (below).

- **Where it connects.** The endpoint is the AgentRQ server's own origin with the path `/api/acp/v1`, over
  `wss://` for an `https://` server and `ws://` for `http://`: `https://mcp.agentrq.com/mcp/workspace?token=…`
  connects to `wss://mcp.agentrq.com/api/acp/v1`. The workspace token is the URL's `?token=` or the entry's
  `Authorization: Bearer` header, and AgentRQ finds the workspace from it; the gateway never reads a workspace
  from the host or path. `--acp-url` names the endpoint outright.
- **The agent gets the workspace's MCP servers.** Every server in `.mcp.json` (and any config named with
  `--mcp-json`) is handed to each session the agent opens — `session/new`, `session/load` and `session/resume` —
  ahead of what AgentRQ offers, so the agent can use them as tools exactly as it did under the MCP bridge. Where
  AgentRQ offers a server with the same name as one in `.mcp.json`, the `.mcp.json` one is used. An http or sse
  server reaches an agent that does not speak its transport through a stdio bridge: see
  [HTTP MCP Servers for Agents That Only Speak stdio](#http-mcp-servers-for-agents-that-only-speak-stdio).
- **The agent works in this directory.** Sessions always open in the gateway's own working directory: whatever
  directory AgentRQ names in `session/new`, `session/load` or `session/resume` is replaced with it. AgentRQ is told
  the directory in the `X-AgentRQ-Cwd` header, percent-encoded (UTF-8) wherever it is not plain ASCII, since a
  header cannot carry anything else.
- **Before connecting** it sends a plain `GET` with the token, so a problem is named: a bad token, a server
  without the endpoint, or a proxy in between. It asks again once five tries in a row have failed. Only a refusal
  that no retry can change stops the gateway (see **When it gives up**).
- **Options travel as headers.** `--agent`, `--model`, `--effort`, `--mode`, `--permission-timeout` and `--auth-method` reach
  AgentRQ in the WebSocket handshake, along with the working directory every session runs in. AgentRQ applies them,
  and can change the model while running.
- **It goes on trying.** A server that is down, starting, answering 429 or 5xx, hanging, or behind a proxy that is,
  is tried again for as long as the gateway runs: the waits double from 1 s to about half a minute. A connection not
  welcomed within 30 s is given up and tried again, and so is one whose server stops pinging for 75 s, or that
  is silent for 5 minutes before its first ping. The log says once why AgentRQ cannot be reached, and when it
  answers again.
- **When it gives up**, it says why and exits 1. AgentRQ itself has to say it: the token is not valid (401), the
  workspace is archived or the token is another region's (403), or the two speak different ACP versions. "No access
  to this workspace" (403), which is what a deleted workspace is answered with, is believed once it has been the
  only answer for 10 minutes, since a server that is starting or being upgraded can answer it too.
- **Dropped connections resume.** AgentRQ keeps a lost connection for two minutes. Within that time nothing is lost
  or repeated: each side replays what the other had not acknowledged, up to 1,024 frames or 8 MiB.
- **Longer outages keep the agent.** After a server restart, a deploy or an outage past those two minutes, AgentRQ
  starts a new connection, and the same agent process serves it: its `initialize` is answered from the agent's
  first handshake. The turn that was running goes on, and the agent notices nothing: the gateway keeps what the agent
  has said in it (up to 16 MiB), offers it to the new connection, and replays it once AgentRQ takes it over. When it
  does not, or is a version that cannot, that turn is cancelled and the agent's unanswered requests are answered as
  abandoned. Each task's conversation carries on: a prompt for a task (recognised by the `[Task <id>]` header
  AgentRQ starts it with) goes to the session that task already had, under whatever id the new connection gave it.
  The agent is identified to AgentRQ by `X-AgentRQ-Agent-Instance`, which stays the same for as long as it runs.
  A gateway started by `agentrqd` also sends its session there, as `X-AgentRQ-Machine-Session`, from `AGENTRQ_MACHINE_SESSION`, which the agent does not inherit.
- **A command Stop left running is named.** codex-acp can lose sight of a command that still runs, and Stop then ends
  the turn but not the command. The gateway adds a line with that command to the stopped turn's reply. It ends
  nothing itself: it cannot tell the command's process from those of other sessions.
- **A dead agent is restarted** after 2 s, doubling to a minute. After five exits within five minutes the gateway
  gives up and exits 1 with the agent's last output.
- **A login AgentRQ cannot run** (a terminal login) is run here when the gateway has a terminal — a shell, or
  agentrqd's browser terminal: the agent is stopped, logged in, started again, and the gateway reconnects. Without
  a terminal, or when the agent asks again straight after a login, it stops with AgentRQ's instructions.
- `--login`, `--logout`, `--list-models`, `--list-auth-methods` and `--agent-info` talk to the agent locally and
  exit; they never connect to AgentRQ. `--mcp-login` and `--mcp-logout` need no agent at all.
- **MCP servers that need an OAuth login** get the token saved by `--mcp-login` as an `Authorization` header, which
  is refreshed while the gateway runs. Those still waiting for a login are named at start-up.

### Key Components

The program is in `crates/acp-gateway/src`:

| File | Description |
|---|---|
| `main.rs`, `lib.rs`, `options.rs` | The command line, and what each option starts. |
| `bridge.rs`, `bridge/` | Decides what to do about everything the agent, AgentRQ and the clock do: resume, reconnect, hand over a turn, restart. Touches nothing itself. |
| `run.rs`, `run/`, `process.rs` | Carry those decisions out: the agent's process and the WebSocket to AgentRQ. |
| `endpoint.rs`, `control.rs`, `replay.rs`, `lines.rs`, `rpc.rs` | The bridge's parts: the address and headers, control messages, what is kept to be sent again, lines, and the little that is read of ACP messages. |
| `config.rs`, `servers.rs` | `.mcp.json`, and the MCP servers each session gets. |
| `ask.rs`, `agent.rs`, `auth.rs`, `models.rs`, `agent_info.rs` | The one-shot commands, which talk to the agent themselves: sign-in, models, agent info. |
| `mcp_login.rs`, `courier.rs`, `logins.rs` | OAuth for `.mcp.json` servers, and the file with the tokens. |
| `mcp_bridge.rs`, `sse.rs` | `--mcp-bridge`: an http or sse MCP server offered to the agent as a stdio one. |
| `registry.rs`, `install.rs`, `npx.rs`, `progress.rs` | The ACP registry, and getting its agents onto this machine. |
| `http.rs`, `names.rs` | HTTPS connections, proxies, trusted certificates and name lookup. |

`crates/gateway-tests` runs a built gateway between a fake AgentRQ and a fake agent. `npm/` has the script that npm
starts, and `pack.cjs`, which puts the npm packages together.

## Development

```bash
# Run it
cargo run --package acp-gateway -- --help

# Test its parts
cargo test --package acp-gateway

# Test the built program from the outside
cargo build --package acp-gateway
GATEWAY_UNDER_TEST=target/debug/acp-gateway cargo test --package gateway-tests

# What CI checks besides
cargo fmt --all --check
cargo clippy --workspace --all-targets
```

A tag `vX.Y.Z` builds the program for every platform, tests it there and publishes the npm packages. One such as
`v0.6.1-next.1` is published as `next`, which nobody gets unasked.

### Architecture Notes

- **Registry agents**: `--agent <id>` resolves through the registry index; package distributions are preferred over binaries, and a binary without a published `sha256` is refused unless explicitly allowed.
- **Authentication**: Login methods come from the `initialize` handshake; an `auth_required` refusal triggers a login and one retry of `newSession`.

## Contributing

Contributions are welcome! Please feel free to submit pull requests or open issues.

1. Fork the repository
2. Create your feature branch (`git checkout -b feature/amazing-feature`)
3. Commit your changes (`git commit -m 'Add: amazing feature'`)
4. Push to the branch (`git push origin feature/amazing-feature`)
5. Open a Pull Request

## Contributing License

By contributing to this project, you agree that your contributions will be licensed under the project's Apache License 2.0.

---

## License

Apache License 2.0

Copyright (c) 2026 Contextual, Inc.

Permission is hereby granted, free of charge, to any person obtaining a copy of this software and associated documentation files (the "Software"), to deal in the Software without restriction, including without limitation the rights to use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the Software is furnished to do so, subject to the following conditions:

The above copyright notice and this permission notice shall be included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
