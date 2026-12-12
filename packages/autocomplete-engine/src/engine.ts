import type { Column, FunctionDef, Relation } from "@omni-sql/ts-types";
import { formatIdentifier, identifierNeedsQuote, quoteIdentifier, type DialectDescriptor } from "@omni-sql/dialect-descriptors";
import { resolveContext, type ResolvedContext, type ScopeRef } from "./context.ts";
import type { Token } from "./lexer.ts";

/** Origem de metadados (somente leitura) consumida pelo motor. */
export interface MetadataSource {
  readonly dialect: DialectDescriptor;
  listSchemas(): readonly string[];
  listRelations(): readonly Relation[];
  listFunctions(): readonly FunctionDef[];
  resolveRelation(ref: ScopeRef): Relation | null;
}

export type SuggestionKind =
  | "schema"
  | "table"
  | "view"
  | "column"
  | "function"
  | "keyword"
  | "star"
  | "all-columns";

export interface Suggestion {
  readonly kind: SuggestionKind;
  readonly label: string;
  readonly detail?: string;
  readonly insertText?: string;
  /** Texto usado pelo cliente para manter sugestões que casam fora do início do rótulo. */
  readonly filterText?: string;
  /** Short badge shown next to the label (for example "PK", "FK" or "CTE recent"). */
  readonly tag?: string;
  /** Plain-text lines shown in the details panel for the focused suggestion. */
  readonly documentation?: string;
  readonly relevance: number;
}

const UNKNOWN_TYPE = "unknown";
/** Tag on JOIN predicates derived from foreign keys; the desktop localizes it. */
const FOREIGN_KEY_TAG = "foreign key";

function qualifiedColumnRef(ref: NonNullable<Column["foreignKeyTo"]>): string {
  return [ref.schema, ref.table, ref.column].filter(Boolean).join(".");
}

/** Badge and details-panel text for a column, from metadata the catalog already stores. */
function columnAnnotations(column: Column, relation: Relation): Pick<Suggestion, "tag" | "documentation"> {
  if (relation.isCte) {
    return { tag: `CTE ${relation.name}`, documentation: `Defined in CTE ${relation.name}` };
  }
  const lines = [`${column.dataType}${column.nullable ? "" : " · NOT NULL"}`];
  if (column.isPrimaryKey) lines.push("Primary key");
  if (column.foreignKeyTo) lines.push(`References ${qualifiedColumnRef(column.foreignKeyTo)}`);
  if (column.description) lines.push(column.description);
  const tag = column.isPrimaryKey ? "PK" : column.foreignKeyTo ? "FK" : undefined;
  return { ...(tag ? { tag } : {}), documentation: lines.join("\n") };
}

/** CTE column types are not inferred yet, so "unknown" is hidden instead of shown as a type. */
function columnTypeLabel(column: Column, relation: Relation): string | undefined {
  return relation.isCte && column.dataType === UNKNOWN_TYPE ? undefined : column.dataType;
}

function partialMatchRank(name: string, partial: string): number | null {
  if (!partial) return 0;
  const normalizedName = name.toLocaleLowerCase();
  const normalizedPartial = partial.toLocaleLowerCase();
  if (normalizedName === normalizedPartial) return 3;
  if (normalizedName.startsWith(normalizedPartial)) return 2;
  if (normalizedName.includes(normalizedPartial)) return 1;
  return null;
}

function qualifierBeforeCursor(ctx: ResolvedContext): string | null {
  if (ctx.qualifier) return ctx.qualifier;
  const tokens = ctx.prelude;
  const last = tokens[tokens.length - 1];
  const dot = tokens[tokens.length - 2];
  const qualifier = tokens[tokens.length - 3];
  if (
    last?.type === "identifier" &&
    dot?.type === "punct" &&
    dot.value === "." &&
    (qualifier?.type === "identifier" || qualifier?.type === "keyword")
  ) return qualifier.value;
  return null;
}

function isNameToken(token: Token | undefined): boolean {
  return token?.type === "identifier" || token?.type === "keyword";
}

function identifierText(name: string, dialect: DialectDescriptor, forceQuote = false, metadataIdentifier = true): string {
  return forceQuote ? quoteIdentifier(dialect, name) : formatIdentifier(dialect, name, metadataIdentifier);
}

