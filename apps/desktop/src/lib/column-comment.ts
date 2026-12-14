import type { RelationInfo } from "./backend";

const COLUMN_COMMENTS_KEY = "omni-sql:statusBar:columnComments";

/** Shows the comment of the column under the editor cursor in the status bar. On by default. */
export function loadColumnCommentsEnabled(): boolean {
  try {
    return localStorage.getItem(COLUMN_COMMENTS_KEY) !== "false";
  } catch {
    return true;
  }
}

export function saveColumnCommentsEnabled(enabled: boolean): void {
  try {
    localStorage.setItem(COLUMN_COMMENTS_KEY, String(enabled));
  } catch {
    // localStorage can be unavailable in restricted webviews.
  }
}

export interface ColumnComment {
  /** `table.column` as the catalog names them. */
  readonly label: string;
  readonly comment: string;
}

const PART = String.raw`(?:"(?:[^"]|"")+"|\[[^\]]+\]|\x60[^\x60]+\x60|[\p{L}_][\p{L}\p{N}_$#]*)`;
const NAME = new RegExp(String.raw`${PART}(?:\s*\.\s*${PART})*`, "u");
const TABLE_REF = new RegExp(
  String.raw`\b(?:FROM|JOIN|UPDATE|INTO)\s+(${NAME.source})(?:\s+(?:AS\s+)?(${PART}))?`,
  "giu",
);
const NOT_ALIAS = new Set([
  "where", "join", "inner", "left", "right", "full", "cross", "outer", "on", "using", "group", "order", "having",
  "limit", "offset", "fetch", "union", "intersect", "except", "minus", "window", "qualify", "set", "values", "select",
  "natural", "lateral", "pivot", "unpivot", "with", "for", "start", "connect", "returning",
]);

function unquote(part: string): string {
  const trimmed = part.trim();
  if (trimmed.startsWith("\"")) return trimmed.slice(1, -1).replaceAll("\"\"", "\"");
  if (trimmed.startsWith("[") || trimmed.startsWith("`")) return trimmed.slice(1, -1);
  return trimmed;
}

function splitName(name: string): string[] {
  return [...name.matchAll(new RegExp(PART, "gu"))].map((match) => unquote(match[0]));
}

const same = (left: string, right: string) => left.localeCompare(right, undefined, { sensitivity: "accent" }) === 0;

/** The dotted name under the cursor on one line (column is 1-based), split into parts. */
function nameAt(line: string, column: number): string[] | null {
  const word = /["[\]\x60\p{L}\p{N}_$#.]/u;
  let start = Math.min(Math.max(column - 1, 0), line.length);
  let end = start;
  while (start > 0 && word.test(line[start - 1]!)) start -= 1;
  while (end < line.length && word.test(line[end]!)) end += 1;
  const text = line.slice(start, end).replace(/^\.+|\.+$/gu, "");
  if (!text) return null;
  const parts = splitName(text);
  return parts.length > 0 ? parts : null;
}

interface TableRef { readonly schema: string | null; readonly table: string; readonly alias: string | null }

/** Tables the SQL reads or writes, with their aliases, in order of appearance. */
function tableRefs(sql: string): TableRef[] {
  const refs: TableRef[] = [];
  for (const match of sql.matchAll(TABLE_REF)) {
    const names = splitName(match[1]!);
    const table = names.at(-1);
    if (!table) continue;
    const aliasText = match[2];
    const alias = aliasText && !NOT_ALIAS.has(aliasText.toLowerCase()) ? unquote(aliasText) : null;
    refs.push({ schema: names.length > 1 ? names.at(-2)! : null, table, alias });
  }
  return refs;
}

function commentIn(refs: readonly TableRef[], relations: readonly RelationInfo[], columnName: string): ColumnComment | null {
  for (const ref of refs) {
    const relation = relations.find((item) => same(item.name, ref.table) && (ref.schema === null || same(item.schema, ref.schema)));
    const column = relation?.columns?.find((item) => same(item.name, columnName));
    const comment = column?.description?.trim();
    if (relation && column && comment) return { label: `${relation.name}.${column.name}`, comment };
  }
  return null;
}

/**
 * The catalog comment of a result column, found by name in the tables the
 * executed SQL reads. Null for computed columns or columns without a comment.
 */
export function resultColumnComment(sql: string | null | undefined, columnName: string, relations: readonly RelationInfo[] | undefined): ColumnComment | null {
  if (!sql || !relations?.length) return null;
  return commentIn(tableRefs(sql), relations, columnName);
}

/**
 * The catalog comment of the column under the cursor, resolved against the
 * tables the SQL reads (by name or alias). Null when the word is not a known
 * column or the column has no comment.
 */
export function columnCommentAt(sql: string, position: { line: number; column: number } | null | undefined, relations: readonly RelationInfo[] | undefined): ColumnComment | null {
  if (!position || !relations?.length) return null;
  const line = sql.split(/\r?\n/u)[position.line - 1];
  if (line === undefined) return null;
  const parts = nameAt(line, position.column);
  if (!parts) return null;
  const columnName = parts.at(-1)!;
  const qualifier = parts.length > 1 ? parts.at(-2)! : null;

  const refs = tableRefs(sql);
  const candidates = refs.filter((ref) => qualifier === null || same(ref.alias ?? "", qualifier) || same(ref.table, qualifier));
  return commentIn(candidates, relations, columnName);
}
