/**
 * agentInstall.ts
 *
 * Downloads, verifies and unpacks the binary distribution of a registry agent,
 * caching it so the download happens once.
 *
 * This is the one place in the gateway that fetches a third-party executable
 * and runs it, so the rules here are deliberately strict: an archive is only
 * installed when the registry publishes a `sha256` that the download matches,
 * unless the user has explicitly said otherwise.
 */

import { createHash } from "node:crypto";
import { spawn } from "node:child_process";
import { chmod, mkdir, mkdtemp, open, readdir, rename, rm, rmdir, stat, writeFile } from "node:fs/promises";
import { existsSync, rmSync } from "node:fs";
import { homedir } from "node:os";
import * as path from "node:path";
import { createDownloadProgress, type DownloadProgress } from "./progress.js";
import {
  availableKinds,
  findAgent,
  packageLaunchSpec,
  selectBinaryTarget,
  type BinaryTarget,
  type LaunchSpec,
  type PlatformTarget,
  type Registry,
  type RegistryAgent,
} from "./registry.js";
import { endWithGateway, whenGatewayEnds } from "./index.js";
import { debug } from "./log.js";

/**
 * Where downloaded agents live, unless overridden.
 *
 * Follows each platform's own convention: `%LOCALAPPDATA%` on Windows,
 * `XDG_CACHE_HOME` where it is set, and `~/.cache` otherwise.
 */
export function defaultCacheDir(
  platform: string = process.platform,
  env: NodeJS.ProcessEnv = process.env,
): string {
  const base =
    platform === "win32"
      ? env.LOCALAPPDATA || path.join(homedir(), "AppData", "Local")
      : env.XDG_CACHE_HOME || path.join(homedir(), ".cache");
  return path.join(base, "acp-gateway", "agents");
}

/** Archive shapes the registry allows, mapped to how they are unpacked. */
export type ArchiveKind = "zip" | "tar.gz" | "tar.bz2" | "raw";

/**
 * Classifies an archive by its URL.
 *
 * The registry documents exactly which formats may appear; anything else is a
 * raw executable to be saved as-is.
 */
export function archiveKind(url: string): ArchiveKind {
  const pathname = url.split("?")[0].split("#")[0].toLowerCase();
  if (pathname.endsWith(".zip")) return "zip";
  if (pathname.endsWith(".tar.gz") || pathname.endsWith(".tgz")) return "tar.gz";
  if (pathname.endsWith(".tar.bz2") || pathname.endsWith(".tbz2")) return "tar.bz2";
  return "raw";
}

/** The directory one agent build is unpacked into. */
export function installDir(cacheDir: string, agentId: string, target: PlatformTarget, version: string): string {
  // The version is part of the path so a registry bump installs alongside the
  // old build rather than half-overwriting it.
  return path.join(cacheDir, `${agentId}@${version}`, target);
}

/**
 * Resolves the registry's `cmd` inside the install directory.
 *
 * `cmd` is third-party text, so a path that climbs out of the directory — and
 * would have us run something else entirely — is rejected rather than resolved.
 */
export function resolveExecutable(dir: string, cmd: string): string {
  const executable = path.resolve(dir, cmd);
  const root = path.resolve(dir);
  if (executable !== root && !executable.startsWith(root + path.sep)) {
    throw new Error(`Agent command "${cmd}" points outside its install directory; refusing to run it.`);
  }
  return executable;
}

export function sha256(data: Uint8Array): string {
  return createHash("sha256").update(data).digest("hex");
}

/**
 * Refuses an archive we cannot vouch for.
 *
 * Roughly half the registry's binary targets publish no checksum. Running one
 * means trusting whatever the vendor's host served, so it takes an explicit
 * opt-in rather than happening quietly.
 */
export function assertVerifiable(
  agent: RegistryAgent,
  target: BinaryTarget,
  allowUnverified: boolean,
): void {
  if (target.sha256 || allowUnverified) return;
  throw new Error(
    `The ACP registry publishes no sha256 for "${agent.id}" on this platform, so the ` +
      `download cannot be verified. Re-run with --allow-unverified-agent to install it anyway, ` +
      `or install the agent yourself and pass it after --.`,
  );
}

/** Checks a download against the registry's checksum. */
export function assertChecksum(agent: RegistryAgent, target: BinaryTarget, data: Uint8Array): void {
  if (!target.sha256) return;
  const actual = sha256(data);
  if (actual.toLowerCase() !== target.sha256.toLowerCase()) {
    throw new Error(
      `Checksum mismatch for "${agent.id}": the registry expects ${target.sha256.toLowerCase()} ` +
        `but ${target.archive} produced ${actual}. Refusing to run it.`,
    );
  }
}