function currentPrefix(ctx: ResolvedContext, cursor: number): string | null {
  if (ctx.cursorToken) return ctx.cursorToken.value;
  const localCursor = cursor - ctx.statementStart;
  const last = ctx.prelude[ctx.prelude.length - 1];
  return last?.type === "keyword" && last.end === localCursor ? last.value : null;
}

function pendingBy(ctx: ResolvedContext, cursor: number): boolean {
  const last = ctx.prelude[ctx.prelude.length - 1];
  if (!last || last.type !== "keyword") return false;
  const upper = last.upper ?? last.value.toUpperCase();
  const localCursor = cursor - ctx.statementStart;
  if (last.end >= localCursor || (upper !== "ORDER" && upper !== "GROUP")) return false;

  let depth = 0;
  let lastDepth = -1;
  for (const token of ctx.prelude) {
    if (token.type === "punct" && token.value === "(") depth++;
    else if (token.type === "punct" && token.value === ")") depth = Math.max(0, depth - 1);
    if (token === last) lastDepth = depth;
  }
  return lastDepth === depth;
}

function effectiveIdentifier(name: string, quoted: boolean, dialect: DialectDescriptor): string {
  if (quoted) return name;
  return dialect.dialect === "oracle" ? name.toUpperCase() : name.toLowerCase();
}

function matchesQualifier(ctx: ResolvedContext, ref: ScopeRef, dialect: DialectDescriptor): boolean {
  return effectiveIdentifier(ctx.qualifier!, ctx.qualifierQuoted === true, dialect) ===
    effectiveIdentifier(ref.alias, ref.aliasQuoted === true, dialect);
}

function nestedFieldSuggestions(ctx: ResolvedContext, meta: MetadataSource): Suggestion[] | null {
  if (!ctx.qualifier || !["select-list", "where", "group-by", "having", "order-by", "on"].includes(ctx.clause)) return null;
  const tokens = ctx.prelude;
  let index = tokens.length - 1;
  if (tokens[index]?.value !== ".") index--;
  const path: Token[] = [];
  while (tokens[index]?.value === "." && isNameToken(tokens[index - 1])) {
    path.unshift(tokens[index - 1]!);
    index -= 2;
  }
  if (!path.length) return null;
  const quoted = (token: Token) => meta.dialect.identifierQuoteChars.some((quote) => ctx.statementText.startsWith(quote, token.start));
  const matches = (name: string, token: Token) => quoted(token) ? name === token.value : name.toLowerCase() === token.value.toLowerCase();
  const ref = ctx.scope.find((item) => matches(item.alias, path[0]!));
  let columns = ref ? meta.resolveRelation(ref)?.columns ?? [] : ctx.scope.flatMap((item) => meta.resolveRelation(item)?.columns ?? []);
  if (ref) path.shift();
  if (!path.length) return null;
  for (const token of path) {
    const candidates = columns.filter((column) => matches(column.name, token));
    if (candidates.length !== 1 || !candidates[0]!.fields || candidates[0]!.dataType.endsWith("[]")) return null;
    columns = candidates[0]!.fields!;
  }
  const partial = ctx.cursorToken?.value ?? "";
  return columns.filter((column) => partialMatchRank(column.name, partial) !== null).map((column) => ({
    kind: "column", label: column.name, detail: column.dataType, relevance: 100,
    insertText: identifierText(column.name, meta.dialect), ...(partial ? { filterText: partial } : {}),
  }));
}

function currentSourceSegment(ctx: ResolvedContext): readonly Token[] {
  let depth = 0;
  let start = 0;
  for (let i = 0; i < ctx.prelude.length; i++) {
    const token = ctx.prelude[i]!;
    if (token.type === "punct" && token.value === "(") {
      depth++;
      continue;
    }
    if (token.type === "punct" && token.value === ")") {
      depth = Math.max(0, depth - 1);
      continue;
    }
    if (depth !== 0 || token.type !== "keyword") continue;
    const upper = token.upper ?? token.value.toUpperCase();
    if (upper === "FROM" || upper === "JOIN" || upper === "STRAIGHT_JOIN") start = i + 1;
    else if (upper === "ON" || upper === "USING" || upper === "WHERE" || upper === "GROUP" || upper === "HAVING" || upper === "ORDER") start = i + 1;
  }
  depth = 0;
  for (let i = start; i < ctx.prelude.length; i++) {
    const token = ctx.prelude[i]!;
    if (token.type === "punct" && token.value === "(") depth++;
    else if (token.type === "punct" && token.value === ")") depth = Math.max(0, depth - 1);
    else if (depth === 0 && token.type === "punct" && token.value === ",") start = i + 1;
  }
  return ctx.prelude.slice(start);
}

