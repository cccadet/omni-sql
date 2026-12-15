import type { ConnectionConfig } from "@omni-sql/ts-types";
import { dialectDescriptor } from "@omni-sql/dialect-descriptors";
import { analyzeExecutionRisk, tokenize } from "@omni-sql/autocomplete-engine";
import { RpcValidationError } from "./rpc-errors.ts";

export function assertExecutionRiskAccepted(
  sql: string,
  dialect: ConnectionConfig["dialect"],
  accepted: boolean | undefined,
): void {
  if (analyzeExecutionRisk(sql, dialect).level !== "none" && accepted !== true) {
    throw new RpcValidationError("query.run requires explicit confirmation for destructive SQL");
  }
}

export function assertSafeExplainSql(sql: string, dialect: ConnectionConfig["dialect"]): void {
  const descriptor = dialectDescriptor(dialect);
  const tokens = tokenize(sql, descriptor).filter((token) =>
    token.type !== "whitespace" && token.type !== "comment" && token.type !== "eof",
  );
  if (tokens.length === 0) throw new RpcValidationError("EXPLAIN requires a SELECT query");

  const separators = tokens.filter((token) => token.type === "punct" && token.value === descriptor.statementSeparator);
  if (separators.length > 1 || (separators.length === 1 && separators[0] !== tokens.at(-1))) {
    throw new RpcValidationError("EXPLAIN accepts a single statement");
  }

  const words = tokens.map((token) => token.value.toUpperCase());
  if (words[0] !== "SELECT" && words[0] !== "WITH") {
    throw new RpcValidationError("EXPLAIN accepts only SELECT queries");
  }
  if (["INSERT", "UPDATE", "DELETE", "MERGE", "CALL", "DO", "COPY"].some((word) => words.includes(word))) {
    throw new RpcValidationError("EXPLAIN does not accept statements that modify data");
  }
  if (words.some((word, index) => word === "FOR" && words[index + 1] === "UPDATE")) {
    throw new RpcValidationError("EXPLAIN does not accept locking reads (FOR UPDATE)");
  }
}

export function assertEndpointHasNoEmbeddedCredentials(config: ConnectionConfig): void {
  if (config.dialect === "mongodb") {
    if (!/^mongodb(?:\+srv)?:\/\//i.test(config.endpoint) || /@/.test(config.endpoint.split("?")[0]!) || /[\r\n]/.test(config.endpoint)) {
      throw new RpcValidationError("MongoDB URI must use mongodb:// or mongodb+srv:// without embedded credentials; use the user and password fields");
    }
    return;
  }
  if (config.dialect === "odbc") {
    if (/(?:^|;)\s*(?:PWD|PASSWORD|UID|USER(?:NAME)?)\s*=/iu.test(config.endpoint)) {
      throw new RpcValidationError("endpoint ODBC não pode incluir usuário ou senha; use os campos de conexão");
    }
    return;
  }
  if (config.dialect === "flight-sql") {
    if (/^[^/?#]*:\/\/[^/?#]*@/u.test(config.endpoint.trim())) {
      throw new RpcValidationError("endpoint Arrow Flight não pode incluir usuário ou senha; use os campos de conexão");
    }
    return;
  }
  if (config.dialect !== "postgres" && config.dialect !== "mysql" && config.dialect !== "mariadb") return;
  if (!/^(postgres(?:ql)?|mysql|mariadb):\/\//i.test(config.endpoint)) return;
  let endpoint: URL;
  try {
    endpoint = new URL(config.endpoint);
  } catch {
    return;
  }
  if (endpoint.username || endpoint.password) {
    throw new RpcValidationError("endpoint não pode incluir usuário ou senha; use os campos de conexão");
  }
}

/** Removes legacy URI userinfo after its password has been moved to the keyring. */
export function extractLegacyEndpointCredentials(
  config: ConnectionConfig,
): { config: ConnectionConfig; password?: string } | null {
  if (config.dialect !== "postgres" && config.dialect !== "mysql" && config.dialect !== "mariadb") return null;
  if (!/^(postgres(?:ql)?|mysql|mariadb):\/\//i.test(config.endpoint)) return null;
  let endpoint: URL;
  try {
    endpoint = new URL(config.endpoint);
  } catch {
    return null;
  }
  if (!endpoint.username && !endpoint.password) return null;

  const user = config.user || decodeURIComponent(endpoint.username);
  let password: string | undefined;
  try {
    password = endpoint.password ? decodeURIComponent(endpoint.password) : undefined;
  } catch {
    password = endpoint.password || undefined;
  }
  endpoint.username = "";
  endpoint.password = "";
  return { config: { ...config, endpoint: endpoint.toString(), user }, password };
}
