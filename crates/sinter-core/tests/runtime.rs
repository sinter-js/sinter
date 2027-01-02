//! End-to-end tests for the single-threaded runtime core.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use sinter_core::{
    AbortHandle, CompletionError, CompletionSendError, CompletionValue, DenyReason, Extension,
    JitMode, NetTarget, OpDescriptor, OpError, OpInvocation, OpResult, OpState, PermissionDenied,
    Permissions, RuntimeCore, RuntimeOptions, SinterError, Value,
};

fn op_add(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let a = invocation.arg_i32(0)?;
    let b = invocation.arg_i32(1)?;
    Ok(OpResult::Sync(Value::from_i32(a + b)))
}

fn op_store(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let text = invocation.arg_string(0)?;
    let rid = state.put(text);
    // Resource ids start at 1 and are tiny in tests; fit into i32 safely.
    let rid_i32 = i32::try_from(rid).expect("test rid fits i32");
    Ok(OpResult::Sync(Value::from_i32(rid_i32)))
}

fn op_fail(_: &mut OpState, _: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    Err(OpError::type_error("intentional failure"))
}

fn op_close(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    let closed = state.remove(rid);
    Ok(OpResult::Sync(Value::from_bool(closed)))
}

fn op_defer(state: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let promise_id = invocation.create_pending_promise()?;
    // In tests we inspect the id from Rust to post the completion; real ops
    // hand it to the worker that owns the async resource.
    let _ = state.set_extension("last_promise_id", promise_id);
    Ok(OpResult::Async { promise_id })
}

fn op_echo_bytes(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let mut bytes = invocation.arg_bytes(0)?.unwrap_or_default();
    bytes.reverse();
    Ok(OpResult::Sync(invocation.bytes_value(&bytes)?))
}

struct DemoExtension;

impl Extension for DemoExtension {
    fn name(&self) -> &'static str {
        "demo"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![
            OpDescriptor::sync("op_add", op_add),
            OpDescriptor::sync("op_store", op_store),
            OpDescriptor::sync("op_close", op_close),
            OpDescriptor::sync("op_fail", op_fail),
            OpDescriptor::asynchronous("op_defer", op_defer),
            OpDescriptor::sync("op_echo_bytes", op_echo_bytes),
        ]
    }

    fn bootstrap_js(&self) -> &'static str {
        r#"
        const ops = Deno.core.ops;
        globalThis.demo = {
            add: (a, b) => ops.op_add(a, b),
            store: (text) => ops.op_store(text),
            close: (rid) => ops.op_close(rid),
            fail: () => ops.op_fail(),
            defer: () => ops.op_defer(),
            echoBytes: (bytes) => ops.op_echo_bytes(bytes),
        };
        "#
    }

    fn on_init(&self, state: &mut OpState) {
        let _ = state.set_extension("demo_initialized", true);
    }
}

fn op_wake_first(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let promise_id = invocation.create_pending_promise()?;
    let _ = state.set_extension("wake_first_id", promise_id);
    Ok(OpResult::Async { promise_id })
}

fn op_wake_second(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let promise_id = invocation.create_pending_promise()?;
    let _ = state.set_extension("wake_second_id", promise_id);
    Ok(OpResult::Async { promise_id })
}

/// Fulfils the promise created by `op_wake_second` from the owning thread.
/// Called from a promise reaction during `drain_microtasks`, when
/// `poll_event_loop` has already finished its completion-drain phase.
fn op_wake_second_now(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let promise_id = state
        .extension::<u32>("wake_second_id")
        .copied()
        .ok_or_else(|| OpError::internal("no second promise id"))?;
    let queued = invocation
        .completion_sender()
        .try_fulfill(promise_id, CompletionValue::Int(7))
        .is_ok();
    Ok(OpResult::Sync(Value::from_bool(queued)))
}

struct MicrotaskWakeExtension;

impl Extension for MicrotaskWakeExtension {
    fn name(&self) -> &'static str {
        "microtask_wake"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![
            OpDescriptor::asynchronous("op_wake_first", op_wake_first),
            OpDescriptor::asynchronous("op_wake_second", op_wake_second),
            OpDescriptor::sync("op_wake_second_now", op_wake_second_now),
        ]
    }

    fn bootstrap_js(&self) -> &'static str {
        r#"
        const ops = Deno.core.ops;
        globalThis.wakeDemo = {
            first: () => ops.op_wake_first(),
            second: () => ops.op_wake_second(),
            wakeSecond: () => ops.op_wake_second_now(),
        };
        "#
    }
}

fn op_mul(_: &mut OpState, invocation: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    let a = invocation.arg_i32(0)?;
    let b = invocation.arg_i32(1)?;
    Ok(OpResult::Sync(Value::from_i32(a * b)))
}

struct ShadowExtension;

impl Extension for ShadowExtension {
    fn name(&self) -> &'static str {
        "shadow"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_mul", op_mul)]
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.shadow = { mul: (a, b) => ops.op_mul(a, b) }; }"
    }
}

fn op_denied(_: &mut OpState, _: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    Err(OpError::permission_denied(PermissionDenied::new(
        "example.com:443",
        DenyReason::DefaultDeny,
    )))
}

struct PermissionExtension;

impl Extension for PermissionExtension {
    fn name(&self) -> &'static str {
        "permission"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_denied", op_denied)]
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.permissionApi = { denied: () => ops.op_denied() }; }"
    }
}

/// Registering an extension whose bootstrap throws must roll the whole
/// registration back (ops, state, and the temporary `Deno` namespace), while
/// any op function the bootstrap leaked into a global becomes unusable.
struct FailingBootstrapExtension;

impl Extension for FailingBootstrapExtension {
    fn name(&self) -> &'static str {
        "failing_bootstrap"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_failing_bootstrap", op_mul)]
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.partial = typeof ops.op_failing_bootstrap; globalThis.leakedOp = ops.op_failing_bootstrap; throw new Error('bootstrap boom'); }"
    }
}

/// Writes state in `on_init`, then fails in bootstrap: both the state entries
/// and the op registration must be rolled back.
struct RollbackExtension {
    drops: Arc<AtomicU32>,
}

impl Extension for RollbackExtension {
    fn name(&self) -> &'static str {
        "rollback"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_rollback", op_store)]
    }

    fn on_init(&self, state: &mut OpState) {
        let _ = state.set_extension("rollback_extension_state", true);
        let _ = state.put(TrackedResource(Arc::clone(&self.drops)));
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.rollbackLeaked = ops.op_rollback; throw new Error('rollback boom'); }"
    }
}

/// Re-registers the same extension and op names after a rolled-back attempt.
struct RetryRollbackExtension;

impl Extension for RetryRollbackExtension {
    fn name(&self) -> &'static str {
        "rollback"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_rollback", op_mul)]
    }

    fn on_init(&self, state: &mut OpState) {
        let _ = state.set_extension("rollback_extension_state", true);
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.retryRollback = { mul: (a, b) => ops.op_rollback(a, b) }; }"
    }
}

/// `on_init` writes state and then panics: rollback must still run before the
/// panic resumes.
struct PanickingInitExtension {
    drops: Arc<AtomicU32>,
}

impl Extension for PanickingInitExtension {
    fn name(&self) -> &'static str {
        "panic_init"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_panic_init", op_mul)]
    }

    fn on_init(&self, state: &mut OpState) {
        let _ = state.set_extension("panic_init_state", true);
        let _ = state.put(TrackedResource(Arc::clone(&self.drops)));
        panic!("on_init boom");
    }
}

fn op_panic(_: &mut OpState, _: &mut OpInvocation<'_>) -> Result<OpResult, OpError> {
    panic!("op probe panic");
}

/// A sync op whose implementation panics, exposed to JavaScript: the panic
/// must surface as a catchable JavaScript error instead of aborting the
/// process at the native-call boundary.
struct PanicOpExtension;

impl Extension for PanicOpExtension {
    fn name(&self) -> &'static str {
        "panic_op"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_panic", op_panic)]
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.panicDemo = { boom: () => ops.op_panic() }; }"
    }
}

/// Panicking op invoked from bootstrap: registration fails with an ordinary
/// error (no process abort) and rolls back.
struct PanicBootstrapExtension;

impl Extension for PanicBootstrapExtension {
    fn name(&self) -> &'static str {
        "panic_bootstrap"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_panic", op_panic)]
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.panicBootstrapLeak = ops.op_panic; ops.op_panic(); }"
    }
}

/// Retries the same extension/op names as [`PanicBootstrapExtension`].
struct RetryPanicBootstrapExtension;

impl Extension for RetryPanicBootstrapExtension {
    fn name(&self) -> &'static str {
        "panic_bootstrap"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_panic", op_mul)]
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.retryPanicBootstrap = { mul: (a, b) => ops.op_panic(a, b) }; }"
    }
}

struct PanickingDropResource;

impl Drop for PanickingDropResource {
    fn drop(&mut self) {
        panic!("resource drop boom");
    }
}

/// Resource destructor panics while a failed registration is being rolled
/// back: the cleanup must still free the op name and clear the table.
struct DropPanicRollbackExtension;

