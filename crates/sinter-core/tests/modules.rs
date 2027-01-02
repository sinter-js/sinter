//! Acceptance tests for ESM module execution (`RuntimeCore::eval_module_graph`).

use sinter_core::{
    BuiltinModules, CompletionValue, Extension, HostModule, HostModuleGraph, OpDescriptor, OpError,
    OpInvocation, OpResult, OpState, RuntimeCore, SinterError,
};

fn module(
    filename: &str,
    code: &str,
    dependencies: &[&str],
    edges: Vec<usize>,
    builtin_dependencies: &[&str],
) -> HostModule {
    HostModule {
        filename: filename.to_owned(),
        code: code.to_owned(),
        dependencies: dependencies.iter().map(|s| (*s).to_owned()).collect(),
        edges,
        builtin_dependencies: builtin_dependencies
            .iter()
            .map(|s| (*s).to_owned())
            .collect(),
    }
}

fn eval_string(core: &mut RuntimeCore, source: &str) -> String {
    let value = core
        .eval_script("check.js", source)
        .expect("check script evaluates");
    core.value_to_string(value).expect("string conversion")
}

fn runtime() -> RuntimeCore {
    RuntimeCore::new().expect("runtime")
}

// ---------------------------------------------------------------------------
// 1. Single module: exports + side effect
// ---------------------------------------------------------------------------

#[test]
fn single_module_runs_side_effect_and_returns_namespace() {
    let mut core = runtime();
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "single.js",
            "export const answer = 42; export default 'd'; globalThis.__single = (globalThis.__single || 0) + 1;",
            &[],
            vec![],
            &[],
        )],
    };
    let namespace = core
        .eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect("graph evaluates");
    assert!(namespace.is_object(), "returns the entry namespace object");
    assert_eq!(core.pending_promise_count(), 0);
    assert_eq!(
        eval_string(&mut core, "String(globalThis.__single)"),
        "1",
        "module top-level ran exactly once"
    );
}

// ---------------------------------------------------------------------------
// 2. Multi-file imports, diamond sharing and ./a vs ./a.ts identity
// ---------------------------------------------------------------------------

#[test]
fn diamond_and_extension_alias_share_one_instance() {
    let mut core = runtime();
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![
            // 0: entry imports ./a and ./a.ts (same node 1) and ./c (node 2)
            module(
                "entry.js",
                "import { a } from './a'; import { b } from './a.ts'; import { c } from './c';\n\
                 globalThis.__entry = `${a}:${b}:${c}`; export const ok = true;",
                &["./a", "./a.ts", "./c"],
                vec![1, 1, 2],
                &[],
            ),
            // 1: a imports ./c too (diamond)
            module(
                "a.js",
                "import { c } from './c';\n\
                 globalThis.__aRuns = (globalThis.__aRuns || 0) + 1;\n\
                 export const a = 'A' + c; export const b = 'B' + c;",
                &["./c"],
                vec![2],
                &[],
            ),
            module(
                "c.js",
                "globalThis.__cRuns = (globalThis.__cRuns || 0) + 1;\n\
                 export const c = 'C';",
                &[],
                vec![],
                &[],
            ),
        ],
    };
    core.eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect("graph evaluates");
    assert_eq!(
        eval_string(
            &mut core,
            "`${globalThis.__cRuns}|${globalThis.__aRuns}|${globalThis.__entry}`"
        ),
        "1|1|AC:BC:C",
        "diamond and ./a vs ./a.ts evaluate shared nodes once"
    );
}

#[test]
fn named_default_and_star_reexport_semantics() {
    let mut core = runtime();
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![
            module(
                "entry.js",
                "import * as starNs from './star.js';\n\
                 import { a, b, c, renamed } from './star.js';\n\
                 import { a as baseA, b as baseB } from './base.js';\n\
                 import def from './base.js';\n\
                 globalThis.__summary = [\n\
                   a, b, c, renamed, baseA, baseB, def,\n\
                   'default' in starNs, 'a' in starNs, 'c' in starNs,\n\
                   Object.keys(starNs).sort().join(',')\n\
                 ].join('|');\n\
                 export const ok = true;",
                &["./star.js", "./star.js", "./base.js", "./base.js"],
                vec![1, 1, 2, 2],
                &[],
            ),
            module(
                "star.js",
                "export * from './base.js'; export const c = 4; export { a as renamed } from './base.js';",
                &["./base.js"],
                vec![2],
                &[],
            ),
            module(
                "base.js",
                "export const a = 1; export const b = 2; export default 3;",
                &[],
                vec![],
                &[],
            ),
        ],
    };
    core.eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect("graph evaluates");
    // `export *` skips the default export; named/renamed/default all resolve.
    assert_eq!(
        eval_string(&mut core, "globalThis.__summary"),
        "1|2|4|1|1|2|3|false|true|true|a,b,c,renamed"
    );
}

