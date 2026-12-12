import { expect, test } from "vitest";
import { textToInsertAtCursor } from "./insert-text";

test("statements go on their own lines, plain names stay inline", () => {
  expect(textToInsertAtCursor("orders", "SELECT * FROM ", "", false)).toBe("orders");
  expect(textToInsertAtCursor("SELECT 1;", "SELECT 2;", " -- note", true)).toBe("\nSELECT 1;\n");
  expect(textToInsertAtCursor("SELECT 1;", "   ", "", true)).toBe("SELECT 1;");
  expect(textToInsertAtCursor("a\nb", "x", "", false)).toBe("\na\nb");
  expect(textToInsertAtCursor("a\nb", "", "y", false)).toBe("a\nb\n");
});
