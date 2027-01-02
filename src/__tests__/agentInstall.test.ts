import { describe, it, expect, vi, beforeEach, afterEach } from "vitest";
import { setVerbose } from "../log.js";
import { execFileSync } from "node:child_process";
import { chmod, mkdtemp, mkdir, readdir, readFile, rm, stat, utimes, writeFile } from "node:fs/promises";
import { existsSync } from "node:fs";
import { tmpdir } from "node:os";
import * as path from "node:path";
import {
  archiveKind,
  assertChecksum,
  assertVerifiable,
  concatChunks,
  contentLength,
  defaultCacheDir,
  downloadArchive,
  extractArchive,
  installBinaryAgent,
  installDir,
  AgentNotInstalled,
  moveInto,
  sweepStaging,
  resolveAgentLaunch,
  runExtractionTool,
  resolveExecutable,
  sha256,
  withProgress,
} from "../agentInstall.js";
import type { BinaryTarget, Registry, RegistryAgent } from "../registry.js";

const agent: RegistryAgent = {
  id: "demo-acp",
  name: "Demo Agent",
  version: "1.2.3",
  description: "A demo agent",
  distribution: {},
};

/** Builds a real .tar.gz containing an executable, so extraction is exercised for real. */
async function makeTarball(cmdName: string, contents: string): Promise<Uint8Array> {
  const staging = await mkdtemp(path.join(tmpdir(), "acp-gateway-fixture-"));
  try {
    await writeFile(path.join(staging, cmdName), contents);
    const archive = path.join(staging, "out.tar.gz");
    execFileSync("tar", ["-czf", archive, "-C", staging, cmdName]);
    return new Uint8Array(await readFile(archive));
  } finally {
    await rm(staging, { recursive: true, force: true });
  }
}

function okResponse(data: Uint8Array): Response {
  return {
    ok: true,
    status: 200,
    statusText: "OK",
    arrayBuffer: async () => data.buffer.slice(data.byteOffset, data.byteOffset + data.byteLength),
  } as Response;
}

/**
 * A response that hands its body over in pieces, the way a real download
 * arrives, so progress reporting has something to report on.
 */
function streamingResponse(
  data: Uint8Array,
  chunkSize: number,
  headers: Record<string, string> = { "content-length": String(data.byteLength) },
): Response {
  const pieces: (Uint8Array | undefined)[] = [];
  for (let offset = 0; offset < data.byteLength; offset += chunkSize) {
    pieces.push(data.slice(offset, offset + chunkSize));
  }
  let index = 0;
  return {
    ok: true,
    status: 200,
    statusText: "OK",
    headers: { get: (name: string) => headers[name.toLowerCase()] ?? null },
    body: {
      getReader: () => ({
        read: async () =>
          index < pieces.length ? { done: false, value: pieces[index++] } : { done: true },
      }),
    },
  } as unknown as Response;
}

/** A progress bar that records what it was told, standing in for the terminal one. */
function recordingProgress() {
  const updates: [number, number | undefined][] = [];
  return {
    updates,
    finished: 0,
    aborted: 0,
    update(received: number, total?: number) {
      updates.push([received, total]);
    },
    finish() {
      this.finished += 1;
    },
    abort() {
      this.aborted += 1;
    },
  };
}

