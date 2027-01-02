// node:fs/promises is a deep specifier deferred beyond Week 12.
import { readFile } from "node:fs/promises";

const text = (await readFile("./data.txt", "utf8")).trim();
if (text !== "sinter-fixture-read") {
  throw new Error(`unexpected content: ${text}`);
}
