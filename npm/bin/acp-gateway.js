#!/usr/bin/env node
// Starts the gateway, a program of its own that npm installed for this machine.
"use strict";

const { spawn } = require("node:child_process");
const { constants } = require("node:os");

const { name, optionalDependencies } = require("../package.json");

const windows = process.platform === "win32";
const machine = `${process.platform}-${process.arch}`;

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
    fail(
      `npm did not install ${own}, which has the program for this machine. ` +
        "Install again without --omit=optional or --no-optional, and not from a node_modules folder of another machine.",
    );
  }
}

function fail(why) {
  console.error(`[acp-gateway] ${why}`);
  process.exit(1);
}

const file = program();
const args = process.argv.slice(2);

// The gateway takes the place of this process, which would only need memory.
if (!windows && process.execve) {
  try {
    process.execve(file, [file, ...args], process.env);
  } catch {
    // It starts beside this one then.
  }
}

const child = spawn(file, args, { stdio: "inherit" });
child.on("error", (error) => fail(`Could not start ${file}: ${error.message}`));
// A terminal sends Ctrl-C to both, and the gateway decides what comes of it.
process.on("SIGINT", () => {});
for (const signal of ["SIGTERM", "SIGHUP"]) {
  process.on(signal, () => child.kill(signal));
}
child.on("exit", (code, signal) => {
  if (!signal) process.exit(code);
  process.removeAllListeners(signal);
  process.kill(process.pid, signal);
  // Should that not end it, as on Windows.
  setTimeout(() => process.exit(128 + (constants.signals[signal] ?? 0)), 1000);
});
