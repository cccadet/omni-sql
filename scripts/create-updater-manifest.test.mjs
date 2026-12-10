import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { createUpdaterManifest } from "./create-updater-manifest.mjs";

test("publishes distinct signed Windows, Apple Silicon and Intel updates and rejects incomplete releases", (t) => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "omni-updater-"));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const names = ["omni-sql_0.7.0_x64-setup.exe", "omni-sql_0.7.0_darwin-arm64.app.tar.gz", "omni-sql_0.7.0_darwin-x64.app.tar.gz"];
  for (const [index, name] of names.entries()) {
    fs.writeFileSync(path.join(directory, name), "installer");
    fs.writeFileSync(path.join(directory, `${name}.sig`), `signature-${index}\n`);
  }
  const manifest = createUpdaterManifest(directory, "0.7.0");
  for (const [index, platform] of ["windows-x86_64", "darwin-aarch64", "darwin-x86_64"].entries()) {
    assert.equal(manifest.platforms[platform].signature, `signature-${index}`);
    assert.equal(manifest.platforms[platform].url, `https://github.com/cccadet/omni-sql/releases/download/v0.7.0/${names[index]}`);
  }
  assert.throws(() => createUpdaterManifest(directory, "../bad"), /Expected release version/);
  fs.writeFileSync(path.join(directory, `${names[1]}.sig`), "\n");
  assert.throws(() => createUpdaterManifest(directory, "0.7.0"), /Empty updater signature/);
  fs.rmSync(path.join(directory, `${names[1]}.sig`));
  assert.throws(() => createUpdaterManifest(directory, "0.7.0"), /ENOENT/);
  fs.rmSync(path.join(directory, names[1]));
  assert.throws(() => createUpdaterManifest(directory, "0.7.0"), /Expected one updater asset for darwin-aarch64/);
});

test("a beta manifest lists only the Windows installer of that prerelease", (t) => {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "omni-updater-beta-"));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  const name = "omni-sql_0.27.0-beta.1_x64-setup.exe";
  fs.writeFileSync(path.join(directory, name), "installer");
  fs.writeFileSync(path.join(directory, `${name}.sig`), "signature\n");
  const manifest = createUpdaterManifest(directory, "0.27.0-beta.1");
  assert.deepEqual(Object.keys(manifest.platforms), ["windows-x86_64"]);
  assert.equal(manifest.platforms["windows-x86_64"].url, `https://github.com/cccadet/omni-sql/releases/download/v0.27.0-beta.1/${name}`);
  assert.throws(() => createUpdaterManifest(directory, "0.27.0-rc.1"), /Expected release version/);
  assert.throws(() => createUpdaterManifest(directory, "0.27.0"), /Expected one updater asset for darwin-aarch64/);
});
