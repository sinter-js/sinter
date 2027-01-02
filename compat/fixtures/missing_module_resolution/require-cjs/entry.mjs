// CommonJS require() is rejected by the ESM-only loader.
const dep = require("./dep.cjs");
if (dep.name !== "sinter-fixture-cjs") {
  throw new Error("unexpected dependency");
}
