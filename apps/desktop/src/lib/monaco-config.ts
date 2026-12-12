import { mongoCommandSql } from "./mongo-command";
import { mongoCompletionContext } from "./mongo-autocomplete";
import * as monaco from "monaco-editor/esm/vs/editor/editor.api";
import {
  jdbcGenericDescriptor,
  mariadbDescriptor,
  sqliteDescriptor,
  mysqlDescriptor,
  odbcDescriptor,
  oracleDescriptor,
  postgresDescriptor,
  sqlserverDescriptor,
} from "@omni-sql/dialect-descriptors";
import type { Suggestion } from "@omni-sql/autocomplete-engine";
import type { DialectId } from "@omni-sql/ts-types";
import {
  formatSql,
  type FormatterSettings,
  parseKeybinding,
} from "./format-sql";
import { splitStatements, statementAt } from "./sql-statements";
import { setSqlColorizer } from "./sql-colorizer";
import { commandsForDialect, searchSqlCommands } from "./sql-command-library";
export { createEditorActions, type EditorActionCallback } from "./editor-actions";

const LANGUAGE_ID = "sql-omni";

export { LANGUAGE_ID };

export const OMNISQL_DARK = "omni-sql-dark";
export const OMNISQL_LIGHT = "omni-sql-light";

export type AutocompleteCallback = (
  cursor: number,
  sql?: string,
  signal?: AbortSignal,
) => Promise<Suggestion[]>;

export function registerOmniThemes(monacoInstance: typeof monaco): void {
  monacoInstance.editor.defineTheme(OMNISQL_DARK, {
    base: "vs-dark",
    inherit: true,
    rules: [
      { token: "keyword", foreground: "FECF78", fontStyle: "bold" },
      { token: "keyword.uppercase", foreground: "FECF78", fontStyle: "bold" },
      { token: "function", foreground: "FECF78" },
      { token: "type", foreground: "E9C46A" },
      { token: "number", foreground: "B388FF" },
      { token: "string", foreground: "7EE787" },
      { token: "string.sql", foreground: "7EE787" },
      { token: "comment", foreground: "6A9955" },
      { token: "operator", foreground: "E9C46A" },
      { token: "identifier", foreground: "D4D4D4" },
      { token: "table", foreground: "9CDCFE" },
      { token: "column", foreground: "D4D4D4" },
    ],
    colors: {
      "editor.background": "#1E1E1E",
      "editor.lineHighlightBackground": "#2D2D2D",
      "editorLineNumber.foreground": "#6E6E6E",
      "editorLineNumber.activeForeground": "#CCCCCC",
      "editor.selectionBackground": "#264F78",
      "editor.inactiveSelectionBackground": "#3A3D41",
    },
  });

  monacoInstance.editor.defineTheme(OMNISQL_LIGHT, {
    base: "vs",
    inherit: true,
    rules: [
      { token: "keyword", foreground: "D97706", fontStyle: "bold" },
      { token: "keyword.uppercase", foreground: "D97706", fontStyle: "bold" },
      { token: "function", foreground: "D97706" },
      { token: "type", foreground: "B45309" },
      { token: "number", foreground: "7C3AED" },
      { token: "string", foreground: "047857" },
      { token: "string.sql", foreground: "047857" },
      { token: "comment", foreground: "2E7D32" },
      { token: "operator", foreground: "B45309" },
      { token: "identifier", foreground: "1F2937" },
      { token: "table", foreground: "0369A1" },
      { token: "column", foreground: "1F2937" },
    ],
    colors: {
      "editor.background": "#FFFFFF",
      "editor.lineHighlightBackground": "#F3F4F6",
      "editorLineNumber.foreground": "#9CA3AF",
      "editorLineNumber.activeForeground": "#4B5563",
      "editor.selectionBackground": "#ADD6FF",
      "editor.inactiveSelectionBackground": "#E5E5E5",
    },
  });
}

