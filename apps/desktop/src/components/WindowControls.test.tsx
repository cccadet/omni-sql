import { fireEvent, render, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, expect, test, vi } from "vitest";

const appWindow = {
  isMaximized: vi.fn(async () => false),
  startResizeDragging: vi.fn(async () => undefined),
};
vi.mock("@tauri-apps/api/window", () => ({ getCurrentWindow: () => appWindow }));

const { WindowResizeHandles } = await import("./WindowControls");

const originalUserAgent = navigator.userAgent;
beforeEach(() => {
  (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__ = {};
  Object.defineProperty(navigator, "userAgent", { value: "Mozilla/5.0 (Windows NT 10.0)", configurable: true });
  appWindow.isMaximized.mockResolvedValue(false);
  appWindow.startResizeDragging.mockClear();
});
afterEach(() => {
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
  Object.defineProperty(navigator, "userAgent", { value: originalUserAgent, configurable: true });
});

test("edge strips start an OS resize unless the window is maximized", async () => {
  const { container } = render(<WindowResizeHandles />);
  const east = container.querySelector(".omni-resize-handle.is-e")!;
  const southWest = container.querySelector(".omni-resize-handle.is-sw")!;
  expect(container.querySelectorAll(".omni-resize-handle")).toHaveLength(8);

  fireEvent.mouseDown(east, { button: 0 });
  await waitFor(() => expect(appWindow.startResizeDragging).toHaveBeenCalledWith("East"));
  fireEvent.mouseDown(southWest, { button: 2 });
  appWindow.isMaximized.mockResolvedValue(true);
  fireEvent.mouseDown(southWest, { button: 0 });
  await waitFor(() => expect(appWindow.isMaximized).toHaveBeenCalledTimes(2));
  expect(appWindow.startResizeDragging).toHaveBeenCalledTimes(1);
});

test("renders nothing outside the Windows desktop shell", () => {
  delete (window as unknown as Record<string, unknown>).__TAURI_INTERNALS__;
  const { container } = render(<WindowResizeHandles />);
  expect(container.innerHTML).toBe("");
});
