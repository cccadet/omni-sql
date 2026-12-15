/* global process, console */
import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..");
const resources = path.join(root, "apps/desktop/src-tauri/resources");
const cache = path.join(root, ".cache/omni-sql-runtimes");

function main() {
  const manifest = JSON.parse(fs.readFileSync(path.join(resources, "runtime-manifest.json"), "utf8"));
  const targets = Object.keys(manifest.targets);
  const cliTarget = process.argv.find((arg) => arg.startsWith("--target="))?.slice(9);
  const envTarget = tauriTarget();
  if (cliTarget && envTarget && cliTarget !== envTarget) {
    fail(`--target=${cliTarget} does not match Tauri target '${envTarget}'`);
  }
  const requestedTarget = cliTarget ?? envTarget ?? hostTarget();
  const validateOnly = process.argv.includes("--validate");
  const host = hostTarget();

  if (requestedTarget !== host) {
    fail(`--target=${requestedTarget} does not match host target '${host}'; release builds are native, so prepare resources on the target platform instead`);
  }
  const target = requestedTarget;
  if (!targets.includes(target)) fail(`unsupported target '${target}'; use ${targets.join(", ")}`);
  if (process.argv.includes("--print-target")) {
    console.log(target);
    return;
  }
  const spec = manifest.targets[target];
  const output = resources;

  if (validateOnly) {
    validate(output, target);
    console.log(`[omni-sql] resource validation passed: ${target}`);
    return;
  }

  for (const generated of ["backend", "mcp-server", "runtime/node", "runtime/jre", "sidecar", "licenses"]) fs.rmSync(path.join(output, generated), { recursive: true, force: true });
  fs.mkdirSync(output, { recursive: true });
  const downloads = path.join(cache, target);
  fs.mkdirSync(downloads, { recursive: true });
  for (const kind of ["node", "jre"]) {
    const archive = path.join(downloads, spec[kind].file);
    downloadAndVerify(spec[kind], archive);
    extract(archive, path.join(downloads, `${kind}-extract`));
  }
  stageNode(output, target, path.join(downloads, "node-extract"));
  stageJre(output, target, path.join(downloads, "jre-extract"));
  for (const alias of removeDistrustedRoots(path.join(output, "runtime/jre"))) console.log(`[omni-sql] removed distrusted JRE root: ${alias}`);
  stageBackend(output);
  buildMcp({ cwd: root, stdio: "inherit" });
  stageMcp(output);
  stageSidecar(output);
  stageLicenses(output, downloads);
  if (target.startsWith("darwin")) stageMacosNativeLibraries(output);
  validate(output, target);
  console.log(`[omni-sql] prepared ${target} at ${path.relative(root, output)}`);
}

function normalizeTarget(platform, arch) {
  const normalizedPlatform = { win32: "windows", windows: "windows", darwin: "darwin", linux: "linux" }[platform];
  const normalizedArch = { x64: "x64", x86_64: "x64", amd64: "x64", arm64: "arm64", aarch64: "arm64" }[arch];
  if (!normalizedPlatform || !normalizedArch) return undefined;
  const target = `${normalizedPlatform}-${normalizedArch}`;
  return ["windows-x64", "linux-x64", "darwin-x64", "darwin-arm64"].includes(target) ? target : undefined;
}

function tauriTarget() {
  const platform = process.env.TAURI_ENV_PLATFORM;
  const arch = process.env.TAURI_ENV_ARCH;
  if (platform || arch) {
    const target = normalizeTarget(platform, arch);
    if (!target) fail(`unsupported Tauri target platform/arch '${platform ?? ""}/${arch ?? ""}'`);
    return target;
  }
  const triple = process.env.TAURI_ENV_TARGET_TRIPLE;
  if (!triple) return undefined;
  const [archPart, , platformPart] = triple.split("-");
  const target = normalizeTarget(platformPart === "pc" ? triple.split("-")[2] : platformPart, archPart);
  if (!target) fail(`unsupported Tauri target triple '${triple}'`);
  return target;
}