describe("agentInstall", () => {
  afterEach(() => setVerbose(false));
  let cacheDir: string;
  let errorSpy: any;

  beforeEach(async () => {
    cacheDir = await mkdtemp(path.join(tmpdir(), "acp-gateway-cache-"));
    errorSpy = vi.spyOn(console, "error").mockImplementation(() => {});
  });

  afterEach(async () => {
    errorSpy.mockRestore();
    await rm(cacheDir, { recursive: true, force: true });
  });

  describe("defaultCacheDir", () => {
    it("uses XDG_CACHE_HOME where it is set", () => {
      expect(defaultCacheDir("linux", { XDG_CACHE_HOME: "/xdg" })).toBe(
        path.join("/xdg", "acp-gateway", "agents"),
      );
    });

    it("falls back to the per-user cache on macOS and Linux", () => {
      expect(defaultCacheDir("darwin", {})).toMatch(/\.cache[\\/]acp-gateway[\\/]agents$/);
    });

    it("uses LOCALAPPDATA on Windows", () => {
      expect(defaultCacheDir("win32", { LOCALAPPDATA: "C:\\Users\\me\\AppData\\Local" })).toBe(
        path.join("C:\\Users\\me\\AppData\\Local", "acp-gateway", "agents"),
      );
      expect(defaultCacheDir("win32", {})).toMatch(/AppData[\\/]Local[\\/]acp-gateway/);
    });
  });

  describe("archiveKind", () => {
    it("recognises every format the registry allows", () => {
      expect(archiveKind("https://x/y.zip")).toBe("zip");
      expect(archiveKind("https://x/y.tar.gz")).toBe("tar.gz");
      expect(archiveKind("https://x/y.tgz")).toBe("tar.gz");
      expect(archiveKind("https://x/y.tar.bz2")).toBe("tar.bz2");
      expect(archiveKind("https://x/y.tbz2")).toBe("tar.bz2");
    });

    it("ignores query strings and fragments", () => {
      expect(archiveKind("https://x/y.ZIP?token=abc#frag")).toBe("zip");
    });

    it("treats anything else as a raw executable", () => {
      expect(archiveKind("https://x/agent-darwin-arm64")).toBe("raw");
    });
  });

  describe("installDir", () => {
    it("keeps each version and platform apart", () => {
      expect(installDir("/cache", "demo", "darwin-aarch64", "1.2.3")).toBe(
        path.join("/cache", "demo@1.2.3", "darwin-aarch64"),
      );
    });

    it.each([["../x", "1"], ["x", "1/../y@3"], ["x", "1\\2"]])("refuses %s@%s, which leads elsewhere", (id, version) => {
      expect(() => installDir("/cache", id, "darwin-aarch64", version)).toThrow(/no name for a folder/);
    });
  });

  describe("resolveExecutable", () => {
    it("resolves the registry's cmd inside the install directory", () => {
      expect(resolveExecutable("/cache/demo", "./bin/agent")).toBe(
        path.resolve("/cache/demo/bin/agent"),
      );
    });

    it("refuses a cmd that climbs out of the install directory", () => {
      expect(() => resolveExecutable("/cache/demo", "../../../usr/bin/curl")).toThrow(
        /points outside its install directory/,
      );
    });
  });

  describe("assertVerifiable", () => {
    const unverifiable: BinaryTarget = { archive: "https://x/y.zip", cmd: "./demo" };

    it("refuses an archive the registry publishes no checksum for", () => {
      expect(() => assertVerifiable(agent, unverifiable, false)).toThrow(
        /publishes no sha256 for "demo-acp".*--allow-unverified-agent/s,
      );
    });

    it("allows it once the user has explicitly opted in", () => {
      expect(() => assertVerifiable(agent, unverifiable, true)).not.toThrow();
    });

    it("allows an archive that does publish a checksum", () => {
      expect(() =>
        assertVerifiable(agent, { ...unverifiable, sha256: "a".repeat(64) }, false),
      ).not.toThrow();
    });
  });

  describe("assertChecksum", () => {
    const data = new Uint8Array([1, 2, 3]);

    it("accepts a download that matches, whatever the case", () => {
      const digest = sha256(data);
      expect(() =>
        assertChecksum(agent, { archive: "https://x/y", cmd: "./d", sha256: digest.toUpperCase() }, data),
      ).not.toThrow();
    });

    it("refuses a download that does not match", () => {
      expect(() =>
        assertChecksum(agent, { archive: "https://x/y?key=secret", cmd: "./d", sha256: "b".repeat(64) }, data),
      ).toThrow(/^Checksum mismatch for "demo-acp": the registry expects b+ but https:\/\/x\/y produced /);
    });

    it("has nothing to check when the registry publishes no checksum", () => {
      expect(() => assertChecksum(agent, { archive: "https://x/y", cmd: "./d" }, data)).not.toThrow();
    });
  });

  describe("downloadArchive", () => {
    it("returns the bytes", async () => {
      const data = new Uint8Array([9, 8, 7]);
      const fetchImpl = vi.fn().mockResolvedValue(okResponse(data));

      expect(await downloadArchive("https://x/y.zip", fetchImpl as any)).toEqual(data);
    });

    it("reports a failed download", async () => {
      const fetchImpl = vi
        .fn()
        .mockResolvedValue({ ok: false, status: 403, statusText: "Forbidden" });

      await expect(downloadArchive("https://x/y.zip", fetchImpl as any)).rejects.toThrow(
        /Failed to download https:\/\/x\/y.zip: 403 Forbidden/,
      );
      // Nor is what signs in at it shown.
      await expect(downloadArchive("https://x/y.zip?key=secret", fetchImpl as any)).rejects.toThrow(
        "Failed to download https://x/y.zip: 403 Forbidden",
      );
      await expect(downloadArchive("https://me:pw@x/y.zip")).rejects.toThrow(/credentials: https:\/\/x\/y\.zip$/);
    });

    it("reassembles a body that arrives in pieces", async () => {
      const data = new Uint8Array([1, 2, 3, 4, 5, 6, 7]);
      const fetchImpl = vi.fn().mockResolvedValue(streamingResponse(data, 3));

      expect(await downloadArchive("https://x/y.zip", fetchImpl as any)).toEqual(data);
    });

    it("reports each chunk as it lands, against the promised total", async () => {
      const data = new Uint8Array(10);
      const fetchImpl = vi.fn().mockResolvedValue(streamingResponse(data, 4));
      const progress = recordingProgress();

      await downloadArchive("https://x/y.zip", fetchImpl as any, progress);

      expect(progress.updates).toEqual([
        [0, 10],
        [4, 10],
        [8, 10],
        [10, 10],
        [10, 10],
      ]);
    });

    it("reports bytes with no total when the server sends no content-length", async () => {
      const data = new Uint8Array(6);
      const fetchImpl = vi.fn().mockResolvedValue(streamingResponse(data, 6, {}));
      const progress = recordingProgress();

      await downloadArchive("https://x/y.zip", fetchImpl as any, progress);

      expect(progress.updates[0]).toEqual([0, undefined]);
      expect(progress.updates.at(-1)).toEqual([6, 6]);
    });

    it("trusts what arrived over what was promised", async () => {
      // A server may promise more than it delivers; the bar should not be left
      // stuck at 90% because of it.
      const data = new Uint8Array(9);
      const fetchImpl = vi
        .fn()
        .mockResolvedValue(streamingResponse(data, 9, { "content-length": "10" }));
      const progress = recordingProgress();

      await downloadArchive("https://x/y.zip", fetchImpl as any, progress);

      expect(progress.updates.at(-1)).toEqual([9, 9]);
    });

    it("skips an empty chunk rather than counting it as the end", async () => {
      const response = streamingResponse(new Uint8Array([1, 2]), 1);
      const reader = response.body!.getReader();
      let call = 0;
      vi.spyOn(response.body!, "getReader").mockReturnValue({
        read: async () => (call++ === 0 ? { done: false, value: undefined } : reader.read()),
      } as any);
      const fetchImpl = vi.fn().mockResolvedValue(response);

      expect(await downloadArchive("https://x/y.zip", fetchImpl as any)).toEqual(
        new Uint8Array([1, 2]),
      );
    });

    it("reports the whole body at once when the response exposes no stream", async () => {
      const data = new Uint8Array([4, 5]);
      const fetchImpl = vi.fn().mockResolvedValue(okResponse(data));
      const progress = recordingProgress();

      expect(await downloadArchive("https://x/y.zip", fetchImpl as any, progress)).toEqual(data);
      expect(progress.updates).toEqual([[2, 2]]);
    });
  });

  describe("contentLength", () => {
    const withHeader = (value: string | null) =>
      ({ headers: { get: () => value } }) as unknown as Response;

    it("reads the size the server promised", () => {
      expect(contentLength(withHeader("1024"))).toBe(1024);
    });

    it("has no total for a response that does not promise one", () => {
      expect(contentLength(withHeader(null))).toBeUndefined();
      expect(contentLength({} as Response)).toBeUndefined();
    });

    it("ignores a header that is not a usable size", () => {
      expect(contentLength(withHeader("0"))).toBeUndefined();
      expect(contentLength(withHeader("-5"))).toBeUndefined();
      expect(contentLength(withHeader("banana"))).toBeUndefined();
    });
  });

  describe("concatChunks", () => {
    it("joins the pieces back into one buffer", () => {
      expect(concatChunks([new Uint8Array([1, 2]), new Uint8Array([3])], 3)).toEqual(
        new Uint8Array([1, 2, 3]),
      );
    });

    it("has nothing to join for an empty download", () => {
      expect(concatChunks([], 0)).toEqual(new Uint8Array(0));
    });
  });

  describe("withProgress", () => {
    it("leaves a finished bar on screen and returns the download", async () => {
      const progress = recordingProgress();

      const result = await withProgress(progress, "dl", async (bar) => {
        bar.update(1, 1);
        return "downloaded";
      });

      expect(result).toBe("downloaded");
      expect(progress.finished).toBe(1);
      expect(progress.aborted).toBe(0);
    });

    it("erases the bar and rethrows when the download fails", async () => {
      const progress = recordingProgress();

      await expect(
        withProgress(progress, "dl", async () => {
          throw new Error("connection reset");
        }),
      ).rejects.toThrow(/connection reset/);
      expect(progress.aborted).toBe(1);
      expect(progress.finished).toBe(0);
    });

    it("makes its own bar when none was supplied", async () => {
      const original = process.stderr.isTTY;
      try {
        // Not a terminal, so the bar it builds draws nothing into the test output.
        process.stderr.isTTY = false;
        await expect(withProgress(undefined, "dl", async () => "ok")).resolves.toBe("ok");
      } finally {
        process.stderr.isTTY = original;
      }
    });
  });

  describe("extractArchive", () => {
    it("writes a raw download straight out as the executable", async () => {
      const dir = path.join(cacheDir, "raw");
      await extractArchive(new Uint8Array([1, 2]), "raw", dir, "./demo-agent");

      expect(await readFile(path.join(dir, "demo-agent"))).toEqual(Buffer.from([1, 2]));
    });

    it("unpacks a real tarball and removes the archive afterwards", async () => {
      const tarball = await makeTarball("demo", "#!/bin/sh\necho hi\n");
      const dir = path.join(cacheDir, "tar");

      await extractArchive(tarball, "tar.gz", dir, "./demo");

      expect(await readFile(path.join(dir, "demo"), "utf8")).toContain("echo hi");
      expect(existsSync(path.join(dir, "archive.tar.gz"))).toBe(false);
    });

    it("uses unzip for zips on Linux, where tar cannot read them", async () => {
      const dir = path.join(cacheDir, "zip");
      // `unzip` is not guaranteed on every machine, so assert on the failure
      // message rather than on a successful extraction.
      await expect(
        extractArchive(new Uint8Array([1]), "zip", dir, "./demo", "linux"),
      ).rejects.toThrow(/unzip/);
    });

    it("reports an extraction tool that is not installed", async () => {
      await expect(
        runExtractionTool("acp-gateway-no-such-tool", [], cacheDir),
      ).rejects.toThrow(/Could not run "acp-gateway-no-such-tool" to unpack the agent archive/);
    });

    it("reports a corrupt archive with the tool's own diagnostics", async () => {
      const dir = path.join(cacheDir, "bad");
      await expect(
        extractArchive(new Uint8Array([1, 2, 3]), "tar.gz", dir, "./demo", "darwin"),
      ).rejects.toThrow(/failed to unpack the agent archive/);
    });
  });

  describe("moveInto", () => {
    async function folder(name: string, file: string, text = ""): Promise<string> {
      const dir = path.join(cacheDir, name);
      await mkdir(dir, { recursive: true });
      await writeFile(path.join(dir, file), text);
      return dir;
    }

    it("goes beside what has no program, and keeps what another gateway installed", async () => {
      const to = await folder("x", "half");
      for (const name of ["first", "second"]) {
        const program = await moveInto(await folder(name, "demo"), to, "./demo", 0);
        expect(program).toBe(path.join(cacheDir, "x-2", "demo"));
      }
      // The one that was not needed is its caller's to remove.
      expect((await readdir(cacheDir)).sort()).toEqual(["second", "x", "x-2"]);
      expect(existsSync(path.join(to, "half"))).toBe(true);
    });

    it("says so when no place is left", async () => {
      const from = await folder("from", "demo");
      for (const name of ["x", ...[2, 3, 4, 5, 6, 7, 8, 9].map((n) => `x-${n}`)]) await folder(name, "half");
      await expect(moveInto(from, path.join(cacheDir, "x"), "demo", 0)).rejects.toThrow(/Only broken installs/);
    });

    it("tries again for a while, and then says why it cannot", async () => {
      const from = await folder("from", "demo");
      const to = path.join(cacheDir, "missing", "x");
      await expect(moveInto(from, to, "demo", 0)).rejects.toThrow(/ENOENT/);
      const moving = moveInto(from, to, "demo", 5_000);
      await new Promise((resolve) => setTimeout(resolve, 50));
      await mkdir(path.dirname(to));
      expect(existsSync(await moving)).toBe(true);
    });
  });

  it("takes a warning of unzip for no failure, and of no other tool", async () => {
    const bin = path.join(cacheDir, "bin");
    await mkdir(bin);
    for (const tool of ["unzip", "other"]) {
      await writeFile(path.join(bin, tool), "#!/bin/sh\nexit 1\n", { mode: 0o755 });
    }
    vi.stubEnv("PATH", `${bin}:${process.env.PATH}`);
    await runExtractionTool("unzip", [], cacheDir);
    await expect(runExtractionTool("other", [], cacheDir)).rejects.toThrow(/code=1/);
    vi.unstubAllEnvs();
  });

  it("removes what was left long ago, and nothing else", async () => {
    const at = (name: string) => path.join(cacheDir, "x@1", name);
    const before = new Date(Date.now() - 48 * 60 * 60 * 1000);
    for (const name of ["linux-x86_64", "linux-x86_64.old", "linux-x86_64.new", "darwin-aarch64.old"]) {
      await mkdir(at(name), { recursive: true });
    }
    const makeOld = async () => {
      for (const name of ["linux-x86_64", "linux-x86_64.old", "darwin-aarch64.old"]) await utimes(at(name), before, before);
    };
    await makeOld();
    await writeFile(path.join(cacheDir, "a file"), "");
    await sweepStaging(path.join(cacheDir, "missing"), "linux-x86_64");
    // One that may be listed and not entered is none of ours.
    const closed = path.join(cacheDir, "closed");
    await mkdir(path.join(closed, "linux-x86_64.old"), { recursive: true });
    await chmod(closed, 0o444);
    await sweepStaging(cacheDir, "linux-x86_64");
    await chmod(closed, 0o755);
    expect(existsSync(path.join(closed, "linux-x86_64.old"))).toBe(true);
    // One that cannot be removed is no failure.
    const stuck = at("darwin-aarch64.old");
    await writeFile(path.join(stuck, "file"), "");
    await utimes(stuck, before, before);
    await chmod(stuck, 0o555);
    await sweepStaging(cacheDir, "darwin-aarch64");
    await chmod(stuck, 0o755);
    await sweepStaging(cacheDir, "linux-x86_64");
    expect((await readdir(path.join(cacheDir, "x@1"))).sort()).toEqual([
      "darwin-aarch64.old",
      "linux-x86_64",
      "linux-x86_64.new",
    ]);
  });

  describe("installBinaryAgent", () => {
    async function install(overrides: Record<string, any> = {}) {
      const tarball = await makeTarball("demo", "#!/bin/sh\nexit 0\n");
      const target: BinaryTarget = {
        archive: "https://example.com/demo.tar.gz",
        sha256: sha256(tarball),
        cmd: "./demo",
        args: ["--acp"],
        ...overrides.target,
      };
      // Chunked, so an install exercises the streaming download for real.
      const fetchImpl = vi.fn().mockResolvedValue(streamingResponse(tarball, 64));
      const progress = recordingProgress();
      const spec = await installBinaryAgent({
        agent,
        target,
        platformTarget: "darwin-aarch64",
        cacheDir,
        fetchImpl: fetchImpl as any,
        platform: "darwin",
        progress,
        ...overrides.options,
      });
      return { spec, fetchImpl, tarball, progress };
    }

    it("downloads, verifies, unpacks and makes the agent executable", async () => {
      const { spec } = await install();

      expect(spec).toEqual({
        command: path.join(cacheDir, "demo-acp@1.2.3", "darwin-aarch64", "demo"),
        args: ["--acp"],
        env: undefined,
        kind: "binary",
      });
      expect(existsSync(spec.command)).toBe(true);
      expect(await readdir(path.join(cacheDir, "demo-acp@1.2.3"))).toEqual(["darwin-aarch64"]);
      // 0o111 — executable by someone.
      expect((await stat(spec.command)).mode & 0o111).toBeGreaterThan(0);
    });

    it("shows the download's progress and finishes the bar", async () => {
      const { progress, tarball } = await install();

      expect(progress.updates.length).toBeGreaterThan(1);
      expect(progress.updates[0]).toEqual([0, tarball.byteLength]);
      expect(progress.updates.at(-1)).toEqual([tarball.byteLength, tarball.byteLength]);
      expect(progress.finished).toBe(1);
      expect(progress.aborted).toBe(0);
    });

    it("erases the bar when the download fails partway", async () => {
      const progress = recordingProgress();
      const fetchImpl = vi.fn().mockResolvedValue({
        ok: false,
        status: 500,
        statusText: "Server Error",
      });

      await expect(
        installBinaryAgent({
          agent,
          target: { archive: "https://x/y.tar.gz", sha256: "a".repeat(64), cmd: "./demo" },
          platformTarget: "darwin-aarch64",
          cacheDir,
          fetchImpl: fetchImpl as any,
          platform: "darwin",
          progress,
        }),
      ).rejects.toThrow(/Failed to download/);
      expect(progress.aborted).toBe(1);
      expect(progress.finished).toBe(0);
    });

    it.each([false, true])("takes its unfinished folder away when told to end (in use: %s)", async (inUse) => {
      const kill = vi.spyOn(process, "kill").mockReturnValue(true);
      const beside = path.join(cacheDir, "demo-acp@1.2.3");
      const tarball = await makeTarball("demo", "");
      const progress = recordingProgress();
      // The download is done, and what follows begins.
      progress.finish = () => {
        void (async () => {
          while (!existsSync(beside) || (await readdir(beside)).length === 0) await new Promise(setImmediate);
          const [staging] = await readdir(beside);
          if (inUse) await chmod(beside, 0o555);
          process.emit("SIGTERM", "SIGTERM");
          left = existsSync(path.join(beside, staging));
          await chmod(beside, 0o755);
        })();
      };
      let left: boolean | undefined;
      const target = { archive: "https://x/demo.tar.gz", sha256: sha256(tarball), cmd: "./demo" };
      await installBinaryAgent({
        agent,
        target,
        platformTarget: "darwin-aarch64",
        cacheDir,
        fetchImpl: vi.fn().mockResolvedValue(okResponse(tarball)) as any,
        platform: "darwin",
        progress,
      }).catch(() => undefined);
      await vi.waitFor(() => expect(left).toBe(inUse));
      expect(kill).toHaveBeenCalledWith(process.pid, "SIGTERM");
      kill.mockRestore();
    });

    it("draws no bar for a cached install, which downloads nothing", async () => {
      await install();
      const { progress } = await install();

      expect(progress.updates).toEqual([]);
      expect(progress.finished).toBe(0);
    });

    it("skips the executable bit on Windows, which has none", async () => {
      const { spec } = await install({ options: { platform: "win32" } });

      expect(existsSync(spec.command)).toBe(true);
    });

    it("reuses a cached install instead of downloading again", async () => {
      setVerbose(true);
      await install();
      const { fetchImpl } = await install();

      expect(fetchImpl).not.toHaveBeenCalled();
      expect(errorSpy.mock.calls.flat().join("\n")).toContain("Using cached demo-acp 1.2.3");
    });

    it("refuses an archive with no published checksum", async () => {
      await expect(install({ target: { sha256: undefined } })).rejects.toThrow(
        /publishes no sha256/,
      );
    });

    it("installs an unverified archive when explicitly allowed, and says so", async () => {
      const { spec } = await install({
        target: { sha256: undefined },
        options: { allowUnverified: true },
      });

      expect(existsSync(spec.command)).toBe(true);
      expect(errorSpy.mock.calls.flat().join("\n")).toContain("publishes no checksum");
    });

    it("refuses a download that does not match the checksum", async () => {
      await expect(install({ target: { sha256: "c".repeat(64) } })).rejects.toThrow(
        /Checksum mismatch/,
      );
    });

    it("leaves nothing cached when the archive lacks the promised command", async () => {
      await expect(install({ target: { cmd: "./not-in-archive" } })).rejects.toThrow(
        /does not contain "\.\/not-in-archive"/,
      );
      expect(existsSync(installDir(cacheDir, agent.id, "darwin-aarch64", agent.version))).toBe(
        false,
      );
    });
  });

  describe("resolveAgentLaunch", () => {
    const gemini: RegistryAgent = {
      id: "gemini",
      name: "Gemini CLI",
      version: "0.58.0",
      description: "Google's CLI",
      distribution: { npx: { package: "@google/gemini-cli@0.58.0", args: ["--acp"] } },
    };
    const pyAgent: RegistryAgent = {
      id: "fast-agent",
      name: "fast-agent",
      version: "1.0.0",
      description: "A Python agent",
      distribution: { uvx: { package: "fast-agent-mcp" } },
    };
    const binaryOnly: RegistryAgent = {
      ...agent,
      distribution: {
        binary: {
          "linux-x86_64": { archive: "https://x/y.tar.gz", sha256: "a".repeat(64), cmd: "./demo" },
        },
      },
    };
    const registry: Registry = {
      version: "1.0.0",
      agents: [gemini, pyAgent, binaryOnly],
    };

    it("runs npm-distributed agents through npx without downloading anything", async () => {
      const fetchImpl = vi.fn();
      const spec = await resolveAgentLaunch({
        id: "gemini",
        registry,
        platformTarget: "darwin-aarch64",
        fetchImpl: fetchImpl as any,
      });

      expect(spec).toEqual({
        command: "npx",
        args: ["-y", "@google/gemini-cli@0.58.0", "--acp"],
        env: undefined,
        kind: "npx",
      });
      expect(fetchImpl).not.toHaveBeenCalled();
    });

    it("names the runner plainly on Windows, leaving the suffix to be resolved", async () => {
      // What npx is called on disk varies by how node was installed, so the
      // gateway looks it up along PATH when it spawns rather than here.
      const spec = await resolveAgentLaunch({
        id: "gemini",
        registry,
        platformTarget: "windows-x86_64",
        platform: "win32",
      });

      expect(spec.command).toBe("npx");
    });

    it("runs PyPI-distributed agents through uvx", async () => {
      const spec = await resolveAgentLaunch({
        id: "fast-agent",
        registry,
        platformTarget: "linux-x86_64",
      });

      expect(spec).toEqual({
        command: "uvx",
        args: ["fast-agent-mcp"],
        env: undefined,
        kind: "uvx",
      });
    });

    it("installs the binary when that is the only distribution", async () => {
      const tarball = await makeTarball("demo", "#!/bin/sh\nexit 0\n");
      const registryWithDigest: Registry = {
        version: "1.0.0",
        agents: [
          {
            ...binaryOnly,
            distribution: {
              binary: {
                "linux-x86_64": {
                  archive: "https://x/y.tar.gz",
                  sha256: sha256(tarball),
                  cmd: "./demo",
                },
              },
            },
          },
        ],
      };
      const fetchImpl = vi.fn().mockResolvedValue(okResponse(tarball));

      const spec = await resolveAgentLaunch({
        id: "demo-acp",
        registry: registryWithDigest,
        platformTarget: "linux-x86_64",
        cacheDir,
        fetchImpl: fetchImpl as any,
        platform: "linux",
      });

      expect(spec.kind).toBe("binary");
      expect(existsSync(spec.command)).toBe(true);
    });

    describe("where nothing may be installed", () => {
      it("runs an npm agent npx already holds, with --no so npx installs nothing", async () => {
        const npxCached = vi.fn().mockResolvedValue(true);
        const spec = await resolveAgentLaunch({
          id: "gemini",
          registry,
          platformTarget: "darwin-aarch64",
          install: false,
          npxCached,
        });

        expect(npxCached).toHaveBeenCalledWith("@google/gemini-cli@0.58.0");
        expect(spec.args).toEqual(["--no", "@google/gemini-cli@0.58.0", "--acp"]);
      });

      it("refuses an npm agent npx does not hold", async () => {
        await expect(
          resolveAgentLaunch({
            id: "gemini",
            registry,
            platformTarget: "darwin-aarch64",
            install: false,
            npxCached: vi.fn().mockResolvedValue(false),
          }),
        ).rejects.toBeInstanceOf(AgentNotInstalled);
      });

      it("counts nothing as installed when it cannot ask npx", async () => {
        await expect(
          resolveAgentLaunch({ id: "gemini", registry, platformTarget: "darwin-aarch64", install: false }),
        ).rejects.toThrow(/"gemini" is not installed on this machine yet/);
      });

      it("runs a PyPI agent offline, so uvx fetches nothing", async () => {
        const spec = await resolveAgentLaunch({
          id: "fast-agent",
          registry,
          platformTarget: "linux-x86_64",
          install: false,
        });

        expect(spec.args).toEqual(["--offline", "fast-agent-mcp"]);
      });

      it("refuses a binary agent that is not in the cache, downloading nothing", async () => {
        const fetchImpl = vi.fn();
        await expect(
          resolveAgentLaunch({
            id: "demo-acp",
            registry,
            platformTarget: "linux-x86_64",
            cacheDir,
            fetchImpl: fetchImpl as any,
            install: false,
          }),
        ).rejects.toBeInstanceOf(AgentNotInstalled);
        expect(fetchImpl).not.toHaveBeenCalled();
      });

      it("runs a binary agent from the cache", async () => {
        const dir = installDir(cacheDir, "demo-acp", "linux-x86_64", agent.version);
        await mkdir(dir, { recursive: true });
        await writeFile(path.join(dir, "demo"), "#!/bin/sh\nexit 0\n");

        const spec = await resolveAgentLaunch({
          id: "demo-acp",
          registry,
          platformTarget: "linux-x86_64",
          cacheDir,
          install: false,
        });

        expect(spec.command).toBe(path.join(dir, "demo"));
      });
    });

    it("reports an id the registry does not list", async () => {
      await expect(
        resolveAgentLaunch({ id: "nope", registry, platformTarget: "linux-x86_64" }),
      ).rejects.toThrow(/No agent "nope" in the ACP registry/);
    });

    it("reports an agent that has no build for this machine", async () => {
      await expect(
        resolveAgentLaunch({ id: "demo-acp", registry, platformTarget: "windows-aarch64" }),
      ).rejects.toThrow(/publishes no build of "demo-acp" for windows-aarch64 \(it publishes: binary\)/);
    });

    it("says so when an agent publishes no distribution at all", async () => {
      const empty: Registry = {
        version: "1.0.0",
        agents: [{ ...agent, distribution: {} }],
      };

      await expect(
        resolveAgentLaunch({ id: "demo-acp", registry: empty, platformTarget: "linux-x86_64" }),
      ).rejects.toThrow(/it publishes: nothing/);
    });

    it("reports an unsupported platform by name", async () => {
      await expect(
        resolveAgentLaunch({ id: "demo-acp", registry, platformTarget: undefined }),
      ).rejects.toThrow(/publishes no build of "demo-acp" for/);
    });
  });
});