impl Extension for DropPanicRollbackExtension {
    fn name(&self) -> &'static str {
        "drop_panic_rollback"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_drop_panic_rollback", op_mul)]
    }

    fn on_init(&self, state: &mut OpState) {
        let _ = state.set_extension("drop_panic_state", true);
        let _ = state.put(PanickingDropResource);
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.dropPanicLeak = ops.op_drop_panic_rollback; throw new Error('drop panic bootstrap boom'); }"
    }
}

/// Retries the same names as [`DropPanicRollbackExtension`] successfully.
struct RetryDropPanicRollbackExtension;

impl Extension for RetryDropPanicRollbackExtension {
    fn name(&self) -> &'static str {
        "drop_panic_rollback"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::sync("op_drop_panic_rollback", op_mul)]
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.retryDropPanic = { mul: (a, b) => ops.op_drop_panic_rollback(a, b) }; }"
    }
}

fn op_async_bootstrap(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let (promise_id, handle) = invocation.create_cancellable_pending_promise()?;
    if let Some(slot) = state.extension::<Arc<Mutex<Option<AbortHandle>>>>("async_abort_slot") {
        *slot.lock().expect("abort slot lock") = Some(handle);
    }
    let _ = state.set_extension("last_async_promise_id", promise_id);
    Ok(OpResult::Async { promise_id })
}

/// Starts an async op during bootstrap and then throws: the pending promise
/// must be rolled back along with its root and abort handle.
struct AsyncBootstrapFailExtension {
    slot: Arc<Mutex<Option<AbortHandle>>>,
}

impl Extension for AsyncBootstrapFailExtension {
    fn name(&self) -> &'static str {
        "async_bootstrap"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::asynchronous(
            "op_async_bootstrap",
            op_async_bootstrap,
        )]
    }

    fn on_init(&self, state: &mut OpState) {
        let _ = state.set_extension("async_abort_slot", Arc::clone(&self.slot));
    }

    fn bootstrap_js(&self) -> &'static str {
        r#"{ const ops = Deno.core.ops;
        globalThis.asyncRollbackResults = [];
        globalThis.asyncBootstrapLeak = ops.op_async_bootstrap;
        globalThis.asyncBootstrapPromise = ops.op_async_bootstrap()
            .then((value) => asyncRollbackResults.push(value));
        throw new Error('async bootstrap boom'); }"#
    }
}

/// Retries the same names as [`AsyncBootstrapFailExtension`] successfully.
struct RetryAsyncBootstrapExtension;

impl Extension for RetryAsyncBootstrapExtension {
    fn name(&self) -> &'static str {
        "async_bootstrap"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![OpDescriptor::asynchronous(
            "op_async_bootstrap",
            op_async_bootstrap,
        )]
    }

    fn bootstrap_js(&self) -> &'static str {
        "{ const ops = Deno.core.ops; globalThis.retryAsync = { start: () => ops.op_async_bootstrap() }; }"
    }
}

#[test]
fn evaluates_scripts_and_preserves_global_state() {
    let mut core = RuntimeCore::new().expect("runtime");
    let value = core.eval_script("answer.js", "6 * 7").expect("eval");
    assert_eq!(value.as_i32(), 42);

    core.eval_script("state.js", "globalThis.counter = 41;")
        .expect("first script");
    let value = core
        .eval_script("state.js", "counter + 1")
        .expect("second script");
    assert_eq!(value.as_i32(), 42);
}

#[test]
fn reports_parse_and_runtime_errors_and_stays_usable() {
    let mut core = RuntimeCore::new().expect("runtime");

    let err = core.eval_script("bad.js", "let = ;").unwrap_err();
    match err {
        SinterError::Parse { filename, message } => {
            assert_eq!(filename, "bad.js");
            assert!(!message.is_empty());
        }
        other => panic!("expected parse error, got {other:?}"),
    }

    let err = core
        .eval_script("throws.js", "throw new TypeError('boom')")
        .unwrap_err();
    match err {
        SinterError::Exception { message } => {
            assert!(message.contains("boom"), "message was {message:?}");
            assert!(message.contains("TypeError"), "message was {message:?}");
        }
        other => panic!("expected exception, got {other:?}"),
    }

    // The host execution context survived both failures.
    let value = core.eval_script("after.js", "1 + 1").expect("eval");
    assert_eq!(value.as_i32(), 2);
}

#[test]
fn drains_promise_jobs_at_the_end_of_evaluation() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.eval_script(
        "promise.js",
        "globalThis.out = 0; Promise.resolve(41).then(v => { globalThis.out = v + 1; });",
    )
    .expect("eval");
    let value = core.eval_script("read.js", "out").expect("eval");
    assert_eq!(value.as_i32(), 42);

    core.eval_script(
        "async.js",
        "globalThis.out = 0; (async () => { const v = await Promise.resolve(20); globalThis.out = v * 2 + 2; })();",
    )
    .expect("eval");
    let value = core.eval_script("read2.js", "out").expect("eval");
    assert_eq!(value.as_i32(), 42);
}

#[test]
fn extension_ops_resources_and_bootstrap_work() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    assert_eq!(core.extension_names(), &["demo"]);
    assert_eq!(core.ops().len(), 6);
    assert!(core.ops().get("op_add").is_some());

    // Bootstrap installed the JS facade over the temporary ops namespace and
    // captured the op functions in closures.
    let value = core
        .eval_script("add.js", "demo.add(20, 22)")
        .expect("eval");
    assert_eq!(value.as_i32(), 42);
    // The global `Deno` handle is removed once bootstrap finishes: user code
    // cannot reach raw ops through `Deno.core.ops`.
    let value = core.eval_script("direct.js", "typeof Deno").expect("eval");
    assert_eq!(core.value_to_string(value).expect("to string"), "undefined");
    let has_deno = core
        .eval_script(
            "has-deno.js",
            "Object.prototype.hasOwnProperty.call(globalThis, 'Deno')",
        )
        .expect("eval");
    assert!(!has_deno.as_bool());
    let error = core
        .eval_script("direct.js", "Deno.core.ops.op_add(1, 2)")
        .expect_err("raw ops namespace must be unreachable");
    assert!(
        error.to_string().contains("Deno"),
        "expected a reference error naming Deno, got: {error}"
    );

    // on_init seeded extension state.
    let seeded = core
        .with_op_state(|state| state.extension::<bool>("demo_initialized").copied())
        .expect("op state");
    assert_eq!(seeded, Some(true));

    // Resources created from JS can be inspected and closed from Rust.
    let rid_value = core
        .eval_script("store.js", "demo.store('hello resource')")
        .expect("eval");
    let rid = u32::try_from(rid_value.as_i32()).expect("rid fits u32");
    assert_eq!(core.resource_count().expect("count"), 1);
    assert_eq!(
        core.with_op_state(|state| state.get::<String>(rid).cloned())
            .expect("op state")
            .as_deref(),
        Some("hello resource")
    );

    // close(rid) from JS drops the resource.
    let closed = core
        .eval_script("close.js", &format!("demo.close({rid})"))
        .expect("eval");
    assert!(closed.as_bool());
    assert_eq!(core.resource_count().expect("count"), 0);

    // Rust-side take also works on a fresh resource.
    let rid_value = core
        .eval_script("store2.js", "demo.store('second')")
        .expect("eval");
    let rid = u32::try_from(rid_value.as_i32()).expect("rid fits u32");
    assert_eq!(
        core.take_resource::<String>(rid).expect("take").as_deref(),
        Some("second")
    );
    assert_eq!(core.resource_count().expect("count"), 0);
}

#[test]
fn ops_namespace_removal_survives_user_shadowing_and_second_extension() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    let typeof_deno = core.eval_script("t1.js", "typeof Deno").expect("eval");
    assert_eq!(
        core.value_to_string(typeof_deno).expect("to string"),
        "undefined"
    );

    // User code running between registrations may define its own `Deno`; the
    // host bootstrap namespace must still override it, work, and be removed
    // again once the second extension has bootstrapped.
    core.eval_script(
        "shadow.js",
        "globalThis.Deno = { core: { ops: { op_mul: () => -1 } } };",
    )
    .expect("user script");
    core.register_extension(ShadowExtension)
        .expect("second extension registers");
    let typeof_deno = core.eval_script("t2.js", "typeof Deno").expect("eval");
    assert_eq!(
        core.value_to_string(typeof_deno).expect("to string"),
        "undefined"
    );
    let product = core
        .eval_script("mul.js", "shadow.mul(6, 7)")
        .expect("eval");
    assert_eq!(product.as_i32(), 42);
    let sum = core
        .eval_script("add.js", "demo.add(20, 22)")
        .expect("eval");
    assert_eq!(sum.as_i32(), 42);
}