// ---------------------------------------------------------------------------
// 3. Builtin modules (synthetic) + failure paths
// ---------------------------------------------------------------------------

const BUILTIN_ENTRY: &str = "import def, { named, fn } from 'node:demo';\n\
    import * as ns from 'node:demo';\n\
    import 'node:demo';\n\
    globalThis.__builtin = [\n\
      def, named, fn(),\n\
      Object.keys(ns).sort().join(',')\n\
    ].join('|');\n\
    export const ok = true;";

fn builtin_graph() -> HostModuleGraph {
    HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "entry.js",
            BUILTIN_ENTRY,
            &["node:demo", "node:demo", "node:demo", "node:demo"],
            vec![],
            &["node:demo", "node:demo", "node:demo", "node:demo"],
        )],
    }
}

#[test]
fn builtin_dependencies_become_synthetic_modules() {
    let mut core = runtime();
    core.eval_script(
        "<builtin-fixture>",
        "globalThis.__testBuiltin = (specifier) => {\n\
           if (specifier !== 'node:demo') throw new Error('unsupported ' + specifier);\n\
           return { default: 7, named: 5, fn: () => 9 };\n\
         };",
    )
    .expect("fixture");
    core.eval_module_graph(
        &builtin_graph(),
        BuiltinModules::JsFunction("__testBuiltin"),
    )
    .expect("graph with builtin evaluates");
    assert_eq!(
        eval_string(&mut core, "globalThis.__builtin"),
        "7|5|9|default,fn,named"
    );
    assert_eq!(core.pending_promise_count(), 0);
}

#[test]
fn builtin_dependency_fails_cleanly_when_unavailable() {
    let mut core = runtime();
    let error = core
        .eval_module_graph(&builtin_graph(), BuiltinModules::Unavailable)
        .expect_err("no builtin resolver configured");
    match error {
        SinterError::Module {
            filename,
            phase,
            message,
        } => {
            assert_eq!(phase, "load");
            assert!(message.contains("node:demo"), "{message}");
            assert!(message.contains("not available"), "{message}");
            assert!(filename.ends_with("entry.js"), "{filename}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    // The runtime stays usable.
    assert_eq!(eval_string(&mut core, "1 + 1"), "2");
}

#[test]
fn builtin_resolver_errors_are_reported_with_specifier() {
    let mut core = runtime();
    core.eval_script(
        "<builtin-fixture>",
        "globalThis.__throwingBuiltin = (specifier) => { throw new Error('boom: ' + specifier); };",
    )
    .expect("fixture");
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "entry.js",
            "import 'node:missing'; export const ok = true;",
            &["node:missing"],
            vec![],
            &["node:missing"],
        )],
    };
    let error = core
        .eval_module_graph(&graph, BuiltinModules::JsFunction("__throwingBuiltin"))
        .expect_err("resolver throws");
    match error {
        SinterError::Module { phase, message, .. } => {
            assert_eq!(phase, "load");
            assert!(message.contains("node:missing"), "{message}");
            assert!(message.contains("boom"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }

    let not_function = core
        .eval_module_graph(&graph, BuiltinModules::JsFunction("42"))
        .expect_err("non-function resolver");
    assert!(
        matches!(not_function, SinterError::Module { phase: "load", .. }),
        "{not_function:?}"
    );

    let missing_global = core
        .eval_module_graph(&graph, BuiltinModules::JsFunction("__missing.path"))
        .expect_err("undefined resolver");
    assert!(
        matches!(missing_global, SinterError::Module { phase: "load", .. }),
        "{missing_global:?}"
    );
    assert_eq!(eval_string(&mut core, "2 * 21"), "42");
}

// ---------------------------------------------------------------------------
// 4. Errors: syntax, throw, link; runtime recovery
// ---------------------------------------------------------------------------

#[test]
fn syntax_error_carries_filename_and_runtime_recovers() {
    let mut core = runtime();
    let bad = HostModuleGraph {
        entry: 0,
        modules: vec![module("broken.js", "export const = ;", &[], vec![], &[])],
    };
    let error = core
        .eval_module_graph(&bad, BuiltinModules::Unavailable)
        .expect_err("syntax error");
    match error {
        SinterError::Parse { filename, message } => {
            assert_eq!(filename, "broken.js");
            assert!(!message.is_empty());
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(eval_string(&mut core, "'still-usable'"), "still-usable");

    let good = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "good.js",
            "export const ok = true; globalThis.__goodRan = true;",
            &[],
            vec![],
            &[],
        )],
    };
    core.eval_module_graph(&good, BuiltinModules::Unavailable)
        .expect("valid graph evaluates after syntax error");
    assert_eq!(
        eval_string(&mut core, "String(globalThis.__goodRan)"),
        "true"
    );
}

#[test]
fn thrown_error_carries_filename_and_runtime_recovers() {
    let mut core = runtime();
    let throwing = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "throws.js",
            "export const x = 1; throw new Error('boom-from-module');",
            &[],
            vec![],
            &[],
        )],
    };
    let error = core
        .eval_module_graph(&throwing, BuiltinModules::Unavailable)
        .expect_err("module throws");
    match error {
        SinterError::Module {
            filename,
            phase,
            message,
        } => {
            assert_eq!(filename, "throws.js");
            assert_eq!(phase, "evaluate");
            assert!(message.contains("boom-from-module"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(eval_string(&mut core, "6 * 7"), "42");

    // A fresh evaluation of a valid graph succeeds on the same runtime.
    let fixed = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "fixed.js",
            "export const ok = true; globalThis.__fixed = 'yes';",
            &[],
            vec![],
            &[],
        )],
    };
    core.eval_module_graph(&fixed, BuiltinModules::Unavailable)
        .expect("runtime recovers after thrown module error");
    assert_eq!(eval_string(&mut core, "globalThis.__fixed"), "yes");
}

