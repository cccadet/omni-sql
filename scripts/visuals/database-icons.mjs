/* global console */
// Writes docs/images/database-icons from the marks the app draws
// (apps/omni-sql/src/chrome.rs). Run from the repository root after changing them.
import fs from "node:fs";

const source = fs.readFileSync("apps/omni-sql/src/chrome.rs", "utf8");
const out = "docs/images/database-icons";
fs.rmSync(out, { recursive: true, force: true });
fs.mkdirSync(out, { recursive: true });
let count = 0;
for (const [, dialect, product, svg] of source.matchAll(/(?:Dialect::(\w+)|"(\w+)") => r##"(<svg[\s\S]*?<\/svg>)"##/g)) {
  fs.writeFileSync(`${out}/${(dialect ?? product).toLowerCase()}.svg`, `${svg}\n`);
  count += 1;
}
console.log(`Wrote ${count} icons to ${out}`);