export function mapKind(k: Suggestion["kind"]): monaco.languages.CompletionItemKind {
  switch (k) {
    case "schema":
      return monaco.languages.CompletionItemKind.Module;
    case "table":
      return monaco.languages.CompletionItemKind.Class;
    case "view":
      return monaco.languages.CompletionItemKind.Interface;
    case "column":
      return monaco.languages.CompletionItemKind.Field;
    case "function":
      return monaco.languages.CompletionItemKind.Function;
    case "keyword":
      return monaco.languages.CompletionItemKind.Keyword;
    case "star":
      return monaco.languages.CompletionItemKind.Value;
    case "all-columns":
      return monaco.languages.CompletionItemKind.Snippet;
    default:
      return monaco.languages.CompletionItemKind.Text;
  }
}

const COMMON_FUNCTIONS = [
  "COUNT", "SUM", "AVG", "MIN", "MAX", "COALESCE", "NULLIF", "NVL", "DECODE",
  "LENGTH", "SUBSTRING", "SUBSTR", "TRIM", "UPPER", "LOWER", "REPLACE",
  "ROUND", "FLOOR", "CEIL", "ABS", "MOD", "POWER", "SQRT", "SIGN",
  "CURRENT_DATE", "CURRENT_TIMESTAMP", "NOW", "SYSDATE", "GETDATE", "DATE",
  "TO_CHAR", "TO_DATE", "TO_NUMBER", "CAST", "CONVERT",
  "EXTRACT", "DATE_PART", "DATE_TRUNC",
  "ROW_NUMBER", "RANK", "DENSE_RANK", "LEAD", "LAG", "OVER",
  "STRING_AGG", "GROUP_CONCAT", "LISTAGG",
] as const;