/**
 * The size the server promises, where it promises one.
 *
 * A missing, malformed or zero `Content-Length` is not an error — chunked
 * responses simply do not carry one — it only means progress has no total to
 * measure itself against.
 */
export function contentLength(response: Response): number | undefined {
  const header = response.headers?.get("content-length");
  if (!header) return undefined;
  const total = Number(header);
  return Number.isFinite(total) && total > 0 ? total : undefined;
}

/** Joins the chunks of a streamed download back into one buffer. */
export function concatChunks(chunks: Uint8Array[], length: number): Uint8Array {
  const data = new Uint8Array(length);
  let offset = 0;
  for (const chunk of chunks) {
    data.set(chunk, offset);
    offset += chunk.byteLength;
  }
  return data;
}

/**
 * Downloads an archive into memory so it can be checksummed before it touches
 * disk, reporting what has arrived so far as it goes.
 *
 * The body is read chunk by chunk rather than in one `arrayBuffer()` call,
 * which is the only way to know how far along a download is. Responses without
 * a readable body still work — some fetch implementations do not expose one —
 * they just arrive all at once, with nothing to report in between.
 */
export async function downloadArchive(
  url: string,
  fetchImpl: typeof fetch = fetch,
  progress?: DownloadProgress,
): Promise<Uint8Array> {
  const response = await fetchImpl(url);
  if (!response.ok) {
    throw new Error(`Failed to download ${url}: ${response.status} ${response.statusText}`);
  }

  const total = contentLength(response);
  if (!response.body) {
    const data = new Uint8Array(await response.arrayBuffer());
    progress?.update(data.byteLength, data.byteLength);
    return data;
  }

  progress?.update(0, total);
  const reader = response.body.getReader();
  const chunks: Uint8Array[] = [];
  let received = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) break;
    if (!value) continue;
    chunks.push(value);
    received += value.byteLength;
    progress?.update(received, total);
  }
  // The promised total is only a promise; what actually arrived is the truth.
  progress?.update(received, received);
  return concatChunks(chunks, received);
}

/**
 * Runs a download under a progress bar, leaving the line in the right state.
 *
 * A finished bar stays on screen as the record of what was downloaded; a
 * failed one is erased, so the error that follows is not printed over a bar
 * that looks like it was nearly done.
 */
export async function withProgress<T>(
  progress: DownloadProgress | undefined,
  label: string,
  download: (bar: DownloadProgress) => Promise<T>,
): Promise<T> {
  const bar = progress ?? createDownloadProgress({ label });
  try {
    const result = await download(bar);
    bar.finish();
    return result;
  } catch (err) {
    bar.abort();
    throw err;
  }
}

/** Runs an extraction tool, failing with its own diagnostics attached. */
export async function runExtractionTool(
  command: string,
  args: string[],
  cwd: string,
): Promise<void> {
  const child = spawn(command, args, { cwd, stdio: ["ignore", "ignore", "pipe"] });
  endWithGateway(child);
  let stderr = "";
  child.stderr?.on("data", (chunk: Buffer) => {
    stderr += chunk.toString();
  });

  await new Promise<void>((resolve, reject) => {
    child.on("error", (err: Error) =>
      reject(
        new Error(
          `Could not run "${command}" to unpack the agent archive: ${err.message}. ` +
            `Install it, or install the agent yourself and pass it after --.`,
        ),
      ),
    );
    child.on("exit", (code: number | null) => {
      if (code === 0) return resolve();
      reject(new Error(`"${command}" failed to unpack the agent archive (code=${code}): ${stderr.trim()}`));
    });
  });
}

/**
 * Unpacks an archive into `dir`.
 *
 * Uses the system's own tools rather than adding archive libraries as
 * dependencies. `tar` handles the tarballs everywhere and zips on macOS and
 * Windows, where it is bsdtar; GNU tar cannot read zips, so Linux falls back
 * to `unzip`.
 */
export async function extractArchive(
  data: Uint8Array,
  kind: ArchiveKind,
  dir: string,
  cmd: string,
  platform: string = process.platform,
): Promise<void> {
  await mkdir(dir, { recursive: true });

  if (kind === "raw") {
    // No archive to unpack: the download is the executable itself.
    await writeFile(path.join(dir, path.basename(cmd)), data);
    return;
  }

  const archivePath = path.join(dir, `archive.${kind}`);
  await writeFile(archivePath, data);
  try {
    if (kind === "zip" && platform === "linux") {
      await runExtractionTool("unzip", ["-q", "-o", archivePath], dir);
    } else {
      await runExtractionTool("tar", ["-xf", archivePath], dir);
    }
  } finally {
    // Some archives say that the folder may not be changed, which it must to
    // lose the archive, and to be moved.
    if (platform !== "win32") await chmod(dir, 0o755);
    await rm(archivePath, { force: true });
  }
}

