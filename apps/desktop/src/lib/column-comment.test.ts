import { describe, expect, it } from "vitest";
import { columnCommentAt } from "./column-comment";
import type { RelationInfo } from "./backend";

const column = (name: string, description?: string) => ({ name, dataType: "VARCHAR2", nullable: true, isPrimaryKey: false, ...(description ? { description } : {}) });
const relations: RelationInfo[] = [
  { schema: "DW", name: "DIM_CLIENTE", kind: "table", columns: [column("ID"), column("NM_CLIENTE", "Nome completo do cliente")] },
  { schema: "DW", name: "FATO_VENDA", kind: "table", columns: [column("ID", "Identificador da venda"), column("ID_CLIENTE", "Cliente da venda")] },
];

describe("columnCommentAt", () => {
  const sql = "SELECT c.NM_CLIENTE, v.ID\nFROM DW.FATO_VENDA v\nJOIN DW.DIM_CLIENTE AS c ON c.ID = v.ID_CLIENTE";

  it("resolves aliases and bare names to the tables the query reads", () => {
    expect(columnCommentAt(sql, { line: 1, column: 12 }, relations)).toEqual({ label: "DIM_CLIENTE.NM_CLIENTE", comment: "Nome completo do cliente" });
    // The alias decides between two tables with an ID column.
    expect(columnCommentAt(sql, { line: 1, column: 24 }, relations)).toEqual({ label: "FATO_VENDA.ID", comment: "Identificador da venda" });
    expect(columnCommentAt(sql, { line: 3, column: 35 }, relations)).toBeNull();
    expect(columnCommentAt(sql, { line: 3, column: 45 }, relations)?.comment).toBe("Cliente da venda");
    expect(columnCommentAt("SELECT nm_cliente FROM dim_cliente", { line: 1, column: 9 }, relations)?.label).toBe("DIM_CLIENTE.NM_CLIENTE");
  });

  it("stays empty for keywords, unknown tables and missing metadata", () => {
    expect(columnCommentAt(sql, { line: 2, column: 2 }, relations)).toBeNull();
    expect(columnCommentAt("SELECT NM_CLIENTE FROM outra", { line: 1, column: 9 }, relations)).toBeNull();
    expect(columnCommentAt(sql, { line: 1, column: 12 }, undefined)).toBeNull();
    expect(columnCommentAt(sql, null, relations)).toBeNull();
  });
});
