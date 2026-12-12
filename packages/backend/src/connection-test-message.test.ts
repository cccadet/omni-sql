import { test } from "node:test";
import assert from "node:assert/strict";
import { safeTestFailureMessage } from "./handlers.ts";

test("connection test failures keep the reason without credentials or control characters", () => {
  assert.equal(safeTestFailureMessage(undefined), "Connection test failed");
  assert.equal(safeTestFailureMessage("  \nsecond line"), "Connection test failed");
  assert.equal(
    safeTestFailureMessage("Access denied for user 'omni'@'10.0.0.1' (using password: YES)\nstack"),
    "Connection test failed: Access denied for user 'omni'@'10.0.0.1' (using password: YES)",
  );
  assert.equal(
    safeTestFailureMessage("connect postgres://omni:hunter2@db/x failed; Password=hunter2;Token=abc"),
    "Connection test failed: connect postgres://omni:***@db/x failed; Password=***;Token=***",
  );
  assert.equal(safeTestFailureMessage("bad\u0007bell"), "Connection test failed: badbell");
  const long = safeTestFailureMessage("x".repeat(400));
  assert.equal(long.length, "Connection test failed: ".length + 300);
  assert.ok(long.endsWith("…"));
});
