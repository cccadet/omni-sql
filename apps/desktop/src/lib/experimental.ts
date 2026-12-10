const LINKED_TABLES_KEY = "omni-sql:experimental:linkedTables";

/** Experimental: "Add table to join" links a source table instead of copying it. Off by default. */
export function loadLinkedTablesEnabled(): boolean {
  try {
    return localStorage.getItem(LINKED_TABLES_KEY) === "true";
  } catch {
    return false;
  }
}

export function saveLinkedTablesEnabled(enabled: boolean): void {
  try {
    localStorage.setItem(LINKED_TABLES_KEY, String(enabled));
  } catch {
    // localStorage can be unavailable in restricted webviews.
  }
}