function hostTarget() {
  const target = normalizeTarget(process.platform, process.arch);
  if (!target) fail(`unsupported host platform/arch '${process.platform}/${process.arch}'`);
  return target;
}
export function pnpmCommand(platform = process.platform) {
  return platform === "win32" ? "pnpm.cmd" : "pnpm";
}
export function windowsCommandInvocation(command, args = [], env = process.env) {
  return {
    command: env.ComSpec ?? env.COMSPEC ?? "cmd.exe",
    args: ["/d", "/s", "/c", command, ...args],
  };
}
export function pnpmInvocation(args = [], platform = process.platform, env = process.env) {
  if (platform === "win32") return windowsCommandInvocation(pnpmCommand(platform), args, env);
  return { command: pnpmCommand(platform), args };
}
export function runPnpm(args, options = {}, platform = process.platform, run = execFileSync, env = process.env) {
  const invocation = pnpmInvocation(args, platform, env);
  return run(invocation.command, invocation.args, options);
}
export function gradleInvocation(args = ["jar"], platform = process.platform, env = process.env) {
  if (platform === "win32") return windowsCommandInvocation("gradlew.bat", args, env);
  return { command: "./gradlew", args };
}
export function runGradle(args = ["jar"], options = {}, platform = process.platform, run = execFileSync, env = process.env) {
  const invocation = gradleInvocation(args, platform, env);
  return run(invocation.command, invocation.args, options);
}
export function buildMcp(options = {}, platform = process.platform, run = execFileSync, env = process.env) {
  return runPnpm(["--filter", "@omni-sql/mcp-server", "build"], options, platform, run, env);
}
function fail(message) { throw new Error(`[omni-sql] resource preparation failed: ${message}`); }
function downloadAndVerify(item, destination) {
  if (!fs.existsSync(destination)) execFileSync(process.platform === "win32" ? "curl.exe" : "curl", ["--fail", "--location", "--retry", "3", "--output", destination, item.url], { stdio: "inherit" });
  const actual = crypto.createHash("sha256").update(fs.readFileSync(destination)).digest("hex");
  if (actual !== item.sha256) { fs.rmSync(destination, { force: true }); fail(`SHA-256 mismatch for ${item.file}: expected ${item.sha256}, got ${actual}`); }
}
export function extract(archive, destination, platform = process.platform, run = execFileSync) {
  fs.rmSync(destination, { recursive: true, force: true }); fs.mkdirSync(destination, { recursive: true });
  if (archive.endsWith(".zip")) {
    if (platform === "win32") {
      // tar.exe treats a drive-letter path as an archive/option fragment. Keep
      // native paths out of its argument parser and let PowerShell handle them.
      // Arguments after a -Command string are not reliably exposed as $args by
      // Windows PowerShell, so embed both paths as escaped PowerShell literals.
      const quote = (value) => `'${value.replaceAll("'", "''")}'`;
      // Stop turns module errors into a nonzero exit so the tar fallback runs;
      // otherwise powershell.exe exits 0 with nothing extracted.
      const command = `$ErrorActionPreference = 'Stop'; Expand-Archive -LiteralPath ${quote(archive)} -DestinationPath ${quote(destination)} -Force`;
      // A PSModulePath inherited from PowerShell 7 makes Windows PowerShell load
      // the PowerShell 7 Archive module, which fails on .NET Framework. Without
      // it, Windows PowerShell uses its own default module path.
      const env = Object.fromEntries(Object.entries(process.env).filter(([key]) => key.toLowerCase() !== "psmodulepath"));
      try {
        run("powershell.exe", ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command", command], { stdio: "inherit", env });
      } catch (powerShellError) {
        const archiveRoot = path.parse(path.resolve(archive)).root;
        const destinationRoot = path.parse(path.resolve(destination)).root;
        if (archiveRoot.toLowerCase() !== destinationRoot.toLowerCase()) throw powerShellError;
        // bsdtar bundled with Windows reads ZIP files. Run from the drive root
        // so neither argument contains a drive-letter colon.
        run("tar.exe", ["-xf", path.relative(archiveRoot, archive), "-C", path.relative(archiveRoot, destination)], { cwd: archiveRoot, stdio: "inherit" });
      }
    } else {
      run("unzip", ["-q", archive, "-d", destination], { stdio: "inherit" });
    }
  }
  else run("tar", ["-xf", archive, "-C", destination], { stdio: "inherit" });
}
function firstDirectory(dir) { const entry = fs.readdirSync(dir, { withFileTypes: true }).find((item) => item.isDirectory()); return entry ? path.join(dir, entry.name) : dir; }
export function stageNode(out, targetName, extracted) {
  const dir = path.join(out, "runtime/node"); fs.mkdirSync(dir, { recursive: true });
  const binary = targetName.startsWith("windows") ? "node.exe" : "node";
  const source = targetName.startsWith("windows")
    ? findFile(extracted, binary)
    : path.join(firstDirectory(extracted), "bin", binary);
  if (!source || !fs.existsSync(source)) fail(`Node archive has no ${binary}`);
  fs.copyFileSync(source, path.join(dir, binary)); if (binary !== "node") return;
  fs.chmodSync(path.join(dir, binary), 0o755);
}
function stageJre(out, targetName, extracted) {
  const src = firstDirectory(extracted); const home = targetName.startsWith("darwin") ? path.join(src, "Contents/Home") : src; const destination = path.join(out, "runtime/jre");
  const java = targetName.startsWith("windows") ? "java.exe" : "java"; if (!fs.existsSync(path.join(home, `bin/${java}`))) fail(`JRE archive has no bin/${java}`); fs.cpSync(home, destination, { recursive: true, dereference: true });
  if (java === "java") fs.chmodSync(path.join(destination, "bin/java"), 0o755);
}
// Trust anchors removed from the bundled JRE per the OpenJDK eMudhra advisory
// (JDK-8395690 / CVE-2026-114820). Matched by subject, not alias or version, so
// a Temurin build that still ships any of them is cleaned and validation fails
// if one survives.
export const DISTRUSTED_ROOT_OWNERS = [/\bO=eMudhra\b/i, /^CN=AAA Certificate Services, O=Comodo CA Limited\b/i];
export function distrustedAliases(listing, owners = DISTRUSTED_ROOT_OWNERS) {
  const aliases = []; let alias;
  for (const line of listing.split(/\r?\n/)) {
    const name = /^Alias name: (.*)$/.exec(line); if (name) { alias = name[1]; continue; }
    const owner = /^Owner: (.*)$/.exec(line);
    if (owner && alias !== undefined && owners.some((pattern) => pattern.test(owner[1]))) { aliases.push(alias); alias = undefined; }
  }
  return aliases;
}
function keytool(jreHome, args, run, platform) {
  const binary = path.join(jreHome, "bin", platform === "win32" ? "keytool.exe" : "keytool");
  // The staged JRE's own keytool resolves -cacerts to that JRE's trust store.
  // English locale keeps the "Alias name:"/"Owner:" labels parseable.
  return run(binary, ["-J-Duser.language=en", "-J-Duser.country=US", ...args, "-cacerts", "-storepass", "changeit"], { encoding: "utf8" });
}
export function assertNoDistrustedRoots(jreHome, run = execFileSync, platform = process.platform) {
  const remaining = distrustedAliases(keytool(jreHome, ["-list", "-v"], run, platform));
  if (remaining.length) fail(`bundled JRE still trusts distrusted roots: ${remaining.join("; ")}`);
}
export function removeDistrustedRoots(jreHome, run = execFileSync, platform = process.platform) {
  const removed = distrustedAliases(keytool(jreHome, ["-list", "-v"], run, platform));
  for (const alias of removed) keytool(jreHome, ["-delete", "-alias", alias], run, platform);
  assertNoDistrustedRoots(jreHome, run, platform);
  return removed;
}
function stageBackend(out) {
  // The Arrow Flight addon is a Rust cdylib; build it for this host before staging.
  runPnpm(["--filter", "@omni-sql/flight-native", "build"], { cwd: root, stdio: "inherit" });
  runPnpm(["--filter", "@omni-sql/backend", "build"], { cwd: root, stdio: "inherit" });
  const source = path.join(root, "packages/backend/dist"); const destination = path.join(out, "backend"); if (!fs.existsSync(path.join(source, "index.mjs"))) fail("backend build did not produce dist/index.mjs");
  fs.cpSync(source, destination, { recursive: true, dereference: true });
  const layout = JSON.parse(fs.readFileSync(path.join(source, "external-layout.json"), "utf8"));
  for (const specifier of layout.nodeModules) copyPackageTree(specifier, destination);
}
export function stageMcp(out, source = path.join(root, "packages/mcp-server/dist")) {
  const entry = path.join(source, "index.js");
  if (!fs.existsSync(entry)) fail(`MCP server build did not produce ${path.relative(root, entry)}`);
  const destination = path.join(out, "mcp-server");
  fs.cpSync(source, destination, { recursive: true, dereference: true });
  return true;
}
function packageRoot(specifier, parentSource) {
  const searchPaths = [parentSource ?? root, path.join(root, "packages/backend"), path.join(root, "packages/adapters-oracle")];
  const resolved = execFileSync(process.execPath, ["--input-type=module", "-e", `import {createRequire} from 'node:module'; console.log(createRequire(import.meta.url).resolve(${JSON.stringify(specifier)}, {paths: ${JSON.stringify(searchPaths)}}))`], { cwd: root, encoding: "utf8" }).trim();
  let current = path.dirname(resolved);
  while (current !== path.dirname(current)) { if (fs.existsSync(path.join(current, "package.json"))) return current; current = path.dirname(current); }
  fail(`cannot locate external package ${specifier}`);
}
function copyPackageTree(specifier, backendDir, destinationParent, parentSource) {
  const sourceRoot = packageRoot(specifier, parentSource); const destination = path.join(destinationParent ?? path.join(backendDir, "node_modules"), specifier);
  if (fs.existsSync(destination)) return; fs.mkdirSync(path.dirname(destination), { recursive: true });
  fs.cpSync(sourceRoot, destination, { recursive: true, dereference: true, filter: (source) => stagedSource(sourceRoot, source) });
  const packageJson = JSON.parse(fs.readFileSync(path.join(sourceRoot, "package.json"), "utf8"));
  for (const dependency of Object.keys({ ...packageJson.dependencies, ...packageJson.optionalDependencies, ...packageJson.peerDependencies })) {
    try { copyPackageTree(dependency, backendDir, path.join(destination, "node_modules"), sourceRoot); }
    catch (error) { if (!packageJson.optionalDependencies?.[dependency] && !packageJson.peerDependenciesMeta?.[dependency]?.optional) throw error; }
  }
}
// Skips dependency trees and a native package's cargo build output (target/).
export function stagedSource(sourceRoot, source) {
  return path.basename(source) !== "node_modules" && path.resolve(source) !== path.resolve(sourceRoot, "target");
}
function stageSidecar(out) {
  const cwd = path.join(root, "services/jvm-sidecar"); runGradle(["jar"], { cwd, stdio: "inherit" });
  const jar = path.join(cwd, "build/libs/omni-sql-sidecar.jar"); if (!fs.existsSync(jar)) fail(`missing sidecar JAR: ${jar}`); fs.mkdirSync(path.join(out, "sidecar"), { recursive: true }); fs.copyFileSync(jar, path.join(out, "sidecar/omni-sql-sidecar.jar"));
}
function stageLicenses(out, downloads) {
  const licenses = path.join(out, "licenses"); fs.mkdirSync(licenses, { recursive: true }); fs.copyFileSync(path.join(root, "LICENSE"), path.join(licenses, "omni-sql-LICENSE"));
  for (const [name, dir] of [["node", path.join(downloads, "node-extract")], ["jre", path.join(downloads, "jre-extract")]]) for (const file of ["LICENSE", "NOTICE", "NOTICE.txt"]) { const found = findFile(dir, file); if (found) fs.copyFileSync(found, path.join(licenses, `${name}-${file}`)); }
}
// Resource binaries are outside Tauri's sidecar/framework signing paths.
// Keep their Homebrew dependencies local and sign before Tauri seals the app.
export function stageMacosNativeLibraries(out, run = execFileSync) {
  const visited = new Set();
  let bundledLibraries = false;
  function stage(file) {
    if (visited.has(file)) return;
    visited.add(file);
    if (!run("file", ["-b", file], { encoding: "utf8" }).includes("Mach-O")) return;
    const installNames = run("otool", ["-D", file], { encoding: "utf8" }).split("\n").slice(1).map((line) => line.trim());
    const dependencies = run("otool", ["-L", file], { encoding: "utf8" }).split("\n").slice(1);
    for (const line of dependencies) {
      const dependency = line.trim().split(" (compatibility version")[0];
      if (!dependency?.startsWith("/") || dependency.startsWith("/usr/lib/") || dependency.startsWith("/System/Library/")) continue;
      // LC_ID_DYLIB can retain the upstream build path after a .dylib is renamed to .node.
      if (installNames.includes(dependency)) continue;
      if (!dependency.startsWith("/opt/homebrew/") && !dependency.startsWith("/usr/local/")) fail(`unexpected macOS library dependency: ${dependency}`);
      bundledLibraries = true;
      const destination = path.join(path.dirname(file), path.basename(dependency));
      if (!fs.existsSync(destination)) fs.copyFileSync(dependency, destination);
      run("install_name_tool", ["-change", dependency, `@loader_path/${path.basename(dependency)}`, file]);
      stage(destination);
    }
    run("codesign", ["--force", "--sign", "-", "--preserve-metadata=entitlements", file], { stdio: "inherit" });
  }
  for (const file of fs.readdirSync(out, { recursive: true })) {
    const absolute = path.join(out, file);
    if (fs.statSync(absolute).isFile()) stage(absolute);
  }
  if (bundledLibraries) {
    const licenses = path.join(out, "licenses");
    fs.mkdirSync(licenses, { recursive: true });
    fs.copyFileSync(path.join(root, "docs/licenses/LGPL-2.1.txt"), path.join(licenses, "macos-odbc-LGPL-2.1.txt"));
    fs.writeFileSync(path.join(licenses, "macos-odbc-sources.json"), run("brew", ["info", "--json=v2", "unixodbc", "libtool"], { encoding: "utf8" }));
    fs.writeFileSync(path.join(licenses, "macos-odbc-NOTICE.txt"), "Bundled unixODBC and libltdl libraries are licensed under LGPL-2.1-or-later.\nExact versions and corresponding source archive URLs are in macos-odbc-sources.json.\nOnly Mach-O loader paths and ad-hoc signatures were changed; no library source was modified.\nThese dynamically loaded libraries can be replaced with compatible builds in the app resources.\n");
  }
}
function findFile(dir, wanted) { for (const item of fs.readdirSync(dir, { withFileTypes: true })) { const p = path.join(dir, item.name); if (item.isFile() && item.name.toLowerCase() === wanted.toLowerCase()) return p; if (item.isDirectory()) { const found = findFile(p, wanted); if (found) return found; } } return undefined; }
function validate(dir, targetName) { const binary = targetName.startsWith("windows") ? "node.exe" : "node"; const java = targetName.startsWith("windows") ? "java.exe" : "java"; const required = [path.join(dir, "backend/index.mjs"), path.join(dir, "mcp-server/index.js"), path.join(dir, "mcp-server/package.json"), path.join(dir, `runtime/node/${binary}`), path.join(dir, `runtime/jre/bin/${java}`), path.join(dir, "sidecar/omni-sql-sidecar.jar"), path.join(dir, "runtime-manifest.json"), path.join(dir, "licenses"), path.join(dir, `backend/node_modules/@omni-sql/flight-native/omni-sql-flight.${{ windows: "win32", darwin: "darwin", linux: "linux" }[targetName.split("-")[0]]}-${targetName.split("-")[1]}.node`)]; for (const p of required) if (!fs.existsSync(p)) fail(`missing required resource ${path.relative(dir, p)}`); assertNoDistrustedRoots(path.join(dir, "runtime/jre")); }

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
