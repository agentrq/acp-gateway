import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { moveInto } from "../agentInstall.js";

/** What another gateway does right after this one has looked at a path. */
const meanwhile = vi.hoisted(() => new Map<string, () => void>());

vi.mock("node:fs", async (importOriginal) => {
  const fs = await importOriginal<typeof import("node:fs")>();
  const look = (at: string) => {
    const found = fs.existsSync(at);
    const then = meanwhile.get(at);
    meanwhile.delete(at);
    then?.();
    return found;
  };
  return { ...fs, existsSync: look, default: { ...fs, existsSync: look } };
});

describe("gateways that install an agent at once", () => {
  let cache: string;
  beforeEach(() => {
    cache = mkdtempSync(path.join(os.tmpdir(), "acp-gateway-race-"));
  });
  afterEach(() => {
    meanwhile.clear();
    rmSync(cache, { recursive: true, force: true });
  });

  function folder(name: string, file: string): string {
    const dir = path.join(cache, name);
    mkdirSync(dir, { recursive: true });
    writeFileSync(path.join(dir, file), "");
    return dir;
  }

  it.each([
    ["the place", "x"],
    ["its program", path.join("x", "demo")],
    ["the next place, with a broken install in the first", "x-2"],
    ["the program there, with a broken install in the first", path.join("x-2", "demo")],
  ])("keep one, if another was faster after a look at %s", async (_what, looked) => {
    const from = folder("from", "demo");
    const place = looked.split(path.sep)[0];
    if (place === "x-2") folder("x", "half");
    meanwhile.set(path.join(cache, looked), () => folder(place, "demo"));
    const program = await moveInto(from, path.join(cache, "x"), "demo", 0);
    expect(program).toBe(path.join(cache, place, "demo"));
    expect(existsSync(program)).toBe(true);
    // At most the one that is this gateway's to remove is left beside it.
    const kept = readdirSync(cache).filter((name) => existsSync(path.join(cache, name, "demo")));
    expect(kept.filter((name) => name !== "from")).toEqual([place]);
  });

  it("say why, if a broken install is deleted meanwhile", async () => {
    const from = folder("from", "demo");
    const broken = folder("x", "half");
    meanwhile.set(path.join(broken, "demo"), () => rmSync(broken, { recursive: true }));
    await expect(moveInto(from, broken, "demo", 0)).rejects.toThrow(/Only broken installs/);
    // With patience it takes the place that is free now.
    folder("x", "half");
    meanwhile.set(path.join(broken, "demo"), () => rmSync(broken, { recursive: true }));
    expect(await moveInto(from, broken, "demo", 5_000)).toBe(path.join(broken, "demo"));
  });
});