#[test]
fn runtime_options_seed_the_permission_snapshot_into_op_state() {
    let target = NetTarget::new("example.com", 443).expect("target");

    {
        let denied = RuntimeCore::new().expect("runtime");
        let result = denied
            .with_op_state(|state| state.permissions().check_net(&target))
            .expect("op state");
        assert!(result.is_err(), "default runtime must be deny-all");
    }

    let allowed =
        RuntimeCore::with_options(RuntimeOptions::new().with_permissions(Permissions::allow_all()))
            .expect("runtime");
    let result = allowed
        .with_op_state(|state| state.permissions().check_net(&target))
        .expect("op state");
    assert!(result.is_ok(), "allow_all snapshot must allow the target");
    let shared = allowed
        .with_op_state(|state| state.permissions_shared())
        .expect("op state");
    assert_eq!(shared.as_ref(), &Permissions::allow_all());
}

#[test]
fn failed_extension_registration_still_removes_deno_namespace() {
    let mut core = RuntimeCore::new().expect("runtime");
    let error = core
        .register_extension(FailingBootstrapExtension)
        .expect_err("bootstrap must fail");
    assert!(
        error.to_string().contains("bootstrap boom"),
        "unexpected error: {error}"
    );

    // The bootstrap ran and saw the op while it was registered...
    let partial = core
        .eval_script("partial.js", "globalThis.partial")
        .expect("eval");
    assert_eq!(
        core.value_to_string(partial).expect("to string"),
        "function"
    );
    // ...but the namespace is gone even on the failure path.
    let typeof_deno = core.eval_script("t3.js", "typeof Deno").expect("eval");
    assert_eq!(
        core.value_to_string(typeof_deno).expect("to string"),
        "undefined"
    );
    let own = core
        .eval_script(
            "t4.js",
            "Object.prototype.hasOwnProperty.call(globalThis, 'Deno')",
        )
        .expect("eval");
    assert_eq!(core.value_to_string(own).expect("to string"), "false");
    let direct = core
        .eval_script("t5.js", "Deno.core.ops.op_failing_bootstrap(1, 2)")
        .expect_err("Deno must be unreachable after a failed bootstrap");
    assert!(
        direct.to_string().contains("Deno"),
        "expected a ReferenceError naming Deno, got: {direct}"
    );

    // Transactional rollback: the op is gone from the registry, the extension
    // name was never recorded, and the function leaked into a global by the
    // failed bootstrap cannot dispatch the op anymore.
    assert!(core.ops().is_empty());
    assert!(core.ops().get("op_failing_bootstrap").is_none());
    assert!(core.extension_names().is_empty());
    let leaked = core
        .eval_script("leaked.js", "leakedOp(6, 7)")
        .expect_err("rolled-back op function must reject calls");
    assert!(
        leaked.to_string().contains("not registered"),
        "expected a not-registered error, got: {leaked}"
    );
}

#[test]
fn failed_registration_rolls_back_state_and_frees_names_for_retry() {
    let drops = Arc::new(AtomicU32::new(0));
    let mut core = RuntimeCore::new().expect("runtime");

    let error = core
        .register_extension(RollbackExtension {
            drops: Arc::clone(&drops),
        })
        .expect_err("bootstrap must fail");
    assert!(error.to_string().contains("rollback boom"));
    assert!(core.ops().is_empty());
    assert!(core.ops().get("op_rollback").is_none());
    assert!(core.extension_names().is_empty());
    assert_eq!(core.resource_count().expect("count"), 0);
    let seeded = core
        .with_op_state(|state| {
            (
                state.extension::<bool>("rollback_extension_state").copied(),
                state.allocated_count(),
            )
        })
        .expect("op state");
    assert_eq!(seeded, (None, 1));
    assert_eq!(drops.load(Ordering::Acquire), 1, "resource drops once");
    let leaked = core
        .eval_script("leaked-rollback.js", "rollbackLeaked('x')")
        .expect_err("leaked rolled-back op must reject");
    assert!(leaked.to_string().contains("not registered"));

    // Retry with the same extension and op names: nothing stale lingers.
    core.register_extension(RetryRollbackExtension)
        .expect("retry registers cleanly");
    assert_eq!(core.extension_names(), &["rollback"]);
    assert_eq!(core.ops().len(), 1);
    assert!(core.ops().get("op_rollback").is_some());
    let value = core
        .eval_script("retry.js", "retryRollback.mul(6, 7)")
        .expect("eval");
    assert_eq!(value.as_i32(), 42);
    let seeded = core
        .with_op_state(|state| state.extension::<bool>("rollback_extension_state").copied())
        .expect("op state");
    assert_eq!(seeded, Some(true));
    let stale = core
        .eval_script("stale.js", "rollbackLeaked('x')")
        .expect_err("earlier leaked function stays inactive");
    assert!(stale.to_string().contains("not registered"));
    assert_eq!(drops.load(Ordering::Acquire), 1);
}

#[test]
fn panicking_on_init_rolls_back_before_resuming_the_panic() {
    let drops = Arc::new(AtomicU32::new(0));
    let mut core = RuntimeCore::new().expect("runtime");

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        core.register_extension(PanickingInitExtension {
            drops: Arc::clone(&drops),
        })
    }))
    .expect_err("on_init panic must propagate");
    let message = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or_default();
    assert!(message.contains("on_init boom"), "panic was: {message}");

    assert!(core.ops().is_empty());
    assert!(core.extension_names().is_empty());
    assert_eq!(core.resource_count().expect("count"), 0);
    assert_eq!(drops.load(Ordering::Acquire), 1, "resource drops once");
    let seeded = core
        .with_op_state(|state| state.extension::<bool>("panic_init_state").copied())
        .expect("op state");
    assert_eq!(seeded, None);
    let typeof_deno = core.eval_script("t6.js", "typeof Deno").expect("eval");
    assert_eq!(
        core.value_to_string(typeof_deno).expect("to string"),
        "undefined"
    );

    // The runtime stays usable and normal registration still works.
    core.register_extension(DemoExtension)
        .expect("demo registers after rollback");
    let value = core
        .eval_script("add.js", "demo.add(20, 22)")
        .expect("eval");
    assert_eq!(value.as_i32(), 42);
}

#[test]
fn op_panics_are_reported_as_javascript_errors_and_runtime_stays_usable() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(PanicOpExtension)
        .expect("register panic op extension");

    let message = core
        .eval_script(
            "panic.js",
            r#"
            (() => {
                try {
                    panicDemo.boom();
                    return 'no-throw';
                } catch (error) {
                    return [
                        error instanceof Error,
                        error.message,
                    ].join('|');
                }
            })()
            "#,
        )
        .expect("eval");
    let message = core.value_to_string(message).expect("to string");
    assert!(
        message.starts_with("true|"),
        "panic must be caught as a JS Error: {message}"
    );
    assert!(
        message.contains("op `op_panic` panicked: op probe panic"),
        "unexpected panic message: {message}"
    );

    // The runtime survives the panic: scripts and further registrations work.
    let value = core
        .eval_script("after.js", "6 * 7")
        .expect("eval after panic");
    assert_eq!(value.as_i32(), 42);
    core.register_extension(DemoExtension)
        .expect("registration still works after an op panic");
    let sum = core
        .eval_script("add.js", "demo.add(20, 22)")
        .expect("eval");
    assert_eq!(sum.as_i32(), 42);
}

#[test]
fn op_panic_during_bootstrap_rolls_back_registration_without_aborting() {
    let mut core = RuntimeCore::new().expect("runtime");

    let error = core
        .register_extension(PanicBootstrapExtension)
        .expect_err("op panic during bootstrap must fail registration");
    assert!(
        error.to_string().contains("panicked: op probe panic"),
        "unexpected error: {error}"
    );

    assert!(core.ops().is_empty());
    assert!(core.ops().get("op_panic").is_none());
    assert!(core.extension_names().is_empty());
    assert_eq!(core.pending_promise_count(), 0);
    let typeof_deno = core.eval_script("pd.js", "typeof Deno").expect("eval");
    assert_eq!(
        core.value_to_string(typeof_deno).expect("to string"),
        "undefined"
    );
    let leaked = core
        .eval_script("pdl.js", "panicBootstrapLeak()")
        .expect_err("leaked function from failed bootstrap must be inert");
    assert!(leaked.to_string().contains("not registered"));

    // Same names can be registered again on the same runtime.
    core.register_extension(RetryPanicBootstrapExtension)
        .expect("retry registers cleanly");
    assert_eq!(core.extension_names(), &["panic_bootstrap"]);
    let product = core
        .eval_script("retry-panic.js", "retryPanicBootstrap.mul(6, 7)")
        .expect("eval");
    assert_eq!(product.as_i32(), 42);
    let stale = core
        .eval_script("stale-panic.js", "panicBootstrapLeak()")
        .expect_err("earlier leaked function stays inactive");
    assert!(stale.to_string().contains("not registered"));
}

