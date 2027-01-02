// Outside NODE_BUILTIN_ALLOW_LIST (node:events, node:path).
import { createHash } from "node:crypto";
if (typeof createHash !== "function") {
  throw new Error("unexpected");
}