#[test]
fn link_error_carries_phase_and_filename() {
    let mut core = runtime();
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![
            module(
                "entry.js",
                "import { missing } from './dep.js'; export const ok = true;",
                &["./dep.js"],
                vec![1],
                &[],
            ),
            module("dep.js", "export const present = 1;", &[], vec![], &[]),
        ],
    };
    let error = core
        .eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect_err("missing export fails at link");
    match error {
        SinterError::Module {
            filename,
            phase,
            message,
        } => {
            assert_eq!(filename, "entry.js");
            assert_eq!(phase, "link");
            assert!(message.contains("missing"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(eval_string(&mut core, "'ok'"), "ok");
}

#[test]
fn unresolvable_specifier_fails_at_load() {
    let mut core = runtime();
    // Graph code imports a specifier the host table does not list.
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "entry.js",
            "import './ghost.js'; export const ok = true;",
            &[],
            vec![],
            &[],
        )],
    };
    let error = core
        .eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect_err("unknown specifier rejected");
    match error {
        SinterError::Module {
            filename,
            phase,
            message,
        } => {
            assert_eq!(filename, "entry.js");
            assert_eq!(phase, "load");
            assert!(message.contains("./ghost.js"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// 5. Top-level await (microtask, async op, rejection, stuck)
// ---------------------------------------------------------------------------

struct AsyncExtension;

fn op_later(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let delay = u64::try_from(invocation.arg_i32(0)?).unwrap_or(0);
    let promise_id = invocation.create_pending_promise()?;
    let sender = invocation.completion_sender().clone();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(delay));
        let _ = sender.fulfill(promise_id, CompletionValue::Int(42));
    });
    Ok(OpResult::Async { promise_id })
}

/// Registers a pending promise that only the test can settle from Rust.
fn op_hang(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let promise_id = invocation.create_pending_promise()?;
    let _ = state.set_extension("hang_id", promise_id);
    Ok(OpResult::Async { promise_id })
}

impl Extension for AsyncExtension {
    fn name(&self) -> &'static str {
        "modules-async-test"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![
            OpDescriptor::asynchronous("op_later", op_later),
            OpDescriptor::asynchronous("op_hang", op_hang),
        ]
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.later = (ms) => ops.op_later(ms); globalThis.hang = () => ops.op_hang(); }"
    }
}

#[test]
fn top_level_await_microtask_promise_completes() {
    let mut core = runtime();
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "tla.js",
            "export const value = await Promise.resolve(42); globalThis.__tla = value;",
            &[],
            vec![],
            &[],
        )],
    };
    core.eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect("TLA over a microtask resolves");
    assert_eq!(eval_string(&mut core, "String(globalThis.__tla)"), "42");
    assert_eq!(core.pending_promise_count(), 0);
}

