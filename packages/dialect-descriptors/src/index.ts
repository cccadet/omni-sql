import type { DialectId } from "@omni-sql/ts-types";

/**
 * Descritor por dialeto: ponto de amarra entre o lexer (autocomplete-engine)
 * e os adaptadores. O lexer permanece agnóstico de banco; apenas consulta o
 * descritor para tolerar particularidades sintáticas.
 */
export interface DialectDescriptor {
  readonly dialect: DialectId;
  /** Palavras reservadas em uppercase. */
  readonly keywords: ReadonlySet<string>;
  /** Separador de statements (típico: ";"); Oracle também aceita "/". */
  readonly statementSeparator: string;
  /** Alternativos (ex: Oracle "/"). Vazio se nenhum. */
  readonly alternativeStatementSeparators: readonly string[];
  /** Caracteres de quote de identificador (ex: `"` (ANSI), `` ` `` (MySQL), `[` `]` (MSSQL)). */
  readonly identifierQuoteChars: readonly string[];
  /** Pares de abertura/fechamento; um dialeto pode aceitar estilos alternativos. */
  readonly identifierQuotePairs?: readonly (readonly [string, string])[];
  /** Limite de tamanho de nome de identificador (null se desconhecido). */
  readonly identifierMaxLength: number | null;
  /** Prefixo de comentário de linha. */
  readonly lineComment: readonly string[];
  /** Delimitadores de comentário de bloco. */
  readonly blockComment: readonly [string, string];
  /** Sufixo de statements em lotes (ex: T-SQL `GO`). */
  readonly batchTerminator: string | null;
}

const ANSI_KEYWORDS = [
  "SELECT", "FROM", "WHERE", "JOIN", "INNER", "LEFT", "RIGHT", "FULL", "OUTER",
  "ON", "AS", "GROUP", "BY", "ORDER", "HAVING", "LIMIT", "OFFSET", "FETCH", "FIRST", "ROWS", "ONLY", "UNION",
  "INSERT", "UPDATE", "DELETE", "WITH", "RECURSIVE", "AND", "OR", "NOT", "NULL",
  "IS", "IN", "BETWEEN", "LIKE", "CASE", "WHEN", "THEN", "ELSE", "END", "DISTINCT",
  "ALL", "ANY", "EXISTS", "TRUE", "FALSE", "ASC", "DESC", "CROSS", "NATURAL", "USING",
  "VALUES", "INTO", "DEFAULT", "PRIMARY", "KEY", "FOREIGN", "REFERENCES",
  "CONSTRAINT", "UNIQUE", "CHECK", "CREATE", "TABLE", "VIEW", "ALTER", "DROP",
  "INDEX", "SET", "BEGIN", "COMMIT", "ROLLBACK", "TRANSACTION", "FUNCTION",
  "PROCEDURE", "RETURN", "RETURNS", "DECLARE", "CAST", "AS", "EXPLAIN",
] as const;

const ANSI_BLOCK: [string, string] = ["/*", "*/"];

const PG_KEYWORDS = new Set([
  ...ANSI_KEYWORDS,
  "RETURNING", "ILIKE", "SIMILAR", "OVERLAY", "ARRAY", "ROW", "GENERATED",
  "RETURN", "LANGUAGE", "STRICT", "VOLATILE", "STABLE", "IMMUTABLE",
  "SERIAL", "BIGSERIAL", "SMALLSERIAL", "UUID", "JSONB", "JSON",
]);

const MSSQL_KEYWORDS = new Set([
  ...ANSI_KEYWORDS,
  "TOP", "GO", "MERGE", "OUTPUT", "PIVOT", "UNPIVOT", "APPLY", "OUTPUT",
  "TRY", "CATCH", "THROW", "XML", "ROW", "TABLESAMPLE", "AT", "TIME", "ZONE",
]);

const ORACLE_KEYWORDS = new Set([
  ...ANSI_KEYWORDS,
  "ROWNUM", "SYSDATE", "DUAL", "LEVEL", "CONNECT", "PRIOR", "START", "MINUS",
  "XE", "PACKAGE", "BODY", "PROC", "CURSOR", "LOOP", "EXCEPTION", "RAISE",
  "ROWTYPE", "BULK", "RETURNING", "AT", "TIMESTAMP", "GRANT", "REVOKE",
  "PRIVILEGES", "ROLE", "ADMIN", "OPTION",
]);

const MYSQL_KEYWORDS = new Set([
  ...ANSI_KEYWORDS,
  "LIMIT", "SHOW", "DESCRIBE", "EXPLAIN", "STRAIGHT_JOIN", "USE", "FORCE",
  "IGNORE", "SQL_CALC_FOUND_ROWS", "SEPARATOR", "AUTO_INCREMENT",
]);

const SQLITE_KEYWORDS = new Set([
  ...ANSI_KEYWORDS,
  "PRAGMA", "ATTACH", "DETACH", "VACUUM", "AUTOINCREMENT", "GLOB", "REGEXP",
  "WITHOUT", "CONFLICT", "REPLACE", "ABORT", "IGNORE", "RETURNING", "INDEXED",
  "TEMP", "TEMPORARY", "IF", "REINDEX", "ANALYZE", "TRIGGER",
]);

function ansiLike(
  dialect: DialectId,
  keywords: ReadonlySet<string>,
  opts: {
    identifierQuoteChars: readonly string[];
    identifierQuotePairs?: readonly (readonly [string, string])[];
    batchTerminator?: string | null;
    alternativeStatementSeparators?: readonly string[];
  },
): DialectDescriptor {
  return {
    dialect,
    keywords,
    statementSeparator: ";",
    alternativeStatementSeparators: opts.alternativeStatementSeparators ?? [],
    identifierQuoteChars: opts.identifierQuoteChars,
    identifierQuotePairs: opts.identifierQuotePairs ?? opts.identifierQuoteChars.map((q) => [q, q] as const),
    identifierMaxLength: 63,
    lineComment: ["--"],
    blockComment: ANSI_BLOCK,
    batchTerminator: opts.batchTerminator ?? null,
  };
}

