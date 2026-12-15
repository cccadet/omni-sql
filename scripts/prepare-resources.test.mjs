/* global process, URL */
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { assertNoDistrustedRoots, buildMcp, distrustedAliases, extract, gradleInvocation, pnpmCommand, pnpmInvocation, removeDistrustedRoots, runGradle, runPnpm, stageMacosNativeLibraries, stageMcp, stageNode, stagedSource } from "./prepare-resources.mjs";

const script = fileURLToPath(new URL("./prepare-resources.mjs", import.meta.url));

const trustedRoots = {
  "cn_emsign_root_ca__g1,o_emudhra_technologies_limited,ou_emsign_pki,c_in [jdk]": "CN=emSign Root CA - G1, O=eMudhra Technologies Limited, OU=emSign PKI, C=IN",
  "cn_emsign_ecc_root_ca__c3,o_emudhra_inc,ou_emsign_pki,c_us [jdk]": "CN=emSign ECC Root CA - C3, O=eMudhra Inc, OU=emSign PKI, C=US",
  "comodoaaaca [jdk]": "CN=AAA Certificate Services, O=Comodo CA Limited, L=Salford, ST=Greater Manchester, C=GB",
  "cn_comodo_rsa_certification_authority,o_comodo_ca_limited [jdk]": "CN=COMODO RSA Certification Authority, O=COMODO CA Limited, L=Salford, ST=Greater Manchester, C=GB",
  "cn_digicert_global_root_g2,ou_wwwdigicertcom,o_digicert_inc,c_us [jdk]": "CN=DigiCert Global Root G2, OU=www.digicert.com, O=DigiCert Inc, C=US",
};
const keystoreListing = (roots) => Object.entries(roots).map(([alias, owner]) => `Alias name: ${alias}\r\nEntry type: trustedCertEntry\r\n\r\nOwner: ${owner}\r\nIssuer: ${owner}\r\n`).join("*******************************************\r\n");
function fakeKeytool(roots, { ignoreDeletes = false } = {}) {
  const store = { ...roots }; const calls = [];
  const run = (binary, args, options) => {
    calls.push({ binary, args, options });
    if (args.includes("-delete")) { if (!ignoreDeletes) delete store[args[args.indexOf("-alias") + 1]]; return ""; }
    return keystoreListing(store);
  };
  return { store, calls, run };
}

test("selects eMudhra and Comodo AAA roots by subject, ignoring other Comodo and unrelated roots", () => {
  assert.deepEqual(distrustedAliases(keystoreListing(trustedRoots)), [
    "cn_emsign_root_ca__g1,o_emudhra_technologies_limited,ou_emsign_pki,c_in [jdk]",
    "cn_emsign_ecc_root_ca__c3,o_emudhra_inc,ou_emsign_pki,c_us [jdk]",
    "comodoaaaca [jdk]",
  ]);
});

test("removes distrusted roots from the staged JRE trust store with its own keytool", () => {
  const keytool = fakeKeytool(trustedRoots);
  const jreHome = path.join("res", "runtime", "jre");
  assert.equal(removeDistrustedRoots(jreHome, keytool.run, "win32").length, 3);
  assert.deepEqual(Object.keys(keytool.store), [
    "cn_comodo_rsa_certification_authority,o_comodo_ca_limited [jdk]",
    "cn_digicert_global_root_g2,ou_wwwdigicertcom,o_digicert_inc,c_us [jdk]",
  ]);
  for (const call of keytool.calls) {
    assert.equal(call.binary, path.join(jreHome, "bin", "keytool.exe"));
    assert.ok(call.args.includes("-cacerts"));
    assert.ok(call.args.includes("-J-Duser.language=en"));
  }
});

test("fails when a distrusted root survives deletion or validation", () => {
  assert.throws(() => removeDistrustedRoots("jre", fakeKeytool(trustedRoots, { ignoreDeletes: true }).run, "linux"), /still trusts distrusted roots: cn_emsign_root_ca__g1/);
  assert.throws(() => assertNoDistrustedRoots("jre", fakeKeytool(trustedRoots).run, "linux"), /still trusts distrusted roots/);
  assert.doesNotThrow(() => assertNoDistrustedRoots("jre", fakeKeytool({}).run, "linux"));
});

test("selects the Windows pnpm launcher", () => {
  assert.equal(pnpmCommand("win32"), "pnpm.cmd");
  assert.equal(pnpmCommand("linux"), "pnpm");
  assert.equal(pnpmCommand("darwin"), "pnpm");
});