function isRelationSlot(ctx: ResolvedContext): boolean {
  const segment = currentSourceSegment(ctx);
  if (segment.length === 0) return true;
  const last = segment[segment.length - 1];
  if (last?.type === "punct" && last.value === ".") return true;

  const active = ctx.cursorToken;
  if (!active || !last || active.start !== last.start || active.end !== last.end) return false;
  const names = segment.filter(isNameToken);
  return (
    (names.length === 1 && segment.length === 1) ||
    (names.length === 2 && segment.length === 3 && segment[1]?.type === "punct" && segment[1]?.value === ".")
  );
}

function isPendingJoinModifier(ctx: ResolvedContext): boolean {
  const segment = currentSourceSegment(ctx);
  const last = segment[segment.length - 1];
  return last?.type === "keyword" && ["LEFT", "INNER", "CROSS", "NATURAL"].includes(last.upper ?? "");
}

function currentSourceKind(ctx: ResolvedContext): "from" | "join" | null {
  let depth = 0;
  let kind: "from" | "join" | null = null;
  for (const token of ctx.prelude) {
    if (token.type === "punct" && token.value === "(") {
      depth++;
      continue;
    }
    if (token.type === "punct" && token.value === ")") {
      depth = Math.max(0, depth - 1);
      continue;
    }
    if (depth !== 0 || token.type !== "keyword") continue;
    const upper = token.upper ?? token.value.toUpperCase();
    if (upper === "FROM") kind = "from";
    else if (upper === "JOIN" || upper === "STRAIGHT_JOIN") kind = "join";
    else if (["WHERE", "GROUP", "HAVING", "ORDER", "ON", "USING", "UNION", "EXCEPT", "INTERSECT", "MINUS"].includes(upper)) kind = null;
  }
  return kind;
}

function isAfterJoinRelation(ctx: ResolvedContext): boolean {
  return currentSourceKind(ctx) === "join" && !isRelationSlot(ctx) && currentSourceSegment(ctx).length > 0 && !currentJoinDisallowsCondition(ctx);
}

function currentJoinDisallowsCondition(ctx: ResolvedContext): boolean {
  let depth = 0;
  let joinIndex = -1;
  for (let i = 0; i < ctx.prelude.length; i++) {
    const token = ctx.prelude[i]!;
    if (token.type === "punct" && token.value === "(") {
      depth++;
      continue;
    }
    if (token.type === "punct" && token.value === ")") {
      depth = Math.max(0, depth - 1);
      continue;
    }
    if (depth !== 0 || token.type !== "keyword") continue;
    const upper = token.upper ?? token.value.toUpperCase();
    if (upper === "JOIN" || upper === "STRAIGHT_JOIN") joinIndex = i;
  }
  if (joinIndex < 0) return false;

  for (let i = joinIndex - 1; i >= 0; i--) {
    const token = ctx.prelude[i]!;
    if (token.type !== "keyword") continue;
    const upper = token.upper ?? token.value.toUpperCase();
    if (upper === "CROSS" || upper === "NATURAL") return true;
    if (upper === "FROM" || upper === "JOIN" || ["WHERE", "GROUP", "HAVING", "ORDER", "ON", "USING"].includes(upper)) break;
  }
  return false;
}

function isUsingContext(ctx: ResolvedContext): boolean {
  if (ctx.clause !== "on") return false;
  let depth = 0;
  let condition: "on" | "using" | null = null;
  for (const token of ctx.prelude) {
    if (token.type === "punct" && token.value === "(") {
      depth++;
      continue;
    }
    if (token.type === "punct" && token.value === ")") {
      depth = Math.max(0, depth - 1);
      continue;
    }
    if (depth === 0 && token.type === "keyword") {
      const upper = token.upper ?? token.value.toUpperCase();
      if (upper === "ON") condition = "on";
      else if (upper === "USING") condition = "using";
      else if (["FROM", "JOIN", "WHERE", "GROUP", "HAVING", "ORDER", "UNION", "EXCEPT", "INTERSECT", "MINUS"].includes(upper)) {
        condition = null;
      }
    }
  }
  return condition === "using";
}