/** A registry agent not on this machine yet, met where nothing may be installed. */
export class AgentNotInstalled extends Error {
  constructor(readonly agentId: string) {
    super(`"${agentId}" is not installed on this machine yet.`);
    this.name = "AgentNotInstalled";
  }
}

export interface InstallOptions {
  agent: RegistryAgent;
  target: BinaryTarget;
  platformTarget: PlatformTarget;
  cacheDir?: string;
  /** Install an archive the registry publishes no checksum for. */
  allowUnverified?: boolean;
  fetchImpl?: typeof fetch;
  platform?: string;
  /** Where download progress is drawn; defaults to a bar on the terminal. */
  progress?: DownloadProgress;
  /** False to use only a cached install, and throw AgentNotInstalled without one. */
  install?: boolean;
}

/**
 * Makes a registry agent runnable, returning the command that launches it.
 *
 * A cached install is reused as-is; the version in the cache path means a
 * registry bump installs a fresh copy rather than reusing a stale one.
 */
export async function installBinaryAgent({
  agent,
  target,
  platformTarget,
  cacheDir,
  allowUnverified = false,
  fetchImpl = fetch,
  platform = process.platform,
  progress,
  install = true,
}: InstallOptions): Promise<LaunchSpec> {
  // The tools that unpack it, and the agent, run in other folders than this.
  cacheDir = path.resolve(cacheDir ?? defaultCacheDir(platform));
  const dir = installDir(cacheDir, agent.id, platformTarget, agent.version);
  const executable = resolveExecutable(dir, target.cmd);
  const spec: LaunchSpec = {
    command: executable,
    args: target.args ?? [],
    env: target.env,
    kind: "binary",
  };

  if (existsSync(executable)) {
    debug(`[registry] Using cached ${agent.id} ${agent.version} from ${dir}`);
    return spec;
  }
  if (!install) throw new AgentNotInstalled(agent.id);

  assertVerifiable(agent, target, allowUnverified);

  console.error(`[registry] Downloading ${agent.id} ${agent.version} from ${target.archive}`);
  const data = await withProgress(progress, `[registry] ${agent.id} ${agent.version}`, (bar) =>
    downloadArchive(target.archive, fetchImpl, bar),
  );
  assertChecksum(agent, target, data);
  if (!target.sha256) {
    console.error(
      `[registry] ⚠️  ${agent.id} publishes no checksum; installing it unverified at your request.`,
    );
  }

  // Unpack beside its place and move it there only once it is ready to run, so
  // that whatever stops this never leaves a half-installed agent to be cached.
  // Beside it, as a move from another disk is a copy, which can stop halfway.
  await sweepStaging(cacheDir, platformTarget);
  await mkdir(path.dirname(dir), { recursive: true });
  const staging = await mkdtemp(`${dir}.`);
  const done = whenGatewayEnds(() => {
    try {
      rmSync(staging, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 });
    } catch {
      // Something in it is still open, and the gateway has to go.
    }
  });
  try {
    await extractArchive(data, archiveKind(target.archive), staging, target.cmd, platform);
    const staged = resolveExecutable(staging, target.cmd);
    if (!existsSync(staged)) {
      throw new Error(
        `The archive for "${agent.id}" does not contain "${target.cmd}" where the registry says it should.`,
      );
    }
    // Archive formats do not always carry the executable bit. Windows has no
    // such bit — chmod there only toggles the read-only flag — so skip it.
    if (platform !== "win32") await chmod(staged, 0o755);
    // It counts as installed from when it is in its place, whatever happens to
    // the machine then.
    const program = await open(staged, "r+");
    await program.sync().finally(() => program.close());
    await moveInto(staging, dir, target.cmd, platform === "win32" ? 20_000 : 1_000);
  } finally {
    await removeFolder(staging);
    done();
  }
  console.error(`[registry] Installed ${agent.id} ${agent.version} to ${dir}`);
  return spec;
}

/** How old a lock is that nobody holds any more: it is needed for two renames. */
const LOCKED_MS = 10_000;
/** How old a folder is that no gateway gets an agent ready in any more. */
const ABANDONED_MS = 24 * 60 * 60 * 1000;

