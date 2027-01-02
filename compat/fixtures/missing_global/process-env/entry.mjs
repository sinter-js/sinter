// Reads a Node global that Sinter does not provide.
const mode = process.env.NODE_ENV || "production";
if (!mode) {
  throw new Error("empty mode");
}
