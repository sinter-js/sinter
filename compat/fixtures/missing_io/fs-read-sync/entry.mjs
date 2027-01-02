// Minimal node:fs read path; Week 12 read-only target.
import { readFileSync } from "node:fs";

const text = readFileSync("./data.txt", "utf8").trim();
if (text !== "sinter-fixture-read") {
  throw new Error(`unexpected content: ${text}`);
}