#[test]
fn resource_drop_panic_during_rollback_still_frees_op_names_and_state() {
    let mut core = RuntimeCore::new().expect("runtime");

    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        core.register_extension(DropPanicRollbackExtension)
    }))
    .expect_err("destructor panic during rollback must propagate");
    let message = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or_default();
    assert!(
        message.contains("resource drop boom"),
        "panic was: {message}"
    );

    // The op registry and state were cleaned before the destructor panicked.
    assert!(
        core.ops().is_empty(),
        "op registry must be rolled back first"
    );
    assert!(core.ops().get("op_drop_panic_rollback").is_none());
    assert!(core.extension_names().is_empty());
    assert_eq!(core.resource_count().expect("count"), 0);
    let state_after = core
        .with_op_state(|state| {
            (
                state.extension::<bool>("drop_panic_state").copied(),
                state.allocated_count(),
            )
        })
        .expect("op state");
    assert_eq!(state_after, (None, 1));
    let typeof_deno = core.eval_script("dp.js", "typeof Deno").expect("eval");
    assert_eq!(
        core.value_to_string(typeof_deno).expect("to string"),
        "undefined"
    );
    let leaked = core
        .eval_script("dpl.js", "dropPanicLeak(6, 7)")
        .expect_err("leaked op from failed attempt must be inert");
    assert!(leaked.to_string().contains("not registered"));

    // The runtime is still usable and the op name is free again.
    core.register_extension(RetryDropPanicRollbackExtension)
        .expect("retry with the same op name succeeds");
    assert_eq!(core.extension_names(), &["drop_panic_rollback"]);
    assert!(core.ops().get("op_drop_panic_rollback").is_some());
    let product = core
        .eval_script("retry-dp.js", "retryDropPanic.mul(6, 7)")
        .expect("eval");
    assert_eq!(product.as_i32(), 42);
    let stale = core
        .eval_script("stale-dp.js", "dropPanicLeak(6, 7)")
        .expect_err("earlier leaked function stays inactive");
    assert!(stale.to_string().contains("not registered"));
}

#[test]
fn failed_registration_rolls_back_pending_promises_and_ignores_stale_completions() {
    let slot = Arc::new(Mutex::new(None));
    let mut core = RuntimeCore::new().expect("runtime");

    let error = core
        .register_extension(AsyncBootstrapFailExtension {
            slot: Arc::clone(&slot),
        })
        .expect_err("async bootstrap must fail");
    assert!(
        error.to_string().contains("async bootstrap boom"),
        "unexpected error: {error}"
    );
    // The pending promise created during the failed registration was removed
    // from the table (its root released) and its abort handle was signalled.
    assert_eq!(core.pending_promise_count(), 0);
    assert!(
        slot.lock()
            .expect("abort slot lock")
            .as_ref()
            .expect("op stored its abort handle")
            .is_aborted(),
        "rollback must abort pending ops started during registration"
    );
    assert!(core.ops().is_empty());
    assert!(core.extension_names().is_empty());
    let leaked = core
        .eval_script("ab-leak.js", "asyncBootstrapLeak()")
        .expect_err("leaked op must be inert after rollback");
    assert!(leaked.to_string().contains("not registered"));

    // A stale completion for the rolled-back promise id (first id issued in
    // this runtime) is accepted by the channel but never settles anything.
    let sender = core.completion_sender();
    assert_eq!(
        sender.try_fulfill(1, CompletionValue::Int(99)),
        Ok(()),
        "stale completion still reaches the channel"
    );
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 0);
    assert_eq!(core.pending_promise_count(), 0);
    let results = core
        .eval_script("ab-results.js", "asyncRollbackResults.length")
        .expect("eval");
    assert_eq!(results.as_i32(), 0);

    // Retrying with the same extension/op names works; ids stay monotonic so
    // the new promise gets a fresh id and the old completion cannot settle it.
    core.register_extension(RetryAsyncBootstrapExtension)
        .expect("retry registers cleanly");
    core.eval_script(
        "retry-async.js",
        "globalThis.retryAsyncResults = []; retryAsync.start().then((v) => retryAsyncResults.push(v));",
    )
    .expect("eval");
    assert_eq!(core.pending_promise_count(), 1);
    let new_id = core
        .with_op_state(|state| state.extension::<u32>("last_async_promise_id").copied())
        .expect("op state")
        .expect("async op recorded its promise id");
    assert_eq!(new_id, 2, "pending ids stay monotonic across rollback");

    // Replaying the old id again still settles nothing; the new id settles.
    assert_eq!(sender.try_fulfill(1, CompletionValue::Int(98)), Ok(()));
    assert_eq!(core.poll_event_loop().promises_settled, 0);
    assert_eq!(core.pending_promise_count(), 1);
    assert_eq!(sender.try_fulfill(new_id, CompletionValue::Int(42)), Ok(()));
    assert_eq!(core.poll_event_loop().promises_settled, 1);
    assert_eq!(core.pending_promise_count(), 0);
    let results = core
        .eval_script("retry-async-read.js", "retryAsyncResults.join(',')")
        .expect("eval");
    assert_eq!(core.value_to_string(results).expect("string"), "42");
}

#[test]
fn permission_denied_maps_to_a_named_javascript_error() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    core.register_extension(PermissionExtension)
        .expect("register permission extension");

    let sync = core
        .eval_script(
            "denied-sync.js",
            r#"
            (() => {
                try {
                    permissionApi.denied();
                    return 'no-throw';
                } catch (error) {
                    return [
                        error instanceof Error,
                        error.name,
                        error.code,
                        error.message,
                    ].join('|');
                }
            })()
            "#,
        )
        .expect("eval");
    assert_eq!(
        core.value_to_string(sync).expect("to string"),
        r#"true|PermissionDenied|ERR_PERMISSION_DENIED|Requires net access to "example.com:443""#
    );

    core.eval_script(
        "denied-async.js",
        r#"
        globalThis.asyncDenied = '';
        demo.defer().catch((error) => {
            globalThis.asyncDenied = [
                error instanceof Error,
                error.name,
                error.code,
                error.message,
            ].join('|');
        });
        "#,
    )
    .expect("eval");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("op_defer stored its id");
    core.completion_sender()
        .reject(
            promise_id,
            CompletionError::permission_denied(PermissionDenied::new(
                "127.0.0.1:9",
                DenyReason::ExplicitDeny,
            )),
        )
        .expect("reject");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    let async_denied = core
        .eval_script("denied-async-read.js", "asyncDenied")
        .expect("eval");
    assert_eq!(
        core.value_to_string(async_denied).expect("to string"),
        r#"true|PermissionDenied|ERR_PERMISSION_DENIED|Requires net access to "127.0.0.1:9" (denied by --deny-net)"#
    );
}

#[test]
fn op_bytes_arg_and_sync_bytes_result_round_trip() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");

    // A subarray view reads only its own byte range and the result is an
    // independent Uint8Array over a fresh ArrayBuffer.
    let summary = core
        .eval_script(
            "bytes.js",
            r#"
            const source = new Uint8Array([1, 2, 3, 4, 5, 6]);
            const view = source.subarray(1, 5);
            const out = demo.echoBytes(view);
            // Mutating the source after the op must not change the result.
            source.fill(9);
            const missingIsEmpty = demo.echoBytes(undefined);
            out.constructor.name + ':' + Array.from(out).join(',') + ':' +
                (out.buffer.byteLength === out.byteLength) + ':' +
                (out.byteOffset === 0) + ':' +
                Array.from(missingIsEmpty).length;
            "#,
        )
        .expect("eval");
    assert_eq!(
        core.value_to_string(summary).expect("to string"),
        "Uint8Array:5,4,3,2:true:true:0"
    );

    // Non-Uint8Array arguments are rejected with a TypeError from the op
    // boundary (JS wrappers normalize wider BufferSources before calling).
    let error = core
        .eval_script(
            "bytes_type_error.js",
            r#"
            let result;
            try {
                demo.echoBytes([1, 2, 3]);
            } catch (error) {
                result = error.name + ':' + error.message;
            }
            result;
            "#,
        )
        .expect("eval");
    let error = core.value_to_string(error).expect("to string");
    assert!(
        error.starts_with("TypeError:op_echo_bytes: parameter 0 must be a Uint8Array"),
        "unexpected error: {error}"
    );
}

#[test]
fn op_errors_become_javascript_errors() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");

    let value = core
        .eval_script(
            "fail.js",
            r#"
            (() => {
                try { demo.fail(); return "not thrown"; }
                catch (error) { return error.name + ":" + error.message; }
            })()
            "#,
        )
        .expect("eval");
    assert_eq!(
        core.value_to_string(value).expect("to string"),
        "TypeError:intentional failure"
    );

    // Argument conversion failures propagate the original JS throw.
    let value = core
        .eval_script(
            "symbol.js",
            r#"
            (() => {
                try { demo.store(Symbol("x")); return "not thrown"; }
                catch (error) { return error.name; }
            })()
            "#,
        )
        .expect("eval");
    assert_eq!(core.value_to_string(value).expect("to string"), "TypeError");
    // No resource was allocated by the failed call.
    assert_eq!(core.resource_count().expect("count"), 0);
}

