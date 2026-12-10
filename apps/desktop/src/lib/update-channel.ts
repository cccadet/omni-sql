/** Mirrors `UpdateChannel` in packages/backend/src/protocol.ts. */
export type UpdateChannel = "stable" | "beta";

const UPDATE_CHANNEL_KEY = "omni-sql:updateChannel";

/** Beta is opt-in: anything but an explicit "beta" means stable. */
export function loadUpdateChannel(): UpdateChannel {
  try {
    return localStorage.getItem(UPDATE_CHANNEL_KEY) === "beta" ? "beta" : "stable";
  } catch {
    return "stable";
  }
}

export function saveUpdateChannel(channel: UpdateChannel): void {
  try {
    localStorage.setItem(UPDATE_CHANNEL_KEY, channel);
  } catch {
    // localStorage can be unavailable in restricted webviews.
  }
}
