//! The serve JS harness and the synthetic wrapper module.
//!
//! The harness is evaluated once per worker before the entry graph. It owns
//! the installed handler, bridges the plain JSON request/reply protocol with
//! web `Request`/`Response`, and exposes a generation counter so a timed-out
//! request cannot settle a later one. Split out of the original single-file
//! `serve.rs`; the harness source is a Week 9 contract artifact.

use sinter_core::{HostModule, HostModuleGraph};

/// Filename of the synthetic wrapper module appended to the entry graph.
pub(crate) const SERVE_WRAPPER_FILENAME: &str = "<sinter-serve-entry>";

/// Synthetic wrapper module: imports the entry's default export and installs
/// it into the serve harness before normal evaluation returns.
pub(crate) const SERVE_WRAPPER_JS: &str = "\
import handler from 'sinter:entry';
globalThis.__sinterServeHarness.install(handler);
";

/// Harness evaluated once per worker after extensions are registered and
/// before the entry graph. It owns the installed handler, bridges the plain
/// JSON request/reply protocol with web `Request`/`Response`, and exposes a
/// generation counter so a timed-out request cannot settle a later one.
pub(crate) const SERVE_HARNESS_JS: &str = r#"
(() => {
  const state = {
    handler: null,
    generation: 0,
    pending: false,
    result: '',
  };

  function install(handler) {
    if (typeof handler !== 'function') {
      throw new TypeError(
        'sinter serve: entry module must default-export a handler function',
      );
    }
    state.handler = handler;
  }

  function reset() {
    state.generation += 1;
    state.pending = false;
    state.result = '';
  }

  function replyFromResponse(response) {
    const headers = {};
    for (const [name, value] of response.headers) {
      headers[name] = value;
    }
    return response.text().then((body) => ({
      ok: true,
      status: response.status,
      headers,
      body,
    }));
  }

  function toReply(value) {
    if (typeof value === 'string') {
      return {
        ok: true,
        status: 200,
        headers: { 'content-type': 'text/plain; charset=utf-8' },
        body: value,
      };
    }
    if (
      value !== null &&
      typeof value === 'object' &&
      typeof value.status === 'number' &&
      typeof value.body === 'string'
    ) {
      const headers = {};
      if (value.headers !== null && typeof value.headers === 'object') {
        for (const [name, headerValue] of Object.entries(value.headers)) {
          headers[String(name).toLowerCase()] = String(headerValue);
        }
      }
      return { ok: true, status: value.status, headers, body: value.body };
    }
    throw new TypeError(
      'sinter serve: handler must return a Response, a string, or an object with numeric status and string body',
    );
  }

  function describeError(error) {
    if (error !== null && typeof error === 'object') {
      return {
        name: typeof error.name === 'string' ? error.name : 'Error',
        code: typeof error.code === 'string' ? error.code : '',
        message: typeof error.message === 'string' ? error.message : String(error),
      };
    }
    return { name: 'Error', code: '', message: String(error) };
  }

  function start(requestJson) {
    if (state.handler === null) {
      throw new TypeError('sinter serve: handler is not installed');
    }
    if (state.pending) {
      throw new Error('sinter serve: a request is already in flight on this worker');
    }
    state.pending = true;
    state.result = '';
    const generation = state.generation;
    const spec = JSON.parse(requestJson);
    const init = { method: spec.method, headers: spec.headers };
    if (
      spec.body !== null &&
      spec.body !== undefined &&
      spec.method !== 'GET' &&
      spec.method !== 'HEAD'
    ) {
      init.body = spec.body;
    }
    Promise.resolve()
      .then(() => state.handler(new Request(spec.url, init)))
      .then((value) => {
        if (value instanceof Response) {
          return replyFromResponse(value);
        }
        return toReply(value);
      })
      .then(
        (reply) => {
          if (state.generation !== generation) {
            return;
          }
          state.result = JSON.stringify(reply);
          state.pending = false;
        },
        (error) => {
          if (state.generation !== generation) {
            return;
          }
          state.result = JSON.stringify({ ok: false, error: describeError(error) });
          state.pending = false;
        },
      );
  }

  function takeResult() {
    if (state.pending) {
      return '';
    }
    const result = state.result;
    state.result = '';
    return result;
  }

  globalThis.__sinterServeHarness = { install, start, takeResult, reset };
})();
"#;