#[test]
fn duplicate_extensions_and_ops_are_rejected() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    let err = core
        .register_extension(DemoExtension)
        .expect_err("duplicate extension");
    assert!(matches!(
        err,
        SinterError::DuplicateExtension { name: "demo" }
    ));

    struct ClashingExtension;
    impl Extension for ClashingExtension {
        fn name(&self) -> &'static str {
            "clashing"
        }
        fn ops(&self) -> Vec<OpDescriptor> {
            vec![OpDescriptor::sync("op_add", op_add)]
        }
    }
    let err = core
        .register_extension(ClashingExtension)
        .expect_err("duplicate op");
    assert!(matches!(err, SinterError::DuplicateOp { op: "op_add" }));
    // Nothing from the failed extension was installed.
    assert_eq!(core.extension_names(), &["demo"]);
    assert_eq!(core.ops().len(), 6);
}

#[test]
fn deno_namespace_is_only_installed_with_ops() {
    let mut core = RuntimeCore::new().expect("runtime");
    let value = core.eval_script("no-deno.js", "typeof Deno").expect("eval");
    assert_eq!(core.value_to_string(value).expect("to string"), "undefined");
    // Polling an idle, attached event loop is a no-op.
    assert!(core.poll_event_loop().is_idle());
}

struct EmptyExtension;
impl Extension for EmptyExtension {
    fn name(&self) -> &'static str {
        "empty"
    }
}

#[test]
fn empty_extension_registers_without_installing_deno() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(EmptyExtension).expect("register");
    let value = core
        .eval_script("still-no-deno.js", "typeof Deno")
        .expect("eval");
    assert_eq!(core.value_to_string(value).expect("to string"), "undefined");
}

#[test]
fn jit_mode_is_reported_consistently() {
    let core = RuntimeCore::new().expect("runtime");
    assert_eq!(core.jit_mode(), JitMode::from_env());
    // Explicitly configuring the same ambient mode is idempotent within the
    // process; a different mode after VM creation is reported, not ignored.
    let ambient = JitMode::from_env();
    let other = match ambient {
        JitMode::Enabled => JitMode::Disabled,
        JitMode::Disabled => JitMode::Enabled,
    };
    let err = RuntimeCore::with_options(RuntimeOptions::new().with_jit(other))
        .expect_err("JIT mode is frozen once a VM exists");
    assert!(matches!(err, SinterError::Jit(_)));
}

#[test]
fn async_ops_settle_through_poll_event_loop() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");

    // Fulfilment: completion posted from another thread (proves the sender is
    // Send); the promise reaction runs during poll_event_loop's microtask
    // drain after the completion is applied.
    core.eval_script(
        "defer.js",
        "globalThis.asyncOut = ''; demo.defer().then(v => { globalThis.asyncOut = v; });",
    )
    .expect("eval");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("op_defer stored its id");
    assert_eq!(core.pending_promise_count(), 1);
    assert!(core.ops().get("op_defer").unwrap().is_async);

    let sender = core.completion_sender();
    assert_eq!(
        sender.fulfill(promise_id, CompletionValue::String("done".to_owned())),
        Ok(())
    );
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert_eq!(core.pending_promise_count(), 0);

    let value = core.eval_script("read-async.js", "asyncOut").expect("eval");
    assert_eq!(core.value_to_string(value).expect("to string"), "done");

    // Rejection: CompletionError::Range becomes a RangeError in JS.
    core.eval_script(
        "defer-reject.js",
        "globalThis.errName = ''; globalThis.errMsg = ''; demo.defer().catch(e => { globalThis.errName = e.name; globalThis.errMsg = e.message; });",
    )
    .expect("eval");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("id");
    core.completion_sender()
        .reject(promise_id, CompletionError::range_error("out of range"))
        .expect("send rejection");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    let name = core.eval_script("err-name.js", "errName").expect("eval");
    assert_eq!(core.value_to_string(name).expect("to string"), "RangeError");
    let message = core.eval_script("err-message.js", "errMsg").expect("eval");
    assert_eq!(
        core.value_to_string(message).expect("to string"),
        "out of range"
    );

    // Unknown promise ids are ignored rather than panicking or settling the
    // wrong promise.
    core.completion_sender()
        .fulfill(999_999, CompletionValue::Undefined)
        .expect("send");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 0);
}

#[test]
fn completion_enqueued_during_microtasks_settles_on_the_next_poll() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(MicrotaskWakeExtension)
        .expect("register");

    core.eval_script(
        "microtask-wake.js",
        r#"
        globalThis.order = [];
        globalThis.wokeSecond = false;
        const first = wakeDemo.first();
        const second = wakeDemo.second();
        first.then((value) => {
            order.push("first:" + value);
            wokeSecond = wakeDemo.wakeSecond();
        });
        second.then((value) => { order.push("second:" + value); });
        "#,
    )
    .expect("eval");
    assert_eq!(core.pending_promise_count(), 2);

    core.completion_sender()
        .try_fulfill(1, CompletionValue::String("go".to_owned()))
        .expect("queue first completion");

    // First poll settles the first promise; its reaction runs during the
    // microtask drain and enqueues the second completion (owner-thread send
    // nested inside the drain, after `drain_completions` already ran).
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert_eq!(core.pending_promise_count(), 1);
    let woke = core.eval_script("woke.js", "wokeSecond").expect("eval");
    assert!(
        woke.as_bool(),
        "owner-thread fulfill from a reaction must succeed without blocking"
    );

    // The message enqueued during the drain is not lost: the next poll
    // settles it.
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert_eq!(core.pending_promise_count(), 0);

    let order = core
        .eval_script("order.js", "order.join(',')")
        .expect("eval");
    assert_eq!(
        core.value_to_string(order).expect("string"),
        "first:go,second:7"
    );
}

#[test]
fn wait_for_progress_buffers_a_completion_and_poll_keeps_fifo_order() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    core.eval_script(
        "buffered.js",
        "globalThis.order = []; for (let i = 0; i < 2; i++) demo.defer().then(v => order.push(v));",
    )
    .expect("eval");
    assert_eq!(core.pending_promise_count(), 2);

    // Nothing is queued: the wait times out without claiming progress.
    assert!(!core.wait_for_progress(std::time::Duration::from_millis(5)));

    let sender = core.completion_sender();
    sender
        .try_fulfill(1, CompletionValue::Int(10))
        .expect("queue first");
    // Receives one message into the runtime buffer without settling it.
    assert!(core.wait_for_progress(std::time::Duration::from_secs(1)));
    assert_eq!(core.pending_promise_count(), 2);

    // The second message stays in the channel; one poll drains the buffer
    // before the channel, preserving FIFO settlement order.
    sender
        .try_fulfill(2, CompletionValue::Int(20))
        .expect("queue second");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 2);
    assert_eq!(core.pending_promise_count(), 0);

    let order = core
        .eval_script("order.js", "order.join(',')")
        .expect("eval");
    assert_eq!(core.value_to_string(order).expect("string"), "10,20");
}

#[test]
fn wait_for_progress_wakes_on_a_worker_completion() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    core.eval_script(
        "wake.js",
        "globalThis.out = ''; demo.defer().then(v => { out = v; });",
    )
    .expect("eval");
    assert_eq!(core.pending_promise_count(), 1);

    let sender = core.completion_sender();
    let worker = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(5));
        sender.fulfill(1, CompletionValue::String("woken".to_owned()))
    });

    // Only a completion message can make this return true (the wait would
    // time out and return false otherwise), so waking is not lost.
    assert!(core.wait_for_progress(std::time::Duration::from_secs(5)));
    worker.join().expect("worker").expect("fulfill");
    assert_eq!(core.pending_promise_count(), 1);

    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    let out = core.eval_script("read.js", "out").expect("eval");
    assert_eq!(core.value_to_string(out).expect("string"), "woken");
}

#[test]
fn async_ops_deliver_bytes_as_independent_uint8_arrays() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");

    core.eval_script(
        "defer-bytes.js",
        "globalThis.bytesOut = null; demo.defer().then(v => { globalThis.bytesOut = v; });",
    )
    .expect("eval");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("op_defer stored its id");

    // The payload includes NUL and non-UTF-8 bytes, and the sender runs on a
    // worker thread (CompletionValue::Bytes must be Send).
    let payload = bytes::Bytes::from_static(&[0x00, 0x01, 0x7f, 0x80, 0xfe, 0xff]);
    let worker_payload = payload.clone();
    let sender = core.completion_sender();
    std::thread::spawn(move || {
        sender
            .fulfill(promise_id, CompletionValue::Bytes(worker_payload))
            .expect("send bytes completion");
    })
    .join()
    .expect("worker thread");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert_eq!(core.pending_promise_count(), 0);

    core.eval_script(
        "read-bytes.js",
        r#"
            globalThis.bytesSummary = [
                bytesOut instanceof Uint8Array,
                bytesOut.buffer instanceof ArrayBuffer,
                bytesOut.byteOffset,
                bytesOut.byteLength,
                Array.from(bytesOut).join(","),
                Object.prototype.toString.call(bytesOut),
            ].join("|");
            "#,
    )
    .expect("eval summary");
    let summary = core
        .eval_script("bytes-summary.js", "bytesSummary")
        .expect("eval");
    assert_eq!(
        core.value_to_string(summary).expect("to string"),
        "true|true|0|6|0,1,127,128,254,255|[object Uint8Array]"
    );

    // JS owns a copy: mutating the view leaves the worker-side Bytes shared
    // allocation unchanged.
    core.eval_script("mutate-bytes.js", "bytesOut[0] = 99; bytesOut[1] = 42;")
        .expect("mutate");
    assert_eq!(&payload[..], &[0x00, 0x01, 0x7f, 0x80, 0xfe, 0xff]);

    // Empty payload resolves to a zero-length Uint8Array, not undefined.
    core.eval_script(
        "defer-empty-bytes.js",
        "globalThis.emptyBytes = null; demo.defer().then(v => { globalThis.emptyBytes = v; });",
    )
    .expect("eval");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("id");
    core.completion_sender()
        .try_fulfill(promise_id, CompletionValue::Bytes(bytes::Bytes::new()))
        .expect("send empty bytes");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    core.eval_script(
        "empty-bytes-summary.js",
        "globalThis.emptyBytesSummary = [emptyBytes instanceof Uint8Array, emptyBytes.byteLength, emptyBytes.buffer instanceof ArrayBuffer].join('|');",
    )
    .expect("eval");
    let empty_summary = core
        .eval_script("empty-bytes-read.js", "emptyBytesSummary")
        .expect("eval");
    assert_eq!(
        core.value_to_string(empty_summary).expect("to string"),
        "true|0|true"
    );
}

