/**
 * Text to insert at the cursor: a statement (or any multi-line text) goes on its
 * own lines instead of gluing onto the text before or after the cursor.
 */
export function textToInsertAtCursor(text: string, before: string, after: string, asStatement = false): string {
  if (!asStatement && !text.includes("\n")) return text;
  let insert = text;
  if (before.trim() !== "") insert = `\n${insert}`;
  if (after.trim() !== "") insert = `${insert}\n`;
  return insert;
}