export function registerSqlLanguage(monacoInstance: typeof monaco): void {
  setSqlColorizer((sql) => monacoInstance.editor.colorize(sql, LANGUAGE_ID, { tabSize: 4 }));
  if (monacoInstance.languages.getLanguages().some((l) => l.id === LANGUAGE_ID)) {
    return;
  }
  monacoInstance.languages.register({ id: LANGUAGE_ID, extensions: [".sql"] });
  monacoInstance.languages.setLanguageConfiguration(LANGUAGE_ID, {
    comments: { lineComment: "--", blockComment: ["/*", "*/"] },
    brackets: [
      ["(", ")"],
      ["[", "]"],
      ["{", "}"],
    ],
    autoClosingPairs: [
      { open: "(", close: ")" },
      { open: "[", close: "]" },
      { open: "{", close: "}" },
      { open: '"', close: '"' },
      { open: "'", close: "'" },
    ],
    surroundingPairs: [
      { open: "(", close: ")" },
      { open: "[", close: "]" },
      { open: "{", close: "}" },
      { open: '"', close: '"' },
      { open: "'", close: "'" },
    ],
  });
  const kw = [...new Set([
    ...postgresDescriptor.keywords,
    ...mysqlDescriptor.keywords,
    ...mariadbDescriptor.keywords,
    ...sqlserverDescriptor.keywords,
    ...oracleDescriptor.keywords,
    ...sqliteDescriptor.keywords,
    ...jdbcGenericDescriptor.keywords,
    ...odbcDescriptor.keywords,
  ])];
  const kwPattern = new RegExp(`\\b(?:${kw.join("|")})\\b`, "i");
  const fnPattern = new RegExp(`\\b(?:${COMMON_FUNCTIONS.join("|")})\\b(?=\\s*\\()`, "i");
  const dateLiteralPattern = /\bDATE(?=\s*')/i;
  const sysdatePattern = /\bSYSDATE\b/i;
  monacoInstance.languages.setMonarchTokensProvider(LANGUAGE_ID, {
    defaultToken: "",
    ignoreCase: true,
    brackets: [
      { open: "(", close: ")", token: "delimiter.parenthesis" },
      { open: "[", close: "]", token: "delimiter.bracket" },
      { open: "{", close: "}", token: "delimiter.brace" },
    ],
    keywords: kw,
    functions: COMMON_FUNCTIONS,
    operators: [
      "+", "-", "*", "/", "%", "=", "!=", "<>", "<", ">", "<=", ">=",
      "&&", "||", "::", "|", "&", "^", "~", "<<", ">>",
    ],
    tokenizer: {
      root: [
        [/--.*$/, "comment"],
        [/\/\*/, "comment", "@comment"],
        [/'/, "string", "@string"],
        [/"/, "string.identifier", "@quotedIdentifier"],
        [/`/, "string.identifier", "@backtickIdentifier"],
        [/\[/, "string.identifier", "@bracketIdentifier"],
        [fnPattern, "function"],
        [dateLiteralPattern, "keyword"],
        [sysdatePattern, "function"],
        [kwPattern, "keyword"],
        [/[+\-*/%=<>!&|^~:]+/, "operator"],
        [/[0-9]+(\.[0-9]+)?([eE][+-]?[0-9]+)?/, "number"],
        [/[a-zA-Z_][\w$@#]*/, "identifier"],
      ],
      string: [
        [/[^']+/, "string"],
        [/''/, "string"],
        [/'/, "string", "@pop"],
      ],
      quotedIdentifier: [
        [/[^"]+/, "string.identifier"],
        [/""/, "string.identifier"],
        [/"/, "string.identifier", "@pop"],
      ],
      backtickIdentifier: [
        [/[^`]+/, "string.identifier"],
        [/`/, "string.identifier", "@pop"],
      ],
      bracketIdentifier: [
        [/[^\]]+/, "string.identifier"],
        [/\]\]/, "string.identifier"],
        [/\]/, "string.identifier", "@pop"],
      ],
      comment: [
        [/[^*]+/, "comment"],
        [/\*\//, "comment", "@pop"],
        [/./, "comment"],
      ],
    },
  });
}

export function configureFormatter(
  monacoInstance: typeof monaco,
  dialect: DialectId,
  formatterSettings: FormatterSettings,
  onError?: (message: string) => void,
) {
  function formatRange(editor: monaco.editor.IStandaloneCodeEditor, start: number, end: number) {
    const model = editor.getModel();
    if (!model || start >= end) return;
    try {
      const original = model.getValue().slice(start, end);
      const formatted = formatSql(original, dialect, formatterSettings);
      if (formatted === original) return;
      editor.pushUndoStop();
      editor.executeEdits("omni-format-sql", [{
        range: monacoInstance.Range.fromPositions(model.getPositionAt(start), model.getPositionAt(end)),
        text: formatted,
      }]);
      editor.pushUndoStop();
      // Formatting turns one long line into short ones; a leftover horizontal scroll hides them all.
      const startPosition = model.getPositionAt(start);
      editor.setPosition(startPosition);
      editor.setScrollLeft(0);
      editor.revealLineInCenterIfOutsideViewport(startPosition.lineNumber);
    } catch (error) {
      onError?.(error instanceof Error ? error.message : String(error));
    }
  }

  function formatCurrent(editor: monaco.editor.IStandaloneCodeEditor) {
    const model = editor.getModel();
    const selection = editor.getSelection();
    if (!model) return;
    if (selection && !selection.isEmpty()) {
      formatRange(editor, model.getOffsetAt(selection.getStartPosition()), model.getOffsetAt(selection.getEndPosition()));
      return;
    }
    const position = editor.getPosition();
    const statement = statementAt(splitStatements(model.getValue(), dialect), position ? model.getOffsetAt(position) : 0);
    if (statement) formatRange(editor, statement.start, statement.end);
  }

  function formatCurrentDocument(editor: monaco.editor.IStandaloneCodeEditor) {
    const action = editor.getAction("editor.action.formatDocument");
    void action?.run().catch((error: unknown) => onError?.(error instanceof Error ? error.message : String(error)));
  }

  function matchesKeybinding(
    keybinding: string,
    e: monaco.IKeyboardEvent,
  ): boolean {
    const parsed = parseKeybinding(keybinding);
    const expectedKey = parsed.key.toUpperCase();
    const actualKey = e.browserEvent.key.toUpperCase();
    if (actualKey !== expectedKey) return false;
    const ctrl = e.ctrlKey || e.metaKey;
    if (parsed.ctrl !== ctrl) return false;
    if (parsed.alt !== e.altKey) return false;
    if (parsed.shift !== e.shiftKey) return false;
    return true;
  }

  const formatterRegistration = monacoInstance.languages.registerDocumentFormattingEditProvider(LANGUAGE_ID, {
    provideDocumentFormattingEdits(model) {
      try {
        const formatted = formatSql(model.getValue(), dialect, formatterSettings);
        return [
          {
            range: model.getFullModelRange(),
            text: formatted,
          },
        ];
      } catch (error) {
        onError?.(error instanceof Error ? error.message : String(error));
        return [];
      }
    },
  });

  return {
    formatCurrentDocument,
    formatCurrent,
    matchesKeybinding,
    dispose: () => formatterRegistration.dispose(),
  };
}

export function configureAutocomplete(
  monacoInstance: typeof monaco,
  onAutocompleteRef: { current: AutocompleteCallback | null },
  dialectRef: { current: DialectId } = { current: "jdbc-generic" },
  tagLabelsRef: { current: Readonly<Record<string, string>> } = { current: {} },
): monaco.IDisposable {
  const provider: monaco.languages.CompletionItemProvider = {
    triggerCharacters: [".", " ", "/", '"', "$"],
    async provideCompletionItems(model, position, _context, token) {
      if ((model.getLanguageId?.() === "json") !== (dialectRef.current === "mongodb" && mongoCommandSql(model.getValue()) === null)) return { suggestions: [] };
      const cursor = model.getOffsetAt(position);
      const textBeforeCursor = model.getValue().slice(0, cursor);
      const currentLine = textBeforeCursor.slice(textBeforeCursor.lastIndexOf("\n") + 1);
      const mongoCommand = /^\s*(\/[a-z]*)$/i.exec(currentLine)?.[1];
      if (dialectRef.current === "mongodb" && mongoCommand && "/mongo".startsWith(mongoCommand.toLowerCase())) {
        return { suggestions: [{
          label: "/mongo", kind: monaco.languages.CompletionItemKind.Snippet,
          detail: "SQL → MongoDB · Ctrl+Enter converts without executing",
          insertText: "/mongo\nSELECT ${1:field} FROM ${2:database}.${3:collection} WHERE ${4:field} = ${5:'value'}",
          insertTextRules: monaco.languages.CompletionItemInsertTextRule.InsertAsSnippet,
          range: { startLineNumber: position.lineNumber, endLineNumber: position.lineNumber,
            startColumn: position.column - mongoCommand.length, endColumn: position.column },
        }] };
      }
      const partialCatalogMatch = /^(\s*)(\/[a-z]*)$/i.exec(currentLine);
      const partialCatalog = partialCatalogMatch?.[2];
      if (partialCatalog && "/catalog".startsWith(partialCatalog.toLowerCase())
        && partialCatalog.toLowerCase() !== "/catalog") {
        return {
          suggestions: [{
            label: "/catalog",
            kind: monaco.languages.CompletionItemKind.Keyword,
            detail: "SQL command catalog",
            insertText: "/catalog",
            filterText: "/catalog",
            range: {
              startLineNumber: position.lineNumber,
              endLineNumber: position.lineNumber,
              startColumn: position.column - partialCatalog.length,
              endColumn: position.column,
            },
          }],
        };
      }
      const catalogMatch = /^(\s*)(\/catalog)(?:\s+(.*))?$/i.exec(currentLine);
      if (catalogMatch) {
        const invocation = currentLine.slice(catalogMatch[1]?.length ?? 0);
        const query = catalogMatch[3] ?? "";
        const range = {
          startLineNumber: position.lineNumber,
          endLineNumber: position.lineNumber,
          startColumn: position.column - invocation.length,
          endColumn: position.column,
        };
        return {
          suggestions: searchSqlCommands(commandsForDialect(dialectRef.current), query, "all").map((command, index) => ({
            label: command.title,
            kind: monaco.languages.CompletionItemKind.Snippet,
            detail: command.description,
            documentation: { value: `\`\`\`sql\n${command.sql}\n\`\`\`` },
            filterText: query ? invocation : `/catalog ${command.title}`,
            insertText: command.sql,
            sortText: `!catalog:${String(index).padStart(3, "0")}`,
            range,
          })),
        };
      }
      const word = model.getWordUntilPosition(position);
      const onAutocomplete = onAutocompleteRef.current;
      let suggestions: Suggestion[] = [];
      const abortController = new AbortController();
      const cancellationDisposable = token.onCancellationRequested(() => abortController.abort());
      try {
        if (token.isCancellationRequested) return { suggestions: [] };
        if (onAutocomplete) suggestions = (await onAutocomplete(cursor, model.getValue(), abortController.signal)) ?? [];
        if (abortController.signal.aborted) return { suggestions: [] };
      } catch {
        suggestions = [];
      } finally {
        cancellationDisposable.dispose();
      }
      const jsonContext = dialectRef.current === "mongodb" && mongoCommandSql(model.getValue()) === null ? mongoCompletionContext(model.getValue(), cursor) : null;
      const jsonStart = jsonContext ? model.getPositionAt(jsonContext.start) : null;
      const jsonEnd = jsonContext ? model.getPositionAt(cursor + (/^(?:\\.|[^"\\])*/.exec(model.getValue().slice(cursor))?.[0].length ?? 0)) : null;
      const range = {
        startLineNumber: jsonStart?.lineNumber ?? position.lineNumber,
        endLineNumber: jsonEnd?.lineNumber ?? position.lineNumber,
        startColumn: jsonStart?.column ?? word.startColumn,
        endColumn: jsonEnd?.column ?? word.endColumn,
      };
      const relevanceRanks = new Map(
        [...new Set(suggestions.map((s) => s.relevance))]
          .sort((a, b) => b - a)
          .map((relevance, rank) => [relevance, rank] as const),
      );
      const relevanceWidth = String(Math.max(relevanceRanks.size - 1, 0)).length;
      const indexWidth = String(Math.max(suggestions.length - 1, 0)).length;
      return {
        suggestions: suggestions.map((s, i) => ({
          label: s.tag ? { label: s.label, description: tagLabelsRef.current[s.tag] ?? s.tag } : s.label,
          kind: mapKind(s.kind),
          detail: s.detail,
          ...(s.documentation ? { documentation: { value: s.documentation } } : {}),
          filterText: s.filterText,
          insertText: s.insertText ?? s.label,
          insertTextRules:
            s.insertText && (s.insertText.includes("$1") || s.insertText.includes("$2"))
              ? monaco.languages.CompletionItemInsertTextRule.InsertAsSnippet
              : undefined,
          // `!omni:` sorts before normal identifier text generated by Monaco's
          // word-based provider, while the remaining fields preserve relevance
          // and stable ordering among contextual database suggestions.
          sortText: `!omni:${String(relevanceRanks.get(s.relevance) ?? relevanceRanks.size)
            .padStart(relevanceWidth, "0")}:${String(i).padStart(indexWidth, "0")}`,
          range,
        })),
      };
    },
  };
  const registrations = [LANGUAGE_ID, "json"].map((language) => monacoInstance.languages.registerCompletionItemProvider(language, provider));
  return { dispose: () => registrations.forEach((registration) => registration.dispose()) };
}