test("builds a Windows pnpm invocation through ComSpec and preserves arguments", () => {
  assert.deepEqual(
    pnpmInvocation(["--filter", "@omni-sql/backend", "build"], "win32", { ComSpec: "C:\\Windows\\System32\\cmd.exe" }),
    {
      command: "C:\\Windows\\System32\\cmd.exe",
      args: ["/d", "/s", "/c", "pnpm.cmd", "--filter", "@omni-sql/backend", "build"],
    },
  );
});

test("executes the constructed Windows pnpm invocation", () => {
  let invocation;
  runPnpm(["--filter", "@omni-sql/backend", "build"], { cwd: "/repo" }, "win32", (command, args, options) => {
    invocation = { command, args, options };
  }, { ComSpec: "cmd.exe" });
  assert.deepEqual(invocation, {
    command: "cmd.exe",
    args: ["/d", "/s", "/c", "pnpm.cmd", "--filter", "@omni-sql/backend", "build"],
    options: { cwd: "/repo" },
  });
});

test("preserves the direct pnpm execution on Unix", () => {
  let invocation;
  runPnpm(["--filter", "@omni-sql/backend", "build"], { cwd: "/repo" }, "linux", (command, args, options) => {
    invocation = { command, args, options };
  });
  assert.deepEqual(invocation, {
    command: "pnpm",
    args: ["--filter", "@omni-sql/backend", "build"],
    options: { cwd: "/repo" },
  });
});

test("executes gradlew.bat through ComSpec on Windows and preserves arguments", () => {
  assert.deepEqual(
    gradleInvocation(["jar", "--no-daemon"], "win32", { ComSpec: "cmd.exe" }),
    { command: "cmd.exe", args: ["/d", "/s", "/c", "gradlew.bat", "jar", "--no-daemon"] },
  );

  let invocation;
  runGradle(["jar", "--no-daemon"], { cwd: "/repo/services/jvm-sidecar" }, "win32", (command, args, options) => {
    invocation = { command, args, options };
  }, { ComSpec: "cmd.exe" });
  assert.deepEqual(invocation, {
    command: "cmd.exe",
    args: ["/d", "/s", "/c", "gradlew.bat", "jar", "--no-daemon"],
    options: { cwd: "/repo/services/jvm-sidecar" },
  });
});

test("preserves ./gradlew on Unix", () => {
  assert.deepEqual(gradleInvocation(["jar"], "linux"), { command: "./gradlew", args: ["jar"] });
});

test("converts the native Tauri platform/arch environment to the resource target", () => {
  const tauriPlatform = process.platform === "win32" ? "windows" : process.platform === "darwin" ? "darwin" : "linux";
  const expected = `${tauriPlatform}-${process.arch}`;
  const output = execFileSync(process.execPath, [script, "--print-target"], {
    env: { ...process.env, TAURI_ENV_PLATFORM: tauriPlatform, TAURI_ENV_ARCH: process.arch },
    encoding: "utf8",
  });
  assert.equal(output.trim(), expected);
});

test("rejects a Tauri target that differs from the host", () => {
  const foreignPlatform = process.platform === "win32" ? "linux" : "windows";
  assert.throws(
    () => execFileSync(process.execPath, [script, "--print-target"], {
      env: { ...process.env, TAURI_ENV_PLATFORM: foreignPlatform, TAURI_ENV_ARCH: "x64" },
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }),
    (error) => error.stderr.toString().includes("does not match host target"),
  );
});

test("extracts Windows ZIPs with PowerShell paths instead of tar.exe", () => {
  const destination = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-extract-"));
  const archive = "D:\\runner\\downloads\\node.zip";
  let command;
  extract(archive, destination, "win32", (file, args) => { command = { file, args }; });
  assert.equal(command.file, "powershell.exe");
  assert.equal(command.args[0], "-NoLogo");
  assert.match(command.args[4], /Expand-Archive/);
  assert.match(command.args[4], /-LiteralPath 'D:\\runner\\downloads\\node\.zip'/);
  assert.match(command.args[4], new RegExp(`-DestinationPath '${destination.replaceAll("\\", "\\\\")}'`));
  assert.equal(command.args.length, 5);
  assert.equal(command.args[4].includes("$args"), false);
  assert.equal(command.args.includes("tar.exe"), false);
  fs.rmSync(destination, { recursive: true, force: true });
});

test("runs Windows PowerShell with its own Archive module and fails loudly", () => {
  const destination = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-extract-"));
  const saved = process.env.PSModulePath;
  process.env.PSModulePath = "C:\\Program Files\\PowerShell\\7\\Modules";
  let command;
  try {
    extract("D:\\runner\\downloads\\node.zip", destination, "win32", (file, args, options) => { command = { file, args, options }; });
  } finally {
    if (saved === undefined) delete process.env.PSModulePath; else process.env.PSModulePath = saved;
    fs.rmSync(destination, { recursive: true, force: true });
  }
  assert.equal(Object.keys(command.options.env).some((key) => key.toLowerCase() === "psmodulepath"), false);
  assert.match(command.args[4], /^\$ErrorActionPreference = 'Stop'; Expand-Archive /);
});