/**
 * Moves a staged install into the cache. Another gateway may have been faster,
 * and its agent may run already: that one stays. What is there without its
 * program, `cmd`, is no agent, and goes to `aside`.
 *
 * Tries again for `patienceMs`: another gateway may be at it, and Windows moves
 * no folder while a virus scanner reads a file in it.
 */
export async function moveInto(from: string, to: string, cmd: string, patienceMs: number): Promise<void> {
  const aside = `${to}.${path.basename(from)}.old`;
  const lock = `${to}.lock`;
  const hasProgram = () => existsSync(resolveExecutable(to, cmd));
  const works = (change: Promise<unknown>) =>
    change.then(
      () => true,
      () => false,
    );
  const until = Date.now() + patienceMs;
  for (;;) {
    let failure: unknown;
    try {
      return await rename(from, to);
    } catch (err) {
      failure = err;
    }
    if (hasProgram()) return;
    // One at a time: what is moved away must not be what another gateway has
    // put there just now.
    if (await works(mkdir(lock))) {
      if (existsSync(to) && !hasProgram()) await works(rename(to, aside));
      const moved = await works(rename(from, to));
      await works(rmdir(lock));
      if (moved || hasProgram()) return removeFolder(aside);
    } else if (await isOlder(lock, LOCKED_MS)) {
      await works(rmdir(lock));
    }
    if (Date.now() >= until) throw failure;
    await new Promise((resolve) => setTimeout(resolve, 20));
  }
}

/** Removes a folder that is not needed. That it cannot be is no failure. */
async function removeFolder(dir: string): Promise<void> {
  await rm(dir, { recursive: true, force: true, maxRetries: 5, retryDelay: 50 }).catch((err: Error) =>
    debug(`[registry] Could not remove ${dir}: ${err.message}`),
  );
}

async function isOlder(dir: string, ms: number): Promise<boolean> {
  const changed = await stat(dir).catch(() => undefined);
  return changed !== undefined && Date.now() - changed.mtimeMs > ms;
}

/** Removes what gateways left that were killed while they installed something. */
export async function sweepStaging(cacheDir: string, target: PlatformTarget): Promise<void> {
  for (const agent of await readdir(cacheDir).catch(() => [])) {
    for (const name of await readdir(path.join(cacheDir, agent)).catch(() => [])) {
      const left = path.join(cacheDir, agent, name);
      if (name.startsWith(`${target}.`) && (await isOlder(left, ABANDONED_MS))) await removeFolder(left);
    }
  }
}

export interface ResolveAgentOptions {
  id: string;
  registry: Registry;
  platformTarget: PlatformTarget | undefined;
  cacheDir?: string;
  allowUnverified?: boolean;
  fetchImpl?: typeof fetch;
  platform?: string;
  /**
   * False to run only what is already on this machine — a cached binary, a
   * package npx already holds — and throw AgentNotInstalled for anything else,
   * downloading nothing.
   */
  install?: boolean;
  /** Whether npx already holds a package, asked without installing it. */
  npxCached?: (pkg: string) => Promise<boolean>;
}

/**
 * Turns a registry id into the command that runs that agent, installing it
 * first where the only distribution is a binary.
 *
 * Package distributions are preferred over binaries: npm and PyPI verify what
 * they serve, and nothing has to be downloaded, unpacked or cached here.
 */
export async function resolveAgentLaunch({
  id,
  registry,
  platformTarget,
  cacheDir,
  allowUnverified = false,
  fetchImpl = fetch,
  platform = process.platform,
  install = true,
  npxCached = async () => false,
}: ResolveAgentOptions): Promise<LaunchSpec> {
  const agent = findAgent(registry, id);
  if (!agent) {
    throw new Error(`No agent "${id}" in the ACP registry. Run --list-agents to see what it publishes.`);
  }

  const kinds = availableKinds(agent, platformTarget);
  if (!kinds.length) {
    const published = Object.keys(agent.distribution).join(", ") || "nothing";
    throw new Error(
      `The ACP registry publishes no build of "${id}" for ${platformTarget ?? `${process.platform}/${process.arch}`} ` +
        `(it publishes: ${published}).`,
    );
  }

  if (kinds.includes("npx")) {
    const npx = agent.distribution.npx!;
    if (!install && !(await npxCached(npx.package))) throw new AgentNotInstalled(id);
    return packageLaunchSpec("npx", npx, { install });
  }
  if (kinds.includes("uvx")) return packageLaunchSpec("uvx", agent.distribution.uvx!, { install });

  return installBinaryAgent({
    agent,
    target: selectBinaryTarget(agent, platformTarget),
    platformTarget: platformTarget!,
    cacheDir,
    allowUnverified,
    fetchImpl,
    platform,
    install,
  });
}
