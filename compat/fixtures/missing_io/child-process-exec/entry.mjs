// Subprocess I/O is outside the Week 12 node:fs scope.
import { execFileSync } from "node:child_process";

const output = execFileSync("echo", ["sinter"], { encoding: "utf8" });
if (!output.includes("sinter")) {
  throw new Error("unexpected output");
}
