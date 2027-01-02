// Bare Node builtins do not resolve without the node: prefix.
import path from "path";
if (!path.sep) {
  throw new Error("missing separator");
}
