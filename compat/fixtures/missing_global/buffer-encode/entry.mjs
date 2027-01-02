// Node Buffer global is absent in the current runtime.
const encoded = Buffer.from("sinter").toString("hex");
if (encoded.length === 0) {
  throw new Error("empty encoding");
}
