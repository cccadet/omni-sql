import { test } from "node:test";
import assert from "node:assert/strict";

process.env.OMNI_SQL_METADATA_DB ??= ":memory:";
const { handlers } = await import("./handlers.ts");

test("update.check returns newer stable GitHub release", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = (async () => new Response(JSON.stringify({
    tag_name: "v1.2.0",
    html_url: "https://github.com/cccadet/omni-sql/releases/tag/v1.2.0",
  }), { status: 200 })) as typeof fetch;
  try {
    assert.deepEqual(await handlers["update.check"]({ currentVersion: "1.1.9" }), {
      available: true,
      version: "v1.2.0",
      releaseUrl: "https://github.com/cccadet/omni-sql/releases/tag/v1.2.0",
    });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("update.check reports malformed or unavailable releases as errors", async () => {
  const originalFetch = globalThis.fetch;
  try {
    globalThis.fetch = (async () => new Response(JSON.stringify({ tag_name: "not-semver", html_url: "https://example.com" }), { status: 200 })) as typeof fetch;
    await assert.rejects(handlers["update.check"]({ currentVersion: "1.0.0" }), /unsupported release/);

    globalThis.fetch = (async () => { throw new Error("offline"); }) as typeof fetch;
    await assert.rejects(handlers["update.check"]({ currentVersion: "1.0.0" }), /offline/);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("update.check on the beta channel offers the newest release, prerelease or stable", async () => {
  const originalFetch = globalThis.fetch;
  const release = (tag: string, extra: object = {}) => ({ tag_name: tag, html_url: `https://github.com/cccadet/omni-sql/releases/tag/${tag}`, ...extra });
  let requested = "";
  globalThis.fetch = (async (url: string) => {
    requested = url;
    return new Response(JSON.stringify([
      release("v0.27.0-beta.9"),
      release("v0.27.0-beta.10"),
      release("v0.28.0-beta.1", { draft: true }),
      release("beta-channel"),
      release("v0.26.3"),
    ]), { status: 200 });
  }) as typeof fetch;
  try {
    assert.deepEqual(await handlers["update.check"]({ currentVersion: "0.26.3", channel: "beta" }), {
      available: true,
      version: "v0.27.0-beta.10",
      releaseUrl: "https://github.com/cccadet/omni-sql/releases/tag/v0.27.0-beta.10",
    });
    assert.match(requested, /\/releases\?per_page=/);
    assert.deepEqual(await handlers["update.check"]({ currentVersion: "0.27.0-beta.10", channel: "beta" }), { available: false });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test("update.check on the stable channel moves a beta build to the final release", async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = (async () => new Response(JSON.stringify({
    tag_name: "v0.27.0",
    html_url: "https://github.com/cccadet/omni-sql/releases/tag/v0.27.0",
  }), { status: 200 })) as typeof fetch;
  try {
    assert.equal((await handlers["update.check"]({ currentVersion: "0.27.0-beta.3" })).available, true);
    assert.equal((await handlers["update.check"]({ currentVersion: "0.27.1-beta.1" })).available, false);
    await assert.rejects(handlers["update.check"]({ currentVersion: "0.27.0", channel: "nightly" as never }), /stable or beta/);
  } finally {
    globalThis.fetch = originalFetch;
  }
});