function functionSuggestions(ctx: ResolvedContext, meta: MetadataSource, relevance: number): Suggestion[] {
  const prefix = ctx.cursorToken?.value;
  if (!prefix) return [];
  const lowerPrefix = prefix.toLowerCase();
  return meta.listFunctions()
    .filter((fn) => fn.name.toLowerCase().startsWith(lowerPrefix))
    .map((fn) => ({
      kind: "function" as const,
      label: fn.name,
      detail: fn.overloads[0]?.returnType,
      ...(identifierNeedsQuote(meta.dialect, fn.name) ? { insertText: identifierText(fn.name, meta.dialect) } : {}),
      relevance,
    }));
}

interface KeywordSnippet {
  readonly trigger: string;
  readonly suggestion: Suggestion;
}

function keywordSnippet(trigger: string, label: string, insertText: string, relevance: number): KeywordSnippet {
  return { trigger, suggestion: { kind: "keyword", label, insertText, relevance } };
}

const SELECT_SNIPPET = keywordSnippet("SELECT", "SELECT * FROM", "SELECT * FROM $1", 100);
const ORDER_SNIPPET = keywordSnippet("ORDER", "ORDER BY", "ORDER BY $1", 80);
const GROUP_SNIPPET = keywordSnippet("GROUP", "GROUP BY", "GROUP BY $1", 80);
const LEFT_JOIN_SNIPPET = keywordSnippet("LEFT", "LEFT JOIN", "LEFT JOIN $1 ON $2", 75);
const INNER_JOIN_SNIPPET = keywordSnippet("INNER", "INNER JOIN", "INNER JOIN $1 ON $2", 75);

function contextualPrefixSuggestions(ctx: ResolvedContext, cursor: number): Suggestion[] {
  const prefix = currentPrefix(ctx, cursor);
  if (!prefix) return [];
  const lower = prefix.toLowerCase();
  const relationSlot = isRelationSlot(ctx);
  const afterRelation = (ctx.clause === "from" || ctx.clause === "join") && !relationSlot;
  const candidates = [SELECT_SNIPPET, ORDER_SNIPPET, GROUP_SNIPPET, LEFT_JOIN_SNIPPET, INNER_JOIN_SNIPPET];
  return candidates
    .filter((candidate) => candidate.trigger.toLowerCase().startsWith(lower))
    .filter((candidate) => {
      if (candidate === SELECT_SNIPPET) return ctx.clause === "unknown" || (ctx.clause === "select-list" && ctx.scope.length === 0);
      if (candidate === ORDER_SNIPPET) return ctx.clause === "unknown" || ctx.clause === "order-by" || afterRelation;
      if (candidate === GROUP_SNIPPET) return ctx.clause === "unknown" || ctx.clause === "group-by" || afterRelation;
      return ctx.clause === "unknown" || afterRelation || (ctx.clause === "join" && !relationSlot);
    })
    .map((candidate) => candidate.suggestion);
}

function transitionSuggestions(ctx: ResolvedContext, cursor: number): Suggestion[] {
  const transitions: readonly KeywordSnippet[] = [
    keywordSnippet("WHERE", "WHERE", "WHERE ", 90),
    keywordSnippet("JOIN", "JOIN", "JOIN ", 85),
    GROUP_SNIPPET,
    keywordSnippet("HAVING", "HAVING", "HAVING ", 70),
    ORDER_SNIPPET,
  ];
  const prefix = currentPrefix(ctx, cursor)?.toLowerCase();
  return transitions
    .filter((transition) => !prefix || transition.trigger.toLowerCase().startsWith(prefix))
    .map((transition) => transition.suggestion);
}

function joinConditionSuggestions(dialect: DialectDescriptor): Suggestion[] {
  const suggestions: Suggestion[] = [
    { kind: "keyword", label: "ON", insertText: "ON ", relevance: 1000 },
  ];
  if (dialect.dialect !== "sqlserver") {
    suggestions.push({ kind: "keyword", label: "USING", insertText: "USING (", relevance: 990 });
  }
  return suggestions;
}