#[test]
fn dropping_runtime_releases_pending_promises_and_closes_sender() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    core.eval_script("leak.js", "globalThis.p = demo.defer();")
        .expect("eval");
    let promise_id = core
        .with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("id");
    assert_eq!(core.pending_promise_count(), 1);
    let sender = core.completion_sender();
    drop(core);
    assert!(
        sender
            .fulfill(promise_id, CompletionValue::Undefined)
            .is_err()
    );
}

// ---------------------------------------------------------------------------
// Cancellation (AbortHandle) and backpressure.
//
// `op_defer_cancellable` registers a cancellable pending promise and exposes
// both its id and abort handle through extension state so tests can drive the
// cancellation from Rust; `op_cancel_last` lets JavaScript cancel the most
// recent deferred promise (the path a Week-4 `AbortController` would use).
// ---------------------------------------------------------------------------

fn op_defer_cancellable(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let (promise_id, handle) = invocation.create_cancellable_pending_promise()?;
    let _ = state.set_extension("last_promise_id", promise_id);
    let _ = state.set_extension("last_abort_handle", handle);
    Ok(OpResult::Async { promise_id })
}

fn op_cancel_last(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let promise_id = state
        .extension::<u32>("last_promise_id")
        .copied()
        .ok_or_else(|| OpError::internal("no deferred promise to cancel"))?;
    Ok(OpResult::Sync(Value::from_bool(
        invocation.abort_pending(promise_id),
    )))
}

struct CancelExtension;

impl Extension for CancelExtension {
    fn name(&self) -> &'static str {
        "cancel"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![
            OpDescriptor::asynchronous("op_defer_cancellable", op_defer_cancellable),
            OpDescriptor::sync("op_cancel_last", op_cancel_last),
        ]
    }

    fn bootstrap_js(&self) -> &'static str {
        r#"
        const ops = Deno.core.ops;
        globalThis.cancelDemo = {
            defer: () => ops.op_defer_cancellable(),
            cancelLast: () => ops.op_cancel_last(),
        };
        "#
    }
}

fn last_promise_id(core: &RuntimeCore) -> u32 {
    core.with_op_state(|state| state.extension::<u32>("last_promise_id").copied())
        .expect("op state")
        .expect("a deferred promise id")
}

#[test]
fn aborting_a_pending_promise_rejects_it_with_abort_error() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(CancelExtension).expect("register");

    core.eval_script(
        "defer.js",
        "globalThis.out = ''; cancelDemo.defer().catch(e => { globalThis.out = e.name + ':' + e.message; });",
    )
    .expect("eval");
    let promise_id = last_promise_id(&core);
    assert_eq!(core.pending_promise_count(), 1);

    // The op's handle clone observes the abort (clones share state).
    let handle = core
        .with_op_state(|state| state.extension::<AbortHandle>("last_abort_handle").cloned())
        .expect("op state")
        .expect("abort handle");
    assert!(!handle.is_aborted());

    assert!(core.abort_pending(promise_id));
    assert!(handle.is_aborted());

    let report = core.poll_event_loop();
    assert_eq!(report.promises_aborted, 1);
    assert_eq!(report.promises_settled, 0);
    assert_eq!(core.pending_promise_count(), 0);

    let value = core.eval_script("read.js", "out").expect("eval");
    assert_eq!(
        core.value_to_string(value).expect("to string"),
        "AbortError:The operation was aborted"
    );

    // The entry is gone: further aborts report false and a late completion
    // for the aborted id is ignored instead of settling anything.
    assert!(!core.abort_pending(promise_id));
    assert_eq!(
        core.completion_sender()
            .try_fulfill(promise_id, CompletionValue::String("late".to_owned())),
        Ok(())
    );
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 0);
    assert_eq!(report.promises_aborted, 0);
}

#[test]
fn abort_wins_over_completion_queued_before_the_next_poll() {
    // Locks the first-settlement-wins ordering *within one poll*: the pending
    // table is reaped before completion messages are drained, so a completion
    // that arrives after abort() but before poll_event_loop cannot override
    // the AbortError.
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(CancelExtension).expect("register");

    core.eval_script(
        "defer.js",
        "globalThis.out = ''; cancelDemo.defer().catch(e => { globalThis.out = e.name + ':' + e.message; });",
    )
    .expect("eval");
    let promise_id = last_promise_id(&core);

    // 1. Abort marks the entry (not yet reaped).
    assert!(core.abort_pending(promise_id));
    // 2. A late completion is queued BEFORE the next poll.
    core.completion_sender()
        .try_fulfill(promise_id, CompletionValue::String("late".to_owned()))
        .expect("queue has room");
    assert_eq!(core.pending_promise_count(), 1);

    // 3. One poll performs both steps: reap first, then drain.
    let report = core.poll_event_loop();
    assert_eq!(report.promises_aborted, 1);
    assert_eq!(report.promises_settled, 0);
    assert_eq!(core.pending_promise_count(), 0);

    let value = core.eval_script("read.js", "out").expect("eval");
    assert_eq!(
        core.value_to_string(value).expect("to string"),
        "AbortError:The operation was aborted"
    );
}

#[test]
fn full_queue_leaves_pending_promises_intact_and_retryable() {
    // A `Full` result means the message was NOT queued; the pending promise
    // must stay in the table exactly as it was, and a retry after the queue
    // drained must settle it normally (no dangling promise inside one
    // runtime lifetime).
    const CAPACITY: u32 = 1024;
    const OVERFLOW: u32 = 6;

    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    core.eval_script(
        "flood.js",
        &format!(
            "globalThis.count = 0; for (let i = 0; i < {}; i++) demo.defer().then(() => globalThis.count++);",
            CAPACITY + OVERFLOW
        ),
    )
    .expect("eval");
    let total = usize::try_from(CAPACITY + OVERFLOW).expect("total fits usize");
    assert_eq!(core.pending_promise_count(), total);

    let sender = core.completion_sender();
    for id in 1..=CAPACITY {
        let _ = sender.try_fulfill(id, CompletionValue::Int(id as i32));
    }
    // The overflow completions are rejected by backpressure.
    for id in (CAPACITY + 1)..=(CAPACITY + OVERFLOW) {
        assert_eq!(
            sender.try_fulfill(id, CompletionValue::Int(id as i32)),
            Err(sinter_core::CompletionSendError::Full)
        );
    }

    // The rejected ids are still pending, untouched: nothing was removed from
    // the table by the failed send, so there is no hidden loss.
    assert_eq!(core.pending_promise_count(), total);

    // After the queue drained, the retry goes through and settles normally.
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, usize::try_from(CAPACITY).unwrap());
    for id in (CAPACITY + 1)..=(CAPACITY + OVERFLOW) {
        assert_eq!(
            sender.try_fulfill(id, CompletionValue::Int(id as i32)),
            Ok(()),
            "retry after drain should succeed for id {id}"
        );
    }
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, usize::try_from(OVERFLOW).unwrap());
    assert_eq!(core.pending_promise_count(), 0);
    let value = core.eval_script("read.js", "count").expect("eval");
    assert_eq!(value.as_i32(), (CAPACITY + OVERFLOW) as i32);
}

#[test]
fn javascript_can_cancel_a_pending_op_through_a_sync_op() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(CancelExtension).expect("register");

    // A JS-side controller (Week-4's AbortController will look like this)
    // cancels the in-flight async op while it is still pending.
    core.eval_script(
        "cancel-from-js.js",
        "globalThis.out = ''; const p = cancelDemo.defer(); p.catch(e => { globalThis.out = e.name; }); cancelDemo.cancelLast();",
    )
    .expect("eval");
    // Nothing settled yet: the rejection happens at the next poll.
    assert_eq!(core.pending_promise_count(), 1);
    let report = core.poll_event_loop();
    assert_eq!(report.promises_aborted, 1);
    assert_eq!(core.pending_promise_count(), 0);

    let value = core.eval_script("read.js", "out").expect("eval");
    assert_eq!(
        core.value_to_string(value).expect("to string"),
        "AbortError"
    );
}