#[test]
fn top_level_await_async_op_is_polled_to_completion() {
    let mut core = runtime();
    core.register_extension(AsyncExtension)
        .expect("register async extension");
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "tla-op.js",
            "const v = await later(5); globalThis.__later = v; export const got = v;",
            &[],
            vec![],
            &[],
        )],
    };
    core.eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect("TLA over async op resolves");
    assert_eq!(eval_string(&mut core, "String(globalThis.__later)"), "42");
    assert_eq!(core.pending_promise_count(), 0);
}

#[test]
fn top_level_await_rejection_is_reported() {
    let mut core = runtime();
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "tla-reject.js",
            "await Promise.reject(new Error('tla-rejected'));",
            &[],
            vec![],
            &[],
        )],
    };
    let error = core
        .eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect_err("rejected TLA");
    match error {
        SinterError::Module {
            filename,
            phase,
            message,
        } => {
            assert_eq!(filename, "tla-reject.js");
            assert_eq!(phase, "evaluate");
            assert!(message.contains("tla-rejected"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(eval_string(&mut core, "'usable'"), "usable");
}

#[test]
fn never_settling_top_level_await_fails_instead_of_hanging() {
    let mut core = runtime();
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "tla-stuck.js",
            "await new Promise(() => {});",
            &[],
            vec![],
            &[],
        )],
    };
    let error = core
        .eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect_err("stuck TLA is rejected");
    match error {
        SinterError::Module {
            filename,
            phase,
            message,
        } => {
            assert_eq!(filename, "tla-stuck.js");
            assert_eq!(phase, "evaluate");
            assert!(message.contains("stayed pending"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(eval_string(&mut core, "'usable'"), "usable");
}

// ---------------------------------------------------------------------------
// 6. CJS require stub (ruling A)
// ---------------------------------------------------------------------------

#[test]
fn require_stub_throws_esm_only_error_and_never_evaluates_require_target() {
    let mut core = runtime();
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![
            module(
                "entry.js",
                "globalThis.__typeofRequire = typeof require;\n\
                 try { require('./dep.js'); globalThis.__requireResult = 'no-throw'; }\n\
                 catch (error) { globalThis.__requireError = error.message; }\n\
                 export const ok = true;",
                &["./dep.js"],
                vec![1],
                &[],
            ),
            module(
                "dep.js",
                "globalThis.__requireDepRuns = (globalThis.__requireDepRuns || 0) + 1;\n\
                 export const x = 1;",
                &[],
                vec![],
                &[],
            ),
        ],
    };
    core.eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect("graph evaluates; require failure is caught inside the module");
    assert_eq!(
        eval_string(&mut core, "globalThis.__typeofRequire"),
        "function"
    );
    assert_eq!(
        eval_string(&mut core, "globalThis.__requireError"),
        "require() is not supported in this build; ESM only (specifier: ./dep.js)"
    );
    assert_eq!(
        eval_string(&mut core, "String(globalThis.__requireDepRuns)"),
        "undefined",
        "a require-only target is parsed but never evaluated"
    );
    // The stub remains installed for later scripts in the same runtime.
    assert_eq!(eval_string(&mut core, "typeof require"), "function");
    assert_eq!(
        eval_string(
            &mut core,
            "(() => { try { require(123); } catch (e) { return e.message; } })()"
        ),
        "require() is not supported in this build; ESM only (specifier: 123)"
    );
}

// ---------------------------------------------------------------------------
// 7. Malformed graphs
// ---------------------------------------------------------------------------

#[test]
fn malformed_graphs_are_rejected_with_invalid_module_graph() {
    let mut core = runtime();
    let cases: Vec<HostModuleGraph> = vec![
        HostModuleGraph {
            entry: 0,
            modules: Vec::new(),
        },
        HostModuleGraph {
            entry: 1,
            modules: vec![module("a.js", "export {};", &[], vec![], &[])],
        },
        HostModuleGraph {
            entry: 0,
            modules: vec![
                module("dup.js", "export {};", &[], vec![], &[]),
                module("dup.js", "export {};", &[], vec![], &[]),
            ],
        },
        HostModuleGraph {
            entry: 0,
            modules: vec![module(
                "a.js",
                "import './b.js'; export {};",
                &["./b.js"],
                vec![9],
                &[],
            )],
        },
        HostModuleGraph {
            entry: 0,
            modules: vec![module(
                "a.js",
                "import './b.js'; export {};",
                &["./b.js"],
                vec![],
                &[],
            )],
        },
        HostModuleGraph {
            entry: 0,
            modules: vec![module(
                "a.js",
                "import './a.js'; export {};",
                &["./a.js", "./a.js"],
                vec![0, 0],
                &["./a.js"],
            )],
        },
    ];
    for (index, graph) in cases.iter().enumerate() {
        let error = core
            .eval_module_graph(graph, BuiltinModules::Unavailable)
            .expect_err("malformed graph rejected");
        assert!(
            matches!(error, SinterError::InvalidModuleGraph { .. }),
            "case {index}: {error:?}"
        );
    }
    assert_eq!(eval_string(&mut core, "40 + 2"), "42");
}

#[test]
fn entry_namespace_is_a_module_namespace_object() {
    let mut core = runtime();
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "ns.js",
            "export const value = 1; export default 2;",
            &[],
            vec![],
            &[],
        )],
    };
    let namespace = core
        .eval_module_graph(&graph, BuiltinModules::Unavailable)
        .expect("graph evaluates");
    assert!(namespace.is_object());
}