/// Appends a synthetic wrapper module that installs the entry's default export
/// into the serve harness, keeping the compiled graph plain data.
pub(crate) fn wrap_graph_for_serve(graph: &HostModuleGraph) -> HostModuleGraph {
    let mut wrapped = graph.clone();
    let entry = wrapped.entry;
    let wrapper = wrapped.modules.len();
    wrapped.modules.push(HostModule {
        filename: SERVE_WRAPPER_FILENAME.to_owned(),
        code: SERVE_WRAPPER_JS.to_owned(),
        dependencies: vec!["sinter:entry".to_owned()],
        edges: vec![entry],
        builtin_dependencies: Vec::new(),
    });
    wrapped.entry = wrapper;
    wrapped
}

/// Encodes `value` as a JS string literal (JSON string syntax, with the two
/// ECMAScript line-separator code points escaped even though ES2019 allows
/// them literally).
///
/// The line-separator pass only re-allocates when those code points are
/// actually present; the common case is exactly one allocation for the
/// serialized string.
pub(crate) fn js_string_literal(value: &str) -> String {
    let mut literal = serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_owned());
    if literal.contains('\u{2028}') || literal.contains('\u{2029}') {
        literal = literal
            .replace('\u{2028}', "\\u2028")
            .replace('\u{2029}', "\\u2029");
    }
    literal
}

/// Builds the full `start(...)` dispatch script for a JSON request spec with
/// exactly two allocations (the serialized literal and the script buffer).
pub(crate) fn start_handler_script(spec_text: &str) -> String {
    let literal = js_string_literal(spec_text);
    let mut script =
        String::with_capacity("globalThis.__sinterServeHarness.start(".len() + literal.len() + 1);
    script.push_str("globalThis.__sinterServeHarness.start(");
    script.push_str(&literal);
    script.push(')');
    script
}

#[cfg(test)]
mod tests {
    use super::{
        SERVE_WRAPPER_FILENAME, SERVE_WRAPPER_JS, js_string_literal, start_handler_script,
        wrap_graph_for_serve,
    };
    use sinter_core::{HostModule, HostModuleGraph};

    #[test]
    fn wrapper_module_installs_the_entry_default_export() {
        let graph = HostModuleGraph {
            entry: 0,
            modules: vec![HostModule {
                filename: "entry.ts".to_owned(),
                code: "export default () => 'ok'".to_owned(),
                dependencies: Vec::new(),
                edges: Vec::new(),
                builtin_dependencies: Vec::new(),
            }],
        };
        let wrapped = wrap_graph_for_serve(&graph);
        assert_eq!(wrapped.entry, 1, "the wrapper becomes the entry");
        assert_eq!(wrapped.modules.len(), 2);
        let wrapper = &wrapped.modules[1];
        assert_eq!(wrapper.filename, SERVE_WRAPPER_FILENAME);
        assert_eq!(wrapper.dependencies, vec!["sinter:entry".to_owned()]);
        assert_eq!(wrapper.edges, vec![0], "wrapper imports the original entry");
        assert_eq!(wrapper.code, SERVE_WRAPPER_JS);
    }

    #[test]
    fn string_literal_survives_json_hostile_and_line_separator_code_points() {
        let raw = "say \"hi\"\n\ttab \u{2028} \u{2029} \\ end";
        let literal = js_string_literal(raw);
        assert!(literal.starts_with('"') && literal.ends_with('"'));
        assert!(literal.contains("\\n"));
        assert!(literal.contains("\\\""));
        assert!(literal.contains("\\u2028"));
        assert!(literal.contains("\\u2029"));
        assert!(literal.contains("\\\\"));
        // Round-trips through a JSON parser (same string syntax as JS).
        let parsed: String = serde_json::from_str(&literal).expect("valid JSON string");
        assert_eq!(parsed, raw);
    }

    #[test]
    fn start_handler_script_round_trips_the_spec_through_one_literal() {
        let spec =
            r#"{"method":"GET","url":"http://127.0.0.1:8080/ping","headers":{},"body":null}"#;
        let script = start_handler_script(spec);
        let prefix = "globalThis.__sinterServeHarness.start(";
        assert!(script.starts_with(prefix), "{script}");
        assert!(script.ends_with(')'), "{script}");
        let literal = &script[prefix.len()..script.len() - 1];
        let parsed: String = serde_json::from_str(literal).expect("valid JSON literal");
        assert_eq!(parsed, spec);
    }

    #[test]
    fn start_handler_script_survives_hostile_characters() {
        let hostile = "say \"hi\"\n\ttab \u{2028} \u{2029} \\ end</script>";
        let script = start_handler_script(hostile);
        assert!(script.contains("\\u2028"));
        assert!(script.contains("\\u2029"));
        let literal = &script["globalThis.__sinterServeHarness.start(".len()..script.len() - 1];
        let parsed: String = serde_json::from_str(literal).expect("valid JSON literal");
        assert_eq!(parsed, hostile);
    }
}