#[test]
fn worker_side_abort_rejection_maps_to_abort_error() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(CancelExtension).expect("register");

    core.eval_script(
        "worker-abort.js",
        "globalThis.out = ''; cancelDemo.defer().catch(e => { globalThis.out = e.name + ':' + e.message; });",
    )
    .expect("eval");
    let promise_id = last_promise_id(&core);
    // A worker that observes cancellation sends an explicit abort rejection.
    core.completion_sender()
        .try_reject(promise_id, CompletionError::abort("cancelled by worker"))
        .expect("queue has room");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert_eq!(report.promises_aborted, 0);

    let value = core.eval_script("read.js", "out").expect("eval");
    assert_eq!(
        core.value_to_string(value).expect("to string"),
        "AbortError:cancelled by worker"
    );
}

#[test]
fn completion_channel_applies_backpressure_and_recovers() {
    // Capacity is `COMPLETION_CHANNEL_CAPACITY` in `sinter-core/src/async_ops.rs`.
    const CAPACITY: u32 = 1024;
    let overflow: u32 = 76;

    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");

    // Create more pending promises than the channel can hold.
    core.eval_script(
        "flood.js",
        &format!(
            "globalThis.count = 0; for (let i = 0; i < {}; i++) demo.defer().then(() => globalThis.count++);",
            CAPACITY + overflow
        ),
    )
    .expect("eval");
    let total = usize::try_from(CAPACITY + overflow).expect("total fits usize");
    assert_eq!(core.pending_promise_count(), total);

    // Filling to capacity succeeds; the excess is rejected as Full.
    let sender = core.completion_sender();
    for id in 1..=CAPACITY {
        assert_eq!(
            sender.try_fulfill(id, CompletionValue::Int(id as i32)),
            Ok(()),
            "id {id} should fit"
        );
    }
    for id in (CAPACITY + 1)..=(CAPACITY + overflow) {
        assert_eq!(
            sender.try_fulfill(id, CompletionValue::Int(id as i32)),
            Err(sinter_core::CompletionSendError::Full),
            "id {id} should be rejected by backpressure"
        );
    }

    // One poll drains exactly one queue worth of completions.
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, usize::try_from(CAPACITY).unwrap());
    assert_eq!(
        core.pending_promise_count(),
        usize::try_from(overflow).unwrap()
    );

    // Capacity is free again; the retained completions go through now.
    for id in (CAPACITY + 1)..=(CAPACITY + overflow) {
        assert_eq!(
            sender.try_fulfill(id, CompletionValue::Int(id as i32)),
            Ok(())
        );
    }
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, usize::try_from(overflow).unwrap());
    assert_eq!(core.pending_promise_count(), 0);

    // Every promise reaction ran.
    let value = core.eval_script("read.js", "count").expect("eval");
    assert_eq!(value.as_i32(), (CAPACITY + overflow) as i32);
}

// ---------------------------------------------------------------------------
// rid leak assertions: resources owned by a runtime are destroyed exactly
// once, whether closed explicitly or dropped with the runtime.
// ---------------------------------------------------------------------------

/// Test resource whose destructor increments a shared counter.
///
/// The counter is an `Arc<AtomicU32>` cloned by the test *outside* the
/// runtime, so the count is still readable after the runtime (and its
/// `OpState`, including the extension-state copy of the counter) is dropped.
struct TrackedResource(Arc<AtomicU32>);

impl Drop for TrackedResource {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

fn op_store_tracked(
    state: &mut OpState,
    _invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let counter = state
        .extension::<Arc<AtomicU32>>("tracked_drop_counter")
        .cloned()
        .ok_or_else(|| OpError::internal("drop counter not initialised"))?;
    let rid = state.put(TrackedResource(counter));
    let rid_i32 = i32::try_from(rid).map_err(|_| OpError::range_error("rid overflow"))?;
    Ok(OpResult::Sync(Value::from_i32(rid_i32)))
}

fn op_close_tracked(
    state: &mut OpState,
    invocation: &mut OpInvocation<'_>,
) -> Result<OpResult, OpError> {
    let rid = invocation.arg_u32(0)?;
    Ok(OpResult::Sync(Value::from_bool(state.remove(rid))))
}

struct LeakExtension {
    counter: Arc<AtomicU32>,
}

impl Extension for LeakExtension {
    fn name(&self) -> &'static str {
        "leak"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        vec![
            OpDescriptor::sync("op_store_tracked", op_store_tracked),
            OpDescriptor::sync("op_close_tracked", op_close_tracked),
        ]
    }

    fn bootstrap_js(&self) -> &'static str {
        r#"{
        const ops = Deno.core.ops;
        globalThis.leakDemo = {
            store: () => ops.op_store_tracked(),
            close: (rid) => ops.op_close_tracked(rid),
        };
        }"#
    }

    fn on_init(&self, state: &mut OpState) {
        let _ = state.set_extension("tracked_drop_counter", Arc::clone(&self.counter));
    }
}

#[test]
fn resources_are_dropped_exactly_once_on_close_and_runtime_drop() {
    let counter = Arc::new(AtomicU32::new(0));
    let drops = || counter.load(Ordering::Acquire);

    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(LeakExtension {
        counter: Arc::clone(&counter),
    })
    .expect("register");

    let rid_value = core
        .eval_script("store.js", "leakDemo.store()")
        .expect("eval");
    let rid_a = u32::try_from(rid_value.as_i32()).expect("rid fits u32");
    let rid_value = core
        .eval_script("store2.js", "leakDemo.store()")
        .expect("eval");
    let rid_b = u32::try_from(rid_value.as_i32()).expect("rid fits u32");
    assert_ne!(rid_a, rid_b, "rids are never reused");
    assert_eq!(core.resource_count().expect("count"), 2);

    let allocated_before = core
        .with_op_state(|state| state.allocated_count())
        .expect("op state");

    // Explicit close destroys the first resource.
    let closed = core
        .eval_script("close.js", &format!("leakDemo.close({rid_a})"))
        .expect("eval");
    assert!(closed.as_bool());
    assert_eq!(core.resource_count().expect("count"), 1);
    assert_eq!(drops(), 1);

    // rid allocation stays monotonic across closes (leak accounting sanity).
    let rid_value = core
        .eval_script("store3.js", "leakDemo.store()")
        .expect("eval");
    let rid_c = u32::try_from(rid_value.as_i32()).expect("rid fits u32");
    assert!(rid_c > rid_b);
    let allocated_after = core
        .with_op_state(|state| state.allocated_count())
        .expect("op state");
    assert_eq!(allocated_after, allocated_before + 1);

    // Dropping the runtime with resources still open is the safety net:
    // each destructor runs exactly once (never zero, never twice). Both
    // `rid_b` and `rid_c` are still open here, so the counter goes 1 -> 3.
    assert_eq!(drops(), 1);
    drop(core);
    assert_eq!(drops(), 3);
}

#[test]
fn completion_sender_guard_returns_owner_thread_on_the_runtime_thread() {
    let core = RuntimeCore::new().expect("runtime");
    let sender = core.completion_sender();
    assert!(sender.is_owner_thread());

    // The completion channel is bounded at 1024.
    for id in 1..=1024u32 {
        sender
            .try_fulfill(id, CompletionValue::Undefined)
            .expect("fits");
    }

    // Blocking entry points called from the owning thread must return
    // immediately with OwnerThread instead of deadlocking the runtime.
    let started = std::time::Instant::now();
    let error = sender
        .fulfill(0, CompletionValue::Undefined)
        .expect_err("full queue on the owning thread");
    assert_eq!(error, CompletionSendError::OwnerThread);
    assert!(error.is_owner_thread());
    assert_eq!(
        sender.reject(0, CompletionError::message("full")),
        Err(CompletionSendError::OwnerThread)
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "owner-thread send must not block"
    );
    assert_eq!(sender.queued_count(), 1024);

    // A worker thread with the same sender clone blocks until the owner
    // drains a slot; here the test drains via polling the queue length only
    // after the runtime is dropped, which closes the channel and unblocks
    // the worker with Closed.
    let worker_sender = sender.clone();
    let worker = std::thread::spawn(move || {
        assert!(!worker_sender.is_owner_thread());
        worker_sender.fulfill(0, CompletionValue::Undefined)
    });
    drop(sender);
    drop(core);
    assert_eq!(
        worker.join().expect("worker"),
        Err(CompletionSendError::Closed)
    );
}

#[test]
fn completion_sender_reports_closed_after_runtime_drop() {
    let core = RuntimeCore::new().expect("runtime");
    let sender = core.completion_sender();
    drop(core);
    assert_eq!(
        sender.fulfill(1, CompletionValue::Undefined),
        Err(CompletionSendError::Closed)
    );
    assert_eq!(
        sender.reject(1, CompletionError::message("gone")),
        Err(CompletionSendError::Closed)
    );
}