test("escapes Windows paths when invoking PowerShell", () => {
  const destination = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-extract-"));
  const archive = "D:\\runner\\O'Reilly\\node.zip";
  let command;
  extract(archive, destination, "win32", (file, args) => { command = { file, args }; });
  assert.equal(command.file, "powershell.exe");
  assert.match(command.args[4], /-LiteralPath 'D:\\runner\\O''Reilly\\node\.zip'/);
  fs.rmSync(destination, { recursive: true, force: true });
});

test("falls back to Windows tar when the PowerShell archive module is unavailable", () => {
  const root = path.parse(os.tmpdir()).root;
  const destination = path.join(os.tmpdir(), "omni-sql-fallback-extract");
  const archive = path.join(os.tmpdir(), "node.zip");
  const calls = [];
  extract(archive, destination, "win32", (file, args, options) => {
    calls.push({ file, args, options });
    if (file === "powershell.exe") throw new Error("archive module unavailable");
  });
  assert.equal(calls[1].file, "tar.exe");
  assert.equal(calls[1].options.cwd.toLowerCase(), root.toLowerCase());
  assert.equal(calls[1].args.some((value) => value.includes(":")), false);
  fs.rmSync(destination, { recursive: true, force: true });
});

test("stages node.exe from the Windows ZIP directory tree", () => {
  const extracted = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-node-extract-"));
  const out = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-node-output-"));
  const source = path.join(extracted, "node-v22.23.1-win-x64", "node.exe");
  fs.mkdirSync(path.dirname(source), { recursive: true });
  fs.writeFileSync(source, "windows node");

  stageNode(out, "windows-x64", extracted);

  assert.equal(fs.readFileSync(path.join(out, "runtime/node/node.exe"), "utf8"), "windows node");
  fs.rmSync(extracted, { recursive: true, force: true });
  fs.rmSync(out, { recursive: true, force: true });
});

test("fails when a Windows node.exe is absent from the extracted tree", () => {
  const extracted = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-node-extract-"));
  const out = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-node-output-"));

  assert.throws(() => stageNode(out, "windows-x64", extracted), /Node archive has no node\.exe/);
  fs.rmSync(extracted, { recursive: true, force: true });
  fs.rmSync(out, { recursive: true, force: true });
});

test("builds MCP server through its workspace package", () => {
  let invocation;
  buildMcp({ cwd: "/repo", stdio: "inherit" }, "linux", (command, args, options) => {
    invocation = { command, args, options };
  });

  assert.deepEqual(invocation, {
    command: "pnpm",
    args: ["--filter", "@omni-sql/mcp-server", "build"],
    options: { cwd: "/repo", stdio: "inherit" },
  });
});

test("requires MCP server build entry when staging", () => {
  const source = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-mcp-source-"));
  const out = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-mcp-output-"));

  assert.throws(() => stageMcp(out, source), /MCP server build did not produce/);
  assert.equal(fs.existsSync(path.join(out, "mcp-server")), false);

  fs.rmSync(source, { recursive: true, force: true });
  fs.rmSync(out, { recursive: true, force: true });
});

test("stages an existing MCP server build without invoking a package build", () => {
  const source = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-mcp-source-"));
  const out = fs.mkdtempSync(path.join(os.tmpdir(), "omni-sql-mcp-output-"));
  fs.writeFileSync(path.join(source, "index.js"), "mcp server");
  fs.writeFileSync(path.join(source, "package.json"), "{}");

  assert.equal(stageMcp(out, source), true);
  assert.equal(fs.readFileSync(path.join(out, "mcp-server/index.js"), "utf8"), "mcp server");
  assert.equal(fs.readFileSync(path.join(out, "mcp-server/package.json"), "utf8"), "{}");

  fs.rmSync(source, { recursive: true, force: true });
  fs.rmSync(out, { recursive: true, force: true });
});