function usingColumnSuggestions(ctx: ResolvedContext, meta: MetadataSource): Suggestion[] {
  const relations = ctx.scope
    .map((scopeRef) => meta.resolveRelation(scopeRef))
    .filter((relation): relation is Relation => relation !== null);
  if (relations.length < 2) return [];
  const right = relations[relations.length - 1]!;
  const left = new Set<string>();
  for (const relation of relations.slice(0, -1)) {
    for (const column of relation.columns) left.add(column.name.toLowerCase());
  }
  const common = new Map<string, { readonly name: string; readonly dataType: string }>();
  for (const column of right.columns) {
    const key = column.name.toLowerCase();
    if (left.has(key) && !common.has(key)) common.set(key, { name: column.name, dataType: column.dataType });
  }
  const partial = ctx.cursorToken?.value ?? "";
  return [...common.values()]
    .map((column) => ({ column, matchRank: partialMatchRank(column.name, partial) }))
    .filter((candidate): candidate is { column: typeof candidate.column; matchRank: number } => candidate.matchRank !== null)
    .sort((a, b) => b.matchRank - a.matchRank || a.column.name.localeCompare(b.column.name))
    .map(({ column, matchRank }) => ({
      kind: "column" as const,
      label: column.name,
      detail: column.dataType,
      ...(identifierNeedsQuote(meta.dialect, column.name) ? { insertText: identifierText(column.name, meta.dialect) } : {}),
      ...(partial ? { filterText: partial } : {}),
      relevance: 100 + matchRank * 100,
    }));
}

function joinForeignKeySuggestions(ctx: ResolvedContext, meta: MetadataSource): Suggestion[] {
  if (ctx.clause !== "on" || ctx.qualifier) return [];
  let depth = 0;
  let joinIndex = -1;
  let onIndex = -1;
  for (let i = 0; i < ctx.prelude.length; i++) {
    const token = ctx.prelude[i]!;
    if (token.type === "punct" && token.value === "(") depth++;
    else if (token.type === "punct" && token.value === ")") depth = Math.max(0, depth - 1);
    if (depth !== 0 || token.type !== "keyword") continue;
    if (token.upper === "JOIN" || token.upper === "STRAIGHT_JOIN") joinIndex = i;
    else if (token.upper === "ON") onIndex = i;
  }
  if (joinIndex < 0 || onIndex < joinIndex) return [];
  // Offer a complete predicate only at the beginning of this ON expression.
  const remainder = ctx.prelude.slice(onIndex + 1);
  if (remainder.length > 1 || (remainder.length === 1 && remainder[0] !== ctx.cursorToken)) return [];
  const partial = ctx.cursorToken?.value ?? "";
  const onToken = ctx.prelude[onIndex]!;
  const sqlBeforeCondition = ctx.statementText.slice(0, onToken.end);
  const refs = resolveContext(sqlBeforeCondition, sqlBeforeCondition.length, meta.dialect).scope;
  if (refs.length < 2) return [];
  const rightRef = refs[refs.length - 1]!;
  const right = meta.resolveRelation(rightRef);
  if (!right) return [];
  const left = refs.slice(0, -1).map((ref) => ({ ref, relation: meta.resolveRelation(ref) }))
    .filter((entry): entry is { ref: ScopeRef; relation: Relation } => entry.relation !== null);
  const matches: Suggestion[] = [];
  const seen = new Set<string>();
  const sameTarget = (schema: string, table: string, relation: Relation) =>
    schema.toLowerCase() === relation.schema.toLowerCase() && table.toLowerCase() === relation.name.toLowerCase();
  const name = (ref: ScopeRef, column: string) =>
    `${identifierText(ref.alias, meta.dialect, ref.aliasQuoted === true, false)}.${identifierText(column, meta.dialect)}`;
  const add = (sourceRef: ScopeRef, source: Relation, targetRef: ScopeRef, target: Relation) => {
    const keys = source.constraints
      .filter((constraint) => constraint.kind === "foreign" && constraint.columns.length === 1 && constraint.references)
      .map((constraint) => ({ column: constraint.columns[0]!, target: constraint.references! }));
    for (const column of source.columns) {
      if (column.foreignKeyTo && !keys.some((key) => key.column === column.name)) {
        keys.push({ column: column.name, target: column.foreignKeyTo });
      }
    }
    for (const key of keys) {
      if (!sameTarget(key.target.schema, key.target.table, target)) continue;
      const predicate = `${name(sourceRef, key.column)} = ${name(targetRef, key.target.column)}`;
      if (seen.has(predicate) || (partial && !predicate.toLowerCase().includes(partial.toLowerCase()))) continue;
      seen.add(predicate);
      matches.push({ kind: "keyword", label: predicate, tag: FOREIGN_KEY_TAG, insertText: predicate,
        ...(partial ? { filterText: partial } : {}), relevance: 1000 });
    }
  };
  for (const entry of left.reverse()) {
    add(rightRef, right, entry.ref, entry.relation);
    add(entry.ref, entry.relation, rightRef, right);
  }
  return matches;
}