// ---------------------------------------------------------------------------
// Week 11 Track A: owner assertions, drop order, zero-leak/zero-deadlock
// matrix and microtask/timeout boundaries.
// ---------------------------------------------------------------------------

struct DropFlag(Arc<AtomicU32>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::AcqRel);
    }
}

struct DropOrderExtension {
    counter: Arc<AtomicU32>,
}

impl Extension for DropOrderExtension {
    fn name(&self) -> &'static str {
        "drop-order"
    }

    fn ops(&self) -> Vec<OpDescriptor> {
        Vec::new()
    }

    fn bootstrap_js(&self) -> &'static str {
        ""
    }

    fn on_init(&self, state: &mut OpState) {
        let _ = state.set_extension("drop_order_flag", DropFlag(Arc::clone(&self.counter)));
    }
}

#[test]
fn runtime_options_is_clone_and_owner_thread_is_recorded() {
    fn assert_clone<T: Clone>() {}
    assert_clone::<RuntimeOptions>();

    let core = RuntimeCore::new().expect("runtime");
    assert_eq!(core.owner_thread(), std::thread::current().id());
    assert_eq!(
        core.event_loop().owner_thread(),
        std::thread::current().id()
    );
    assert_eq!(core.event_loop().off_owner_callback_count(), 0);
    // RuntimeCore: !Send + !Sync and RuntimeOptions: !Copy are locked by
    // compile_fail doctests on the types in runtime.rs.
}

#[test]
fn runtime_drop_with_pending_resource_extension_and_blocked_sender_is_clean() {
    let resource_drops = Arc::new(AtomicU32::new(0));
    let extension_drops = Arc::new(AtomicU32::new(0));

    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(LeakExtension {
        counter: Arc::clone(&resource_drops),
    })
    .expect("register leak extension");
    core.register_extension(DropOrderExtension {
        counter: Arc::clone(&extension_drops),
    })
    .expect("register drop-order extension");
    core.register_extension(DemoExtension)
        .expect("register demo extension");

    core.eval_script(
        "combined.js",
        "globalThis.pending = demo.defer(); leakDemo.store(); leakDemo.store();",
    )
    .expect("eval");
    assert_eq!(core.pending_promise_count(), 1);
    assert_eq!(core.resource_count().expect("count"), 2);
    assert_eq!(resource_drops.load(Ordering::Acquire), 0);
    assert_eq!(extension_drops.load(Ordering::Acquire), 0);

    // Fill the bounded completion channel, then block a worker sender on it.
    let sender = core.completion_sender();
    for id in 1..=1024u32 {
        sender
            .try_fulfill(id, CompletionValue::Undefined)
            .expect("fits");
    }
    let worker_sender = sender.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let result = worker_sender.fulfill(9_999, CompletionValue::Undefined);
        let _ = done_tx.send(());
        result
    });
    assert!(
        done_rx
            .recv_timeout(std::time::Duration::from_millis(50))
            .is_err(),
        "worker must block while the queue is full"
    );

    // Dropping the runtime releases pending roots, drops every resource and
    // extension value exactly once, and closes the receiver so the blocked
    // worker wakes with Closed.
    drop(core);
    assert_eq!(resource_drops.load(Ordering::Acquire), 2);
    assert_eq!(extension_drops.load(Ordering::Acquire), 1);
    assert_eq!(
        worker.join().expect("worker thread"),
        Err(CompletionSendError::Closed)
    );
    assert_eq!(
        sender.fulfill(1, CompletionValue::Undefined),
        Err(CompletionSendError::Closed)
    );
}

#[test]
fn abort_and_completion_race_does_not_touch_other_pending_promises() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(CancelExtension).expect("register");

    core.eval_script(
        "abort-late.js",
        "globalThis.out1 = ''; cancelDemo.defer().catch(e => { out1 = e.name + ':' + e.message; });",
    )
    .expect("eval first");
    let id1 = last_promise_id(&core);
    core.eval_script(
        "other-pending.js",
        "globalThis.out2 = ''; cancelDemo.defer().then(v => { out2 = 'ok:' + v; });",
    )
    .expect("eval second");
    let id2 = last_promise_id(&core);
    assert_ne!(id1, id2);
    assert_eq!(core.pending_promise_count(), 2);

    assert!(core.abort_pending(id1));
    let sender = core.completion_sender();
    sender
        .try_fulfill(id1, CompletionValue::String("late".to_owned()))
        .expect("queue has room");
    sender
        .try_fulfill(id2, CompletionValue::Int(42))
        .expect("queue has room");

    let report = core.poll_event_loop();
    assert_eq!(report.promises_aborted, 1);
    assert_eq!(report.promises_settled, 1);
    assert_eq!(core.pending_promise_count(), 0);

    let out1 = core.eval_script("read1.js", "out1").expect("eval");
    assert_eq!(
        core.value_to_string(out1).expect("string"),
        "AbortError:The operation was aborted"
    );
    let out2 = core.eval_script("read2.js", "out2").expect("eval");
    assert_eq!(core.value_to_string(out2).expect("string"), "ok:42");

    // A second late completion for the aborted id settles nothing.
    sender
        .try_fulfill(id1, CompletionValue::Int(1))
        .expect("queue has room");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 0);
    assert_eq!(report.promises_aborted, 0);
}

#[test]
fn wait_for_progress_zero_timeout_only_reports_buffered_completions() {
    let mut core = RuntimeCore::new().expect("runtime");
    core.register_extension(DemoExtension).expect("register");
    core.eval_script(
        "wait.js",
        "globalThis.out = 0; demo.defer().then(v => { out = v; });",
    )
    .expect("eval");
    let sender = core.completion_sender();
    sender
        .try_fulfill(1, CompletionValue::Int(5))
        .expect("queue has room");

    // Zero timeout never polls the channel itself.
    assert!(!core.wait_for_progress(std::time::Duration::ZERO));

    // A positive timeout moves the message into the runtime buffer; a
    // following zero-timeout call reports the buffered message immediately.
    assert!(core.wait_for_progress(std::time::Duration::from_millis(200)));
    assert!(core.wait_for_progress(std::time::Duration::ZERO));

    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert!(!core.wait_for_progress(std::time::Duration::ZERO));
    let out = core.eval_script("read.js", "out").expect("eval");
    assert_eq!(out.as_i32(), 5);
}

#[test]
fn microtask_checkpoint_drains_large_self_chaining_queue_without_budget() {
    let mut core = RuntimeCore::new().expect("runtime");
    let _ = core.take_metrics();
    core.eval_script(
        "microtask-chain.js",
        r#"
        globalThis.chainCount = 0;
        let left = 12000;
        function step() {
            chainCount++;
            if (left-- > 1) queue();
        }
        function queue() {
            Promise.resolve().then(step);
        }
        queue();
        "#,
    )
    .expect("eval");
    let count = core.eval_script("read.js", "chainCount").expect("eval");
    assert_eq!(
        count.as_i32(),
        12_000,
        "one checkpoint drains the whole self-chaining job queue; no job budget is enforced"
    );
    let metrics = core.take_metrics();
    assert!(
        metrics.microtask_drain > std::time::Duration::ZERO,
        "the 12k-job checkpoint is recorded as microtask_drain: {metrics:?}"
    );
    assert_eq!(core.pending_promise_count(), 0);
}

#[test]
fn poll_event_loop_reports_idle_and_completion_states_without_sleeping() {
    let mut core = RuntimeCore::new().expect("runtime");
    let idle = core.poll_event_loop();
    assert!(idle.is_idle(), "fresh runtime with no work: {idle:?}");

    core.register_extension(DemoExtension).expect("register");
    core.eval_script(
        "poll.js",
        "globalThis.out = 0; demo.defer().then(v => { out = v; });",
    )
    .expect("eval");
    core.completion_sender()
        .try_fulfill(1, CompletionValue::Int(9))
        .expect("queue has room");
    let report = core.poll_event_loop();
    assert_eq!(report.promises_settled, 1);
    assert_eq!(report.promises_aborted, 0);
    assert_eq!(report.timers_fired, 0);
    assert_eq!(report.events_dispatched, 0);
    assert!(!report.woken);
    assert!(!report.is_idle());
    let out = core.eval_script("read.js", "out").expect("eval");
    assert_eq!(out.as_i32(), 9);
}

#[test]
fn runtime_lifecycle_repeats_fifty_rounds_without_state_leak() {
    for round in 0..50 {
        let mut core = RuntimeCore::new().expect("runtime");
        assert!(
            core.metrics().is_zero(),
            "round {round}: fresh runtime starts with zero metrics"
        );
        assert_eq!(core.pending_promise_count(), 0);
        core.eval_script(
            "round.js",
            "Promise.resolve(1).then(v => v); let x = 1 + 1; x;",
        )
        .expect("eval");
        assert!(core.metrics().js_eval > std::time::Duration::ZERO);
        let report = core.poll_event_loop();
        assert!(report.is_idle(), "round {round}: {report:?}");
        assert_eq!(core.pending_promise_count(), 0);
        assert_eq!(core.resource_count().expect("count"), 0);
        drop(core);
    }
}