#[test]
fn top_level_await_timeout_is_reported_and_runtime_recovers() {
    let mut core = runtime();
    core.register_extension(AsyncExtension)
        .expect("register async extension");
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "tla-timeout.js",
            "await later(500); export const never = true;",
            &[],
            vec![],
            &[],
        )],
    };
    let error = core
        .eval_module_graph_with_timeout(
            &graph,
            BuiltinModules::Unavailable,
            Some(std::time::Duration::from_millis(30)),
        )
        .expect_err("hanging top-level await must time out");
    match error {
        SinterError::Timeout { message } => {
            assert!(message.contains("did not settle"), "{message}");
            assert!(message.contains("tla-timeout.js"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(eval_string(&mut core, "'usable'"), "usable");
}

#[test]
fn timeout_with_unsettled_async_op_recovers_and_late_completion_settles_it() {
    let mut core = runtime();
    core.register_extension(AsyncExtension)
        .expect("register async extension");
    let graph = HostModuleGraph {
        entry: 0,
        modules: vec![module(
            "tla-op-timeout.js",
            "await hang(); globalThis.__tlaLateSideEffect = true; export const never = true;",
            &[],
            vec![],
            &[],
        )],
    };
    let error = core
        .eval_module_graph_with_timeout(
            &graph,
            BuiltinModules::Unavailable,
            Some(std::time::Duration::from_millis(30)),
        )
        .expect_err("unsettled async op must hit the deadline");
    match error {
        SinterError::Timeout { message } => {
            assert!(message.contains("tla-op-timeout.js"), "{message}");
        }
        other => panic!("unexpected error: {other:?}"),
    }
    assert_eq!(
        core.pending_promise_count(),
        1,
        "the op's promise stays rooted until it is settled or the runtime is dropped"
    );
    assert_eq!(
        eval_string(
            &mut core,
            "globalThis.__tlaLateSideEffect === undefined ? 'pending' : 'ran'"
        ),
        "pending",
        "continuation has not resumed before the late completion arrives"
    );
    assert_eq!(eval_string(&mut core, "'usable'"), "usable");

    // Locked contract: timeout stops the host's wait ONLY; it does NOT abort or
    // cancel the module's already-dispatched async continuation. Delivering the
    // late completion on the owning thread settles the op promise AND resumes
    // the module after `await`, running its remaining side effects. Library
    // callers that need post-timeout side-effect isolation must drop and
    // rebuild the RuntimeCore (the `sinter run` CLI exits the process instead).
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("hang_id").copied())
        .expect("op state")
        .expect("op_hang stored its id");
    core.completion_sender()
        .try_fulfill(promise_id, CompletionValue::Int(7))
        .expect("queue has room");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert_eq!(core.pending_promise_count(), 0);
    let mut resumed = false;
    for _ in 0..16 {
        if eval_string(
            &mut core,
            "globalThis.__tlaLateSideEffect === true ? 'ran' : 'pending'",
        ) == "ran"
        {
            resumed = true;
            break;
        }
        core.poll_event_loop();
    }
    assert!(
        resumed,
        "locked timeout semantics: late op completion resumes the timed-out TLA continuation \
         on the owner thread (if the engine ever cancels it instead, update \
         `eval_module_graph_with_timeout` docs and this test together)"
    );
    assert_eq!(eval_string(&mut core, "'still usable'"), "still usable");
}
