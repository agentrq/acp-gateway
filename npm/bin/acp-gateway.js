#!/usr/bin/env node
// Starts the gateway, a program of its own that npm installed for this machine.
"use strict";

const { spawn } = require("node:child_process");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { isatty } = require("node:tty");

const { name, version, optionalDependencies } = require("../package.json");

const windows = process.platform === "win32";
const machine = `${process.platform}-${process.arch}`;
const MINUTE = 60 * 1000;
const DAY = 24 * 60 * MINUTE;
const LOCK = "concurrency.lock";

function program() {
  const own = `${name}-${machine}`;
  if (!(own in optionalDependencies)) {
    const mac = machine === "darwin-x64";
    fail(
      `There is no acp-gateway ${mac ? "for Intel Macs" : `for ${machine}`} from version 0.6.0 on. ` +
        `The last one that runs here starts with: npx ${name}@0.5` +
        (mac ? "\nOn a Mac with Apple silicon, use a Node.js that is built for arm64." : ""),
    );
  }
  try {
    return require.resolve(`${own}/${file(machine)}`);
  } catch {
    const npx = /^(.*[\\/]_npx[\\/][^\\/]+)[\\/]node_modules[\\/]/.exec(__dirname);
    const again = npx
      ? mended(npx[1])
      : { how: "Install it again, and not from a node_modules folder of another machine." };
    if (again.program) return again.program;
    fail(
      `npm did not install ${own}, which has the program for this machine. ${again.how} ` +
        "If that does not help, see whether npm is set to leave out optional packages.",
    );
  }
}

/** The program in the package for `platform`. */
function file(platform) {
  return `bin/acp-gateway${platform.startsWith("win32") ? ".exe" : ""}`;
}

/**
 * npm takes it for a success when it could not fetch the program, and npx would
 * never try again. It does with its folder empty. With a program for another
 * machine the folder stays as it is: one that shares it may run that.
 *
 * Another npx may be installing there right now, and then has the program soon.
 */
function mended(folder) {
  const at = (platform) => path.join(__dirname, "..", "..", `acp-gateway-${platform}`);
  const has = (platform) => fs.existsSync(path.join(at(platform), file(platform)));
  const platforms = Object.keys(optionalDependencies).map((own) => own.slice(name.length + 1));
  try {
    return locked(folder, () => {
      if (has(machine)) return { program: path.join(at(machine), file(machine)) };
      if (platforms.some(has)) {
        return {
          how:
            `${folder} has the one for another kind of machine. If that still uses it, set npm_config_cache ` +
            "to a folder of this machine's own. Otherwise delete it. Then start again.",
        };
      }
      // An older npm has no lock.
      const own = fs.statSync(at(machine), { throwIfNoEntry: false });
      if (own && Date.now() - own.mtimeMs < MINUTE) {
        return { how: "It may be about to. Start it again in a minute." };
      }
      for (const entry of fs.readdirSync(folder)) {
        if (entry !== LOCK) fs.rmSync(path.join(folder, entry), { recursive: true });
      }
      return { how: "Start it again: npx fetches it anew then." };
    });
  } catch {
    return { how: `Delete ${folder} and start again.` };
  }
}

/**
 * Does `work` while no npm installs into `folder`. This is npm's own lock, which
 * it touches every second, and takes for left behind after a minute.
 */
function locked(folder, work) {
  const lock = path.join(folder, LOCK);
  const release = () => {
    try {
      fs.rmdirSync(lock);
    } catch {
      // Another one was faster, or the next start finds it left behind.
    }
  };
  for (let tries = 0; ; ) {
    try {
      fs.mkdirSync(lock);
      break;
    } catch (error) {
      // Windows gives the other two for a moment while the lock goes away.
      if (!["EEXIST", "EBUSY", "EPERM"].includes(error.code) || tries > 20) throw error;
    }
    let touched;
    try {
      touched = fs.statSync(lock).mtimeMs;
    } catch {
      // It is gone by now, or about to be.
    }
    const held = touched && Date.now() - touched < MINUTE;
    if (touched && !held) release();
    if (!held) tries += 1;
    Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 100);
  }
  try {
    return work();
  } finally {
    release();
  }
}

/**
 * Windows lets nobody replace a program that runs, so npm could not install the
 * next version as long as any gateway is up. A copy runs instead.
 */
function copied(file) {
  try {
    const base = process.env.LOCALAPPDATA || path.join(os.homedir(), "AppData", "Local");
    const folder = path.join(base, "acp-gateway", "programs");
    const to = path.join(folder, `acp-gateway-${version}.exe`);
    const wanted = fs.readFileSync(file);
    const isThere = () => {
      try {
        // Another version removes those that were not used for a day.
        fs.utimesSync(to, new Date(), new Date());
      } catch {
        // It is not there, or is not ours to change.
      }
      return fs.existsSync(to) && wanted.equals(fs.readFileSync(to));
    };
    if (!isThere()) {
      fs.mkdirSync(folder, { recursive: true });
      const part = `${to}.${process.pid}.tmp`;
      try {
        fs.writeFileSync(part, wanted, { mode: 0o755 });
        fs.renameSync(part, to);
      } catch (error) {
        fs.rmSync(part, { force: true });
        // Another one may have been faster.
        if (!isThere()) throw error;
      }
    }
    for (const other of fs.readdirSync(folder)) {
      const old = path.join(folder, other);
      try {
        if (old !== to && Date.now() - fs.statSync(old).mtimeMs > DAY) fs.unlinkSync(old);
      } catch {
        // It runs.
      }
    }
    return to;
  } catch {
    return file;
  }
}

function fail(why) {
  console.error(`[acp-gateway] ${why}`);
  process.exit(1);
}

const installed = program();
const args = process.argv.slice(2);

// The gateway takes the place of this process, which would only need memory.
// Node cannot do that on Windows, nor before 22.15.
if (!windows && process.execve) {
  try {
    process.execve(installed, [installed, ...args], process.env);
  } catch {
    // It starts beside this one then.
  }
}

// The gateway ends when this process does. Windows sees to that itself.
const env = windows ? process.env : { ...process.env, ACP_GATEWAY_SCRIPT: String(process.pid) };
let child;

/** Runs the first of these that starts. Windows may forbid programs in some folders. */
function run([file, ...others]) {
  const failed = (error) => {
    if (others.length > 0) run(others);
    else fail(`Could not start ${file}: ${error.message}`);
  };
  try {
    child = spawn(file, args, { stdio: "inherit", env });
  } catch (error) {
    return failed(error);
  }
  child.on("error", (error) => {
    // Else it runs, and could not be sent a signal.
    if (child.pid === undefined) failed(error);
  });
  child.on("exit", ended);
}

function ended(code, signal) {
  if (!signal) process.exit(code);
  process.removeAllListeners(signal);
  process.kill(process.pid, signal);
  // Should that not end it, as on Windows.
  setTimeout(() => process.exit(128 + (os.constants.signals[signal] ?? 0)), 1000);
}

for (const signal of ["SIGINT", "SIGTERM", "SIGHUP"]) {
  process.on(signal, () => {
    // Windows, and a terminal on Ctrl-C, tell the gateway too. It decides what
    // comes of it, and on Windows this would end it at once.
    if (!windows && !(signal === "SIGINT" && isatty(0))) child.kill(signal);
  });
}
run(windows ? [copied(installed), installed] : [installed]);