export const postgresDescriptor: DialectDescriptor = ansiLike("postgres", PG_KEYWORDS, {
  identifierQuoteChars: ['"'],
});

export const mysqlDescriptor: DialectDescriptor = ansiLike("mysql", MYSQL_KEYWORDS, {
  identifierQuoteChars: ["`", '"'],
});

export const mariadbDescriptor: DialectDescriptor = {
  ...ansiLike("mariadb", MYSQL_KEYWORDS, { identifierQuoteChars: ["`", '"'] }),
  dialect: "mariadb",
};

export const sqlserverDescriptor: DialectDescriptor = {
  ...ansiLike("sqlserver", MSSQL_KEYWORDS, {
    identifierQuoteChars: ['[', "]"],
    identifierQuotePairs: [["[", "]"]],
    batchTerminator: "GO",
  }),
  identifierMaxLength: 128,
  lineComment: ["--"],
};

export const oracleDescriptor: DialectDescriptor = {
  ...ansiLike("oracle", ORACLE_KEYWORDS, {
    identifierQuoteChars: ['"'],
    alternativeStatementSeparators: ["/"],
  }),
  identifierMaxLength: 30,
  lineComment: ["--"],
};

/** SQLite aceita `"x"` (canônico), `` `x` `` e `[x]`; nomes não têm limite de tamanho. */
export const sqliteDescriptor: DialectDescriptor = {
  ...ansiLike("sqlite", SQLITE_KEYWORDS, {
    identifierQuoteChars: ['"', "`", "[", "]"],
    identifierQuotePairs: [['"', '"'], ["`", "`"], ["[", "]"]],
  }),
  identifierMaxLength: null,
};

export const jdbcGenericDescriptor: DialectDescriptor = ansiLike("jdbc-generic", new Set(ANSI_KEYWORDS), {
  identifierQuoteChars: ['"'],
});

export const odbcDescriptor: DialectDescriptor = ansiLike("odbc", new Set(ANSI_KEYWORDS), {
  identifierQuoteChars: ['"'],
});

export const flightSqlDescriptor: DialectDescriptor = ansiLike("flight-sql", new Set(ANSI_KEYWORDS), {
  identifierQuoteChars: ['"'],
});

export const s3Descriptor: DialectDescriptor = ansiLike("s3", new Set(ANSI_KEYWORDS), {
  identifierQuoteChars: ['"'],
});

export const duckdbDescriptor: DialectDescriptor = ansiLike("duckdb", new Set(ANSI_KEYWORDS), {
  identifierQuoteChars: ['"'],
});

const REGISTRY = {
  postgres: postgresDescriptor,
  mysql: mysqlDescriptor,
  mariadb: mariadbDescriptor,
  sqlserver: sqlserverDescriptor,
  oracle: oracleDescriptor,
  sqlite: sqliteDescriptor,
  "jdbc-generic": jdbcGenericDescriptor,
  odbc: odbcDescriptor,
  "flight-sql": flightSqlDescriptor,
  s3: s3Descriptor,
  duckdb: duckdbDescriptor,
  mongodb: { ...duckdbDescriptor, dialect: "mongodb", keywords: new Set() },
} satisfies Record<DialectId, DialectDescriptor>;

export function dialectDescriptor(dialect: DialectId): Readonly<DialectDescriptor> {
  return REGISTRY[dialect];
}

/**
 * Cerca `name` com o quote de identificador canônico do dialeto, escapando
 * o próprio caractere de fechamento por dobra (`""`, `` `` ``, `]]`).
 *
 * Não deriva isto de `identifierQuoteChars` porque o campo mistura dois
 * sentidos diferentes por dialeto: para `sqlserver` os dois chars são um
 * par assimétrico (`[`...`]`); para `mysql`/`mariadb` são dois ESTILOS
 * alternativos aceitos (`` ` `` OU `"`, cada um auto-fechado). Não dá pra
 * distinguir os dois casos só olhando o array — por isso o switch explícito.
 */
export function quoteIdentifier(descriptor: DialectDescriptor, name: string): string {
  switch (descriptor.dialect) {
    case "sqlserver":
      return `[${name.replace(/]/g, "]]")}]`;
    case "mysql":
    case "mariadb":
      return `\`${name.replace(/`/g, "``")}\``;
    default:
      return `"${name.replace(/"/g, '""')}"`;
  }
}

/**
 * Indica quando um identificador precisa do delimitador canônico do dialeto.
 * Para nomes vindos de metadados, também preserva a caixa que seria normalizada
 * pelo PostgreSQL (lowercase) ou Oracle (uppercase) sem delimitadores.
 */
export function identifierNeedsQuote(
  descriptor: DialectDescriptor,
  name: string,
  metadataIdentifier = true,
): boolean {
  if (!/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(name) || descriptor.keywords.has(name.toUpperCase())) return true;
  if (!metadataIdentifier) return false;
  if (descriptor.dialect === "postgres") return name !== name.toLowerCase();
  if (descriptor.dialect === "oracle") return name !== name.toUpperCase();
  return false;
}

/** Retorna o identificador sem delimitadores quando eles não são necessários. */
export function formatIdentifier(
  descriptor: DialectDescriptor,
  name: string,
  metadataIdentifier = true,
): string {
  return identifierNeedsQuote(descriptor, name, metadataIdentifier) ? quoteIdentifier(descriptor, name) : name;
}
export { duckdbFunctions } from "./duckdb-functions.ts";
