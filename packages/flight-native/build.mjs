/* global process, console */
// Builds the napi-rs cdylib with cargo and installs it next to index.cjs as
// omni-sql-flight.<platform>-<arch>.node (the name index.cjs loads).
import fs from "node:fs";
import path from "node:path";
import { execFileSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const dir = path.dirname(fileURLToPath(import.meta.url));
const debug = process.argv.includes("--debug");
const env = { ...process.env, CARGO_BUILD_JOBS: process.env.CARGO_BUILD_JOBS ?? "2" };
execFileSync("cargo", ["build", "--lib", ...(debug ? [] : ["--release"]), "--manifest-path", path.join(dir, "Cargo.toml")], { cwd: dir, env, stdio: "inherit" });

const targetDir = process.env.CARGO_TARGET_DIR ? path.resolve(process.env.CARGO_TARGET_DIR) : path.join(dir, "target");
const library = { win32: "omni_sql_flight.dll", darwin: "libomni_sql_flight.dylib" }[process.platform] ?? "libomni_sql_flight.so";
const built = path.join(targetDir, debug ? "debug" : "release", library);
if (!fs.existsSync(built)) throw new Error(`cargo did not produce ${built}`);
const output = path.join(dir, `omni-sql-flight.${process.platform}-${process.arch}.node`);
fs.copyFileSync(built, output);
console.log(`[omni-sql] flight-native: ${path.relative(process.cwd(), output)}`);
