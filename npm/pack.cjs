// Puts the npm packages together: one for each platform, with its program, and
// the one that people install, which starts the program of their platform.
//
//   node npm/pack.cjs <version> <programs> <packages> [<platform>...]
//
// <programs> has a file for each platform, such as acp-gateway-linux-x64 or
// acp-gateway-win32-x64.exe. Given platforms are the only ones packed.
"use strict";

const fs = require("node:fs");
const path = require("node:path");

const PLATFORMS = ["linux-x64", "linux-arm64", "darwin-arm64", "win32-x64", "win32-arm64"];

const root = path.join(__dirname, "..");
const [version, programs, packages, ...only] = process.argv.slice(2);
if (!packages || !/^\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?$/.test(version)) {
  console.error("usage: node npm/pack.cjs <version> <programs> <packages> [<platform>...]");
  process.exit(2);
}

const own = JSON.parse(fs.readFileSync(path.join(root, "package.json"), "utf8"));
const common = {
  version,
  license: "Apache-2.0",
  repository: own.repository,
  publishConfig: own.publishConfig,
};

/** Writes a package with this description, and returns its folder. */
function write(folder, description, readme) {
  const at = path.join(packages, folder);
  fs.mkdirSync(path.join(at, "bin"), { recursive: true });
  fs.writeFileSync(path.join(at, "package.json"), `${JSON.stringify(description, null, 2)}\n`);
  fs.writeFileSync(path.join(at, "README.md"), readme);
  fs.copyFileSync(path.join(root, "LICENSE"), path.join(at, "LICENSE"));
  return at;
}

for (const platform of only.length ? only : PLATFORMS) {
  const [os, cpu] = platform.split("-");
  const end = os === "win32" ? ".exe" : "";
  const name = `${own.name}-${platform}`;
  const description = {
    name,
    description: `The program of ${own.name} for ${platform}`,
    ...common,
    os: [os],
    cpu: [cpu],
    files: ["bin"],
    // Yarn would else run it from a zip file.
    preferUnplugged: true,
  };
  const readme = `# ${name}\n\nThe program of [${own.name}](https://www.npmjs.com/package/${own.name}) for ${platform}. Install that package, not this one.\n`;
  const to = path.join(write(platform, description, readme), "bin", `acp-gateway${end}`);
  fs.copyFileSync(path.join(programs, `acp-gateway-${platform}${end}`), to);
  // What carries files between machines may forget that it is a program.
  fs.chmodSync(to, 0o755);
}

const main = {
  name: own.name,
  description: own.description,
  ...common,
  keywords: own.keywords,
  bin: { "acp-gateway": "bin/acp-gateway.js" },
  files: ["bin"],
  engines: own.engines,
  optionalDependencies: Object.fromEntries(PLATFORMS.map((at) => [`${own.name}-${at}`, version])),
};
const readme = fs.readFileSync(path.join(root, "README.md"), "utf8");
fs.copyFileSync(
  path.join(__dirname, "bin", "acp-gateway.js"),
  path.join(write("main", main, readme), "bin", "acp-gateway.js"),
);