test("relocates macOS native dependency chains and signs them before their loader", (t) => {
  const out = fs.mkdtempSync(path.join(os.tmpdir(), "omni-macos-libraries-"));
  t.after(() => fs.rmSync(out, { recursive: true, force: true }));
  for (const name of ["odbc.node", "libodbc.2.dylib", "libltdl.7.dylib", "index.mjs"]) fs.writeFileSync(path.join(out, name), name);
  const calls = [];
  const dependencies = {
    "odbc.node": ["/opt/homebrew/opt/unixodbc/lib/libodbc.2.dylib"],
    "libodbc.2.dylib": ["/opt/homebrew/opt/unixodbc/lib/libodbc.2.dylib", "/usr/local/opt/libtool/lib/libltdl.7.dylib"],
    "libltdl.7.dylib": ["/usr/lib/libSystem.B.dylib"],
  };
  const run = (command, args) => {
    calls.push([command, ...args]);
    if (command === "file") return path.basename(args[1]) === "index.mjs" ? "JavaScript source" : "Mach-O 64-bit";
    if (command === "otool" && args[0] === "-D") return `${args[1]}:\n${path.basename(args[1]) === "libodbc.2.dylib" ? dependencies["libodbc.2.dylib"][0] : ""}`;
    if (command === "otool") return `${args[1]}:\n${dependencies[path.basename(args[1])].map((dependency) => `\t${dependency} (compatibility version 1.0.0, current version 1.0.0)`).join("\n")}`;
    if (command === "brew") return '{"formulae":[]}';
    return "";
  };
  stageMacosNativeLibraries(out, run);
  assert.deepEqual(calls.filter(([command]) => command === "install_name_tool").sort(), [
    ["install_name_tool", "-change", "/usr/local/opt/libtool/lib/libltdl.7.dylib", "@loader_path/libltdl.7.dylib", path.join(out, "libodbc.2.dylib")],
    ["install_name_tool", "-change", "/opt/homebrew/opt/unixodbc/lib/libodbc.2.dylib", "@loader_path/libodbc.2.dylib", path.join(out, "odbc.node")],
  ].sort());
  const signed = calls.filter(([command]) => command === "codesign").map((call) => path.basename(call.at(-1)));
  assert.deepEqual(signed, ["libltdl.7.dylib", "libodbc.2.dylib", "odbc.node"]);
  assert.equal(fs.existsSync(path.join(out, "licenses/macos-odbc-LGPL-2.1.txt")), true);
  assert.throws(() => stageMacosNativeLibraries(out, (command, args) => command === "file" ? "Mach-O" : command === "otool" ? `${args[1]}:\n\t/private/unbundled.dylib (compatibility version 1.0.0)` : ""), /unexpected macOS library dependency/);
});


test("ignores the upstream install name of a renamed keyring addon, but rejects missing dependencies", (t) => {
  const out = fs.mkdtempSync(path.join(os.tmpdir(), "omni-keyring-install-name-"));
  t.after(() => fs.rmSync(out, { recursive: true, force: true }));
  const binary = path.join(out, "keyring.darwin-arm64.node");
  fs.writeFileSync(binary, "keyring");
  const installName = "/Users/runner/work/keyring-node/target/release/deps/libnapi_keyring.dylib";
  const signed = [];
  const run = (command, args) => {
    if (command === "file") return "Mach-O 64-bit";
    if (command === "otool") return args[0] === "-D" ? `${binary}:\n${installName}\n` : `${binary}:\n\t${installName} (compatibility version 0.0.0)\n\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)`;
    if (command === "codesign") signed.push(args.at(-1));
    else throw new Error(`Unexpected command: ${command}`);
    return "";
  };
  stageMacosNativeLibraries(out, run);
  assert.deepEqual(signed, [binary]);
  assert.throws(() => stageMacosNativeLibraries(out, (command, args) =>
    command === "otool" && args[0] === "-D" ? `${binary}:\n` : run(command, args)), /unexpected macOS library dependency/);
});

test("staging a native package copies its binary but not cargo's target directory or node_modules", () => {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "omni-staged-source-"));
  try {
    const pkg = path.join(root, "flight-native");
    for (const dir of ["target/release", "node_modules/dep", "src/target"]) fs.mkdirSync(path.join(pkg, dir), { recursive: true });
    for (const file of ["index.cjs", "omni-sql-flight.win32-x64.node", "target/release/big.rlib", "node_modules/dep/index.js", "src/target/kept.txt"]) fs.writeFileSync(path.join(pkg, file), "x");
    const out = path.join(root, "out");
    fs.cpSync(pkg, out, { recursive: true, filter: (source) => stagedSource(pkg, source) });
    assert.ok(fs.existsSync(path.join(out, "omni-sql-flight.win32-x64.node")));
    assert.ok(fs.existsSync(path.join(out, "src/target/kept.txt")), "only the package-root target/ is cargo output");
    assert.equal(fs.existsSync(path.join(out, "target")), false);
    assert.equal(fs.existsSync(path.join(out, "node_modules")), false);
  } finally { fs.rmSync(root, { recursive: true, force: true }); }
});