/** Autocomplete tier1: lexer context plus in-memory metadata. */
export function autocompleteTier1(input: string, cursor: number, meta: MetadataSource): Suggestion[] {
  const ctx = resolveContext(input, cursor, meta.dialect);
  if (ctx.prelude.length === 0) return [SELECT_SNIPPET.suggestion];
  if (pendingBy(ctx, cursor)) return [{ kind: "keyword", label: "BY", insertText: "BY ", relevance: 1000 }];
  const prefixSuggestions = contextualPrefixSuggestions(ctx, cursor);
  if (prefixSuggestions.length > 0) return prefixSuggestions;

  if (isAfterJoinRelation(ctx)) return joinConditionSuggestions(meta.dialect);

  if ((ctx.clause === "from" || ctx.clause === "join") && isPendingJoinModifier(ctx)) {
    const prefix = currentPrefix(ctx, cursor)?.toLowerCase();
    if (!prefix || "join".startsWith(prefix)) {
      return [{ kind: "keyword", label: "JOIN", insertText: "JOIN ", relevance: 90 }];
    }
    return [];
  }

  const relationSlot = isRelationSlot(ctx);
  if ((ctx.clause === "from" || ctx.clause === "join") && relationSlot) {
    const qualifier = qualifierBeforeCursor(ctx);
    const qualifierLower = qualifier?.toLowerCase();
    const partial = ctx.cursorToken?.value ?? "";
    const relations = qualifierLower
      ? meta.listRelations().filter((relation) => relation.schema.toLowerCase() === qualifierLower)
      : meta.listRelations();
    const schemas = qualifierLower
      ? []
      : meta.listSchemas()
        .filter((schema) => !partial || schema.toLowerCase().startsWith(partial.toLowerCase()))
        .map((schema) => ({
          kind: "schema" as const,
          label: schema,
          detail: "schema",
          ...(identifierNeedsQuote(meta.dialect, schema) ? { insertText: identifierText(schema, meta.dialect) } : {}),
          relevance: 95,
        }));
    const relationNameCounts = new Map<string, number>();
    for (const relation of relations) {
      const key = relation.name.toLowerCase();
      relationNameCounts.set(key, (relationNameCounts.get(key) ?? 0) + 1);
    }
    const relationSuggestions = relations
      .map((relation) => {
        const tableText = identifierText(relation.name, meta.dialect);
        const insertText = qualifier
          ? tableText
          : (relationNameCounts.get(relation.name.toLowerCase()) ?? 0) > 1 && relation.schema !== ""
            ? `${identifierText(relation.schema, meta.dialect)}.${tableText}`
            : identifierNeedsQuote(meta.dialect, relation.name) ? tableText : undefined;
        return {
          kind: relation.kind === "view" ? ("view" as const) : ("table" as const),
          label: relation.name,
          detail: relation.schema,
          ...(insertText === undefined ? {} : { insertText }),
          // Catalog schemas (INFORMATION_SCHEMA, pg_catalog, sys…) hold dozens of tables; user tables come first.
          relevance: SYSTEM_SCHEMAS.has(relation.schema.toLowerCase()) ? 70 : 90,
        };
      })
      .filter((suggestion) => !partial || suggestion.label.toLowerCase().startsWith(partial.toLowerCase()));
    return [...schemas, ...relationSuggestions];
  }

  if (isUsingContext(ctx)) return usingColumnSuggestions(ctx, meta);
  const foreignKeySuggestions = joinForeignKeySuggestions(ctx, meta);

  if (ctx.qualifier) {
    const nested = nestedFieldSuggestions(ctx, meta);
    if (nested) return nested;
    const ref = ctx.scope.find((scopeRef) => matchesQualifier(ctx, scopeRef, meta.dialect));
    if (!ref) return [];
    const relation = meta.resolveRelation(ref);
    if (!relation) return [];
    const partial = ctx.cursorToken?.value ?? "";
    return [...relation.columns]
      .map((column) => ({ column, matchRank: partialMatchRank(column.name, partial) }))
      .filter((candidate): candidate is { column: typeof candidate.column; matchRank: number } => candidate.matchRank !== null)
      .sort((a, b) => b.matchRank - a.matchRank || a.column.name.localeCompare(b.column.name))
      .map(({ column, matchRank }) => {
        const detail = columnTypeLabel(column, relation);
        return {
          kind: "column" as const,
          label: column.name,
          ...(detail === undefined ? {} : { detail }),
          ...columnAnnotations(column, relation),
          ...(identifierNeedsQuote(meta.dialect, column.name) ? { insertText: identifierText(column.name, meta.dialect) } : {}),
          ...(partial ? { filterText: partial } : {}),
          relevance: 100 + matchRank * 100,
        };
      });
  }

  if ((ctx.clause === "from" || ctx.clause === "join") && !relationSlot) {
    return transitionSuggestions(ctx, cursor);
  }

  if (ctx.clause === "select-list" && ctx.scope.length === 0) {
    return [{ kind: "star", label: "*", relevance: 90 }, ...functionSuggestions(ctx, meta, 70)];
  }

  if (!["select-list", "where", "group-by", "having", "order-by", "on"].includes(ctx.clause)) return [];

  const isSelectList = ctx.clause === "select-list";
  const partial = ctx.cursorToken?.value ?? "";
  const alreadySelected = new Set(ctx.selectedColumns);
  const columns: Suggestion[] = [];
  const allColumnNames: string[] = [];
  const columnCounts = new Map<string, number>();
  const relations = ctx.scope.map((scopeRef) => ({ scopeRef, relation: meta.resolveRelation(scopeRef) }));
  for (const { relation } of relations) {
    if (!relation) continue;
    for (const column of relation.columns) {
      const key = column.name.toLowerCase();
      columnCounts.set(key, (columnCounts.get(key) ?? 0) + 1);
    }
  }
  for (const { scopeRef, relation } of relations) {
    if (!relation) continue;
    for (const column of relation.columns) {
      const matchRank = partialMatchRank(column.name, partial);
      if (matchRank === null) continue;
      const columnKey = column.name.toLowerCase();
      const qualifiedKey = `${scopeRef.alias.toLowerCase()}.${columnKey}`;
      if (
        isSelectList &&
        (alreadySelected.has(qualifiedKey) ||
          ((columnCounts.get(columnKey) ?? 0) === 1 && alreadySelected.has(columnKey)))
      ) continue;
      const columnText = identifierText(column.name, meta.dialect);
      const qualifiedText = `${identifierText(scopeRef.alias, meta.dialect, scopeRef.aliasQuoted, false)}.${columnText}`;
      const insertText = (columnCounts.get(column.name.toLowerCase()) ?? 0) > 1
        ? qualifiedText
        : identifierNeedsQuote(meta.dialect, column.name) ? columnText : undefined;
      const typeLabel = columnTypeLabel(column, relation);
      columns.push({
        kind: "column",
        label: column.name,
        detail: typeLabel === undefined ? `${scopeRef.alias}.${column.name}` : `${scopeRef.alias}.${column.name} (${typeLabel})`,
        ...columnAnnotations(column, relation),
        ...(insertText === undefined ? {} : { insertText }),
        ...(partial ? { filterText: partial } : {}),
        relevance: (scopeRef.alias === scopeRef.table ? 80 : 85) + matchRank * 100,
      });
      if (isSelectList) allColumnNames.push(
        (columnCounts.get(column.name.toLowerCase()) ?? 0) > 1 ? qualifiedText : columnText,
      );
    }
  }
  columns.sort((a, b) => b.relevance - a.relevance || a.label.localeCompare(b.label));
  const result: Suggestion[] = [...foreignKeySuggestions, ...columns, ...functionSuggestions(ctx, meta, 50)];
  if (isSelectList && allColumnNames.length > 0) {
    result.push({
      kind: "all-columns",
      label: "Todas as colunas",
      detail: allColumnNames.join(", "),
      insertText: allColumnNames.join(", "),
      relevance: 40,
    });
  }
  return result;
}

const SYSTEM_SCHEMAS = new Set(["information_schema", "pg_catalog", "sys", "mysql", "performance_schema"]);
