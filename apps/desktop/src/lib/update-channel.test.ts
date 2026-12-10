import { afterEach, describe, expect, it, vi } from "vitest";
import { loadUpdateChannel, saveUpdateChannel } from "./update-channel";

describe("update channel preference", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    localStorage.clear();
  });

  it("stays on stable until beta is chosen, and remembers the choice", () => {
    expect(loadUpdateChannel()).toBe("stable");
    saveUpdateChannel("beta");
    expect(loadUpdateChannel()).toBe("beta");
    saveUpdateChannel("stable");
    expect(loadUpdateChannel()).toBe("stable");
  });

  it("falls back to stable when storage is unavailable", () => {
    const blocked = () => { throw new Error("blocked"); };
    vi.stubGlobal("localStorage", { getItem: blocked, setItem: blocked, clear: () => undefined });
    expect(() => saveUpdateChannel("beta")).not.toThrow();
    expect(loadUpdateChannel()).toBe("stable");
  });
});
