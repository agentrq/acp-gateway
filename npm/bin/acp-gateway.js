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
const DAY = 24 * 60 * 60 * 1000;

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
    return require.resolve(`${own}/bin/acp-gateway${windows ? ".exe" : ""}`);
  } catch {
    const again = forget()
      ? "Start it again: npx fetches it anew then."
      : "Install it again, and not from a node_modules folder of another machine.";
    fail(
      `npm did not install ${own}, which has the program for this machine. ${again} ` +
        "If that does not help, see whether npm is set to leave out optional packages.",
    );
  }
}

/**
 * npm takes it for a success when it could not fetch the program, and npx would
 * never try again. Without its folder it does. Says whether that is gone. With a
 * program for another machine it stays: one that shares the folder may run it.
 */
function forget() {
  const npx = /^(.*[\\/]_npx[\\/][^\\/]+)[\\/]node_modules[\\/]/.exec(__dirname);
  const scope = path.join(__dirname, "..", "..");
  const packages = Object.keys(optionalDependencies).map((own) => own.split("/")[1]);
  try {
    if (!npx || packages.some((own) => fs.existsSync(path.join(scope, own)))) return false;
    fs.rmSync(npx[1], { recursive: true });
    return true;
  } catch {
    return false;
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

const file = program();
const args = process.argv.slice(2);

// The gateway takes the place of this process, which would only need memory.
// Node cannot do that on Windows, nor before 22.15.
if (!windows && process.execve) {
  try {
    process.execve(file, [file, ...args], process.env);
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
run(windows ? [copied(file), file] : [file]);
