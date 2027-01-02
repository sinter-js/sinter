// Write side of node:fs stays out of the Week 12 read-only subset.
import { writeFileSync } from "node:fs";

writeFileSync("./out.txt", "sinter-fixture-write\n");
