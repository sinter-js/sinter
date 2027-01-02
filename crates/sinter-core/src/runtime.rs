//! The single-threaded runtime core: VM lifecycle, realm, ops and event loop.
//!
//! # Lifecycle
//!
//! ```text
//! LibJsVm::attach(callbacks)            // tuki_core_attach + Vm::create
//!   └─ Realm::initialize_host_defined_realm   // pushes the host execution context
//!        └─ CellRoot<Realm>                    // keeps the realm alive across GC
//!   └─ extensions register ops + bootstrap JS
//!   └─ eval_script / poll_event_loop
//! Drop:
//!   pop host execution context
//!   drop roots and context
//!   drop LibJsVm                          // Vm destroyed, then tuki_core_detach
//!   drop EventLoop                        // last: detach cancels through its callbacks
//! ```
//!
//! `RuntimeCore` is `!Send + !Sync` because it contains [`LibJsVm`]. This is
//! intentional: LibJS's GC and execution stack are thread-bound, and every GC
//! handle owned by the core must be dropped on the owning thread before the
//! VM. The field declaration order in [`RuntimeCore`] encodes the required drop
//! order; do not reorder fields without re-checking `Drop`.
//!
//! # Owner-thread enforcement
//!
//! The runtime records the [`ThreadId`] that created it and every public entry
//! point (including `Drop`) asserts that the caller is on that thread. This
//! turns a cross-thread use that escaped the compile-time `!Send + !Sync`
//! bound into an immediate, diagnosable panic before any GC handle or
//! `RefCell` is touched. `RuntimeCore` is `Clone`-free and `RuntimeOptions` is
//! `Clone` but not `Copy`.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::thread::{self, ThreadId};
use std::time::{Duration, Instant};

use sinter_libjs::LibJsVm;
use sinter_libjs::ak::{Utf16FlyString, Utf16String};
use sinter_libjs::api::{
    Attribute, CellRoot, ErrorKind, Gc, NativeFunction, Object, OwnedExecutionContext,
    PrimitiveString, PropertyAttributes, PropertyKey, Realm, Script, ThrowCompletionOr, Trace,
    Uint8Array, Utf16View, Value, Visitor, Vm,
};
use sinter_libjs::jit::{self, JitMode};

use crate::async_ops::{
    self, CompletionError, CompletionReceiver, CompletionSender, CompletionValue, OpCompletion,
    PendingPromises,
};
use crate::error::SinterError;
use crate::event_loop::{EventLoop, PollReport};
use crate::extension::Extension;
use crate::metrics::{MetricSpan, RuntimeMetrics};
use crate::ops::{OpDescriptor, OpDispatch, OpError, OpInvocation, OpRegistry, OpResult};
use crate::permissions::{PERMISSIONS_EXTENSION_KEY, Permissions};
use crate::state::OpState;

/// Property attributes for host-installed error properties (`AbortError` /
/// `PermissionDenied` `name` and `code` overrides): writable and configurable,
/// not enumerable, matching how engines install built-ins.
const fn host_property_attributes() -> PropertyAttributes {
    PropertyAttributes::new(Attribute::WRITABLE | Attribute::CONFIGURABLE)
}

/// Property attributes for the temporary bootstrap-only `globalThis.Deno`
/// binding: non-writable, non-enumerable, configurable so the runtime can
/// delete the binding again as soon as the extension bootstrap has captured
/// its ops.
const fn bootstrap_global_attributes() -> PropertyAttributes {
    PropertyAttributes::new(Attribute::CONFIGURABLE)
}

/// Property attributes for the bootstrap-only `Deno.core` / `Deno.core.ops`
/// links and the native op functions: read-only, non-enumerable and
/// non-configurable, so trusted bootstrap code can capture them but cannot
/// mutate the namespace.
const fn frozen_host_property_attributes() -> PropertyAttributes {
    PropertyAttributes::new(0)
}

/// Message used when the runtime itself rejects an aborted pending promise
/// (as opposed to a `CompletionError::Abort` sent by a worker).
const ABORT_DEFAULT_MESSAGE: &str = "The operation was aborted";

/// Options used when creating a [`RuntimeCore`].
///
/// The options are cheap to clone per worker but deliberately not `Copy`:
///
/// ```compile_fail
/// fn require_copy<T: Copy>() {}
/// require_copy::<sinter_core::RuntimeOptions>();
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuntimeOptions {
    /// Optional JIT mode to freeze for this process before the first VM is
    /// created. `None` keeps the engine default (or the ambient `LIBJS_JIT`).
    ///
    /// The mode is process-wide because the engine reads `LIBJS_JIT` when a VM
    /// is created; see [`sinter_libjs::jit`].
    pub jit: Option<JitMode>,
    /// Permission policy snapshot seeded into the runtime's [`OpState`].
    ///
    /// Defaults to [`Permissions::deny_all`] (fail-closed). Clone the same
    /// snapshot into every worker runtime; it is read-only for the runtime's
    /// lifetime and contains only plain Rust data.
    pub permissions: Permissions,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            jit: None,
            permissions: Permissions::deny_all(),
        }
    }
}

impl RuntimeOptions {
    /// Default options (ambient JIT configuration, deny-all permissions).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the process-wide JIT mode.
    #[must_use]
    pub const fn with_jit(mut self, mode: JitMode) -> Self {
        self.jit = Some(mode);
        self
    }

    /// Sets the runtime's permission snapshot.
    #[must_use]
    pub fn with_permissions(mut self, permissions: Permissions) -> Self {
        self.permissions = permissions;
        self
    }

    /// Freezes the process-wide JIT mode before any VM is created.
    ///
    /// Call this on the main thread before spawning worker threads so the
    /// `LIBJS_JIT` environment write happens while the process is still
    /// single-threaded. Later calls (including from workers) only observe the
    /// frozen mode.
    ///
    /// # Errors
    ///
    /// Fails with [`sinter_libjs::JitError::Frozen`] when the process already
    /// froze a different mode.
    pub fn prepare(self) -> Result<Self, SinterError> {
        if let Some(mode) = self.jit {
            jit::configure_process(mode)?;
        }
        Ok(self)
    }
}

/// Captured state of one JS-visible native function that dispatches to an op.
///
/// It stores only Rust data (`Rc<RefCell<OpState>>`, a function pointer and a
/// static name). It deliberately never holds `Gc`/`Value` handles, which is why
/// its [`Trace`] implementation is a no-op.
struct OpCapture {
    name: &'static str,
    dispatch: OpDispatch,
    state: Rc<RefCell<OpState>>,
    pending: Weak<RefCell<PendingPromises>>,
    completions: CompletionSender,
    metrics: Rc<RefCell<RuntimeMetrics>>,
    /// Cleared when the extension registration that created this capture is
    /// rolled back, so a bootstrap script that smuggled the native function
    /// into a global cannot invoke an unregistered op afterwards.
    active: Rc<Cell<bool>>,
}

// SAFETY: `OpCapture` reaches no GC cells; it contains only Rust-side data.
unsafe impl Trace for OpCapture {
    fn trace<'c>(&'c self, _visitor: &mut Visitor<'c>) {}
}

impl OpCapture {
    fn invoke(&self, vm: &Vm) -> ThrowCompletionOr<Value> {
        if !self.active.get() {
            return OpError::internal(format!(
                "op `{}` is not registered (extension registration was rolled back)",
                self.name
            ))
            .into_throw(vm);
        }
        let mut state = match self.state.try_borrow_mut() {
            Ok(state) => state,
            Err(_) => {
                return OpError::internal(format!(
                    "reentrant call to op `{}` while the op state is borrowed",
                    self.name
                ))
                .into_throw(vm);
            }
        };
        let pending_owner = self.pending.upgrade();
        let mut pending_guard = match pending_owner.as_ref() {
            Some(owner) => match owner.try_borrow_mut() {
                Ok(guard) => Some(guard),
                Err(_) => {
                    return OpError::internal(format!(
                        "reentrant async op `{}` while pending promises are borrowed",
                        self.name
                    ))
                    .into_throw(vm);
                }
            },
            None => None,
        };
        let result = {
            let mut invocation = OpInvocation::new(
                vm,
                self.name,
                pending_guard.as_deref_mut(),
                &self.completions,
                Some(self.metrics.as_ref()),
            );
            // Ops are extension-provided host code called from a native
            // function that cannot unwind across the VM boundary: a panic
            // escaping here would abort the whole process. Catch it and turn
            // it into an ordinary JavaScript error instead, leaving the
            // runtime alive.
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                (self.dispatch)(&mut state, &mut invocation)
            })) {
                Ok(result) => result,
                Err(payload) => Err(OpError::internal(format!(
                    "op `{}` panicked: {}",
                    self.name,
                    panic_payload_message(payload.as_ref())
                ))),
            }
        };
        match result {
            Ok(OpResult::Sync(value)) => Ok(value),
            Ok(OpResult::Async { promise_id }) => {
                match pending_guard
                    .as_deref()
                    .and_then(|pending| pending.value_of(promise_id))
                {
                    Some(value) => Ok(value),
                    None => OpError::internal(format!(
                        "async op `{}` returned unknown promise id {promise_id}",
                        self.name
                    ))
                    .into_throw(vm),
                }
            }
            Err(error) => error.into_throw(vm),
        }
    }
}

/// Extracts a printable message from a caught panic payload.
fn panic_payload_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<&'static str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic payload")
}

/// Core runtime hosted on one thread.
///
/// Field order is drop order (top to bottom). GC roots and the host execution
/// context are dropped before the VM; the event loop is declared last so it
/// outlives the VM, because `tuki_core_detach` runs the engine's `cancel`
/// callbacks. `owner` is declared last as well: it holds no resources and must
/// never be moved ahead of `vm`/`event_loop`.
///
/// `RuntimeCore` is `!Send + !Sync`; moving it to another thread is a compile
/// error:
///
/// ```compile_fail
/// fn require_send<T: Send>() {}
/// require_send::<sinter_core::RuntimeCore>();
/// ```
///
/// ```compile_fail
/// fn require_sync<T: Sync>() {}
/// require_sync::<sinter_core::RuntimeCore>();
/// ```
pub struct RuntimeCore {
    /// Execution context created by realm initialization and left on the VM's
    /// stack as the host frame. Never read after construction; owned so it
    /// outlives all script evaluations and is dropped before the VM.
    #[expect(dead_code, reason = "owned for drop order; the VM borrows it")]
    realm_context: OwnedExecutionContext,
    /// Root keeping the realm (and therefore global object and intrinsics)
    /// alive between script evaluations.
    realm: CellRoot<Realm>,
    /// Root for the temporary `Deno.core.ops` object installed while an
    /// extension bootstrap script runs. `None` outside registration: the
    /// global handle is removed once bootstrap finishes.
    ops_object: Option<CellRoot<Object>>,
    /// Shared with native-function captures so JavaScript can call ops.
    op_state: Rc<RefCell<OpState>>,
    ops: OpRegistry,
    extension_names: Vec<&'static str>,
    /// Rooted pending promises for async ops. The only strong owner is this
    /// field, so roots are released before the VM is dropped.
    pending: Rc<RefCell<PendingPromises>>,
    /// Cloneable sender handed to async ops.
    completion_tx: CompletionSender,
    /// Completion messages drained on the owning thread by `poll_event_loop`.
    completion_rx: CompletionReceiver,
    /// Completions received by `wait_for_progress` while waiting off the poll
    /// path; drained before the receiver in `drain_completions`.
    pending_completions: VecDeque<OpCompletion>,
    vm: LibJsVm,
    event_loop: Box<EventLoop>,
    /// Task-level timing counters (`RuntimeMetrics`), shared with op captures
    /// so marshalling copies can record their cost. Single-threaded
    /// (`RefCell`), no atomics; dropped after the event loop and holds no GC
    /// handles.
    metrics: Rc<RefCell<RuntimeMetrics>>,
    /// Thread that created this runtime; every public entry point asserts it.
    /// Declared last: no resources and never reordered before `vm`/`event_loop`.
    owner: ThreadId,
}

impl RuntimeCore {
    /// Creates a runtime with default options.
    ///
    /// # Errors
    ///
    /// Fails when the native endpoint cannot be attached, the archive does not
    /// match the Rust sources, or realm initialization throws.
    pub fn new() -> Result<Self, SinterError> {
        Self::with_options(RuntimeOptions::default())
    }

    /// Creates a runtime with explicit options.
    ///
    /// # Errors
    ///
    /// Fails when the requested JIT mode conflicts with an already frozen
    /// process mode, when the native endpoint cannot be attached, or when realm
    /// initialization throws.
    pub fn with_options(options: RuntimeOptions) -> Result<Self, SinterError> {
        let owner = thread::current().id();
        let options = options.prepare()?;

        let (pending, completion_tx, completion_rx) = async_ops::create_channel();

        // Boxed before attach so its inner allocation has a stable address for
        // the callback context pointers.
        let event_loop = Box::new(EventLoop::new());
        let (callbacks, context, wake_context) = event_loop.host_endpoint();

        // SAFETY: `event_loop` is boxed, moved into `Self` below, and declared
        // after `vm`, so it is alive until after `LibJsVm::drop` calls
        // `tuki_core_detach`. `event_loop` is idle and owned by this thread.
        let vm = unsafe { LibJsVm::attach(callbacks, context, wake_context) }?;

        let realm_context = {
            let engine = vm.vm();
            Realm::initialize_host_defined_realm(engine, None, None)
                .map_err(|throw| SinterError::realm_init(engine, throw.value()))?
        };
        let realm = realm_context.realm().ok_or(SinterError::RealmInit {
            message: "realm initialization completed without installing a realm".to_owned(),
        })?;

        let mut op_state = OpState::new();
        op_state.set_extension(PERMISSIONS_EXTENSION_KEY, Arc::new(options.permissions));

        Ok(Self {
            realm_context,
            realm: CellRoot::new(realm),
            ops_object: None,
            op_state: Rc::new(RefCell::new(op_state)),
            ops: OpRegistry::new(),
            extension_names: Vec::new(),
            pending,
            completion_tx,
            completion_rx,
            pending_completions: VecDeque::new(),
            vm,
            event_loop,
            metrics: Rc::new(RefCell::new(RuntimeMetrics::default())),
            owner,
        })
    }

    /// Registers an extension: ops, `on_init`, then `bootstrap_js`.
    ///
    /// Registration follows the order documented on [`Extension`]. While the
    /// bootstrap script runs, this extension's ops are exposed through a
    /// temporary `globalThis.Deno.core.ops` namespace whose properties are
    /// read-only and non-configurable; the global handle is removed again
    /// before this method returns (on success and on failure), so user scripts
    /// evaluated afterwards cannot reach raw ops through `Deno`. Bootstrap
    /// scripts are expected to capture the ops they need in closures. Only
    /// the ops declared by the extension being registered are bound into the
    /// temporary namespace, so a bootstrap script cannot see ops from earlier
    /// extensions (their closures already captured them).
    ///
    /// Registration is transactional: if any step after the op names are
    /// validated fails — a `bootstrap_js` throw or parse error, a panic in
    /// `on_init`, or a `bootstrap_js` op throwing — everything this attempt
    /// created is rolled back: ops registered by the attempt are removed from
    /// the registry (their names become registrable again), native functions
    /// handed out during bootstrap are invalidated, resources and extension
    /// entries written to [`OpState`] by `on_init`/bootstrap are dropped, and
    /// pending promises created by async ops during registration are removed
    /// (their abort handles are signalled first; a completion arriving later
    /// for one of those ids is ignored). The temporary `Deno` namespace is
    /// removed on success and on failure. Panics from `on_init` (and other
    /// host code outside an op dispatch) are resumed after rollback; a panic
    /// inside an op dispatch is caught at the op boundary and surfaces as a
    /// JavaScript error, so it fails the registration like any other
    /// bootstrap error.
    ///
    /// Entries that existed before the call and were removed or replaced
    /// during it are not restored (ownership of those values already moved
    /// to the caller that removed them), and in-place mutations through
    /// [`OpState::get_mut`]/`OpState::extension_mut` are not undone. During
    /// rollback the op registry is restored before any resource destructor
    /// runs; if a destructor panics, the table has still been cleared of
    /// every entry created by the failed attempt and the panic propagates.
    ///
    /// # Errors
    ///
    /// Fails on a duplicate extension name, duplicate/empty op name, a
    /// reentrantly borrowed op state, or a parse/runtime error in the
    /// bootstrap script.
    pub fn register_extension<E: Extension + 'static>(
        &mut self,
        extension: E,
    ) -> Result<(), SinterError> {
        self.assert_owner();
        let name = extension.name();
        if self.extension_names.contains(&name) {
            return Err(SinterError::DuplicateExtension { name });
        }

        let descriptors: Vec<OpDescriptor> = extension.ops();
        let first_new = self.ops.len();
        let indices = self.ops.register_all(descriptors)?;
        debug_assert_eq!(
            indices.first().copied(),
            (first_new < self.ops.len()).then_some(first_new)
        );
        let active = Rc::new(Cell::new(true));
        let pending_watermark = self.pending.borrow().id_watermark();

        // Everything fallible runs behind one rollback boundary;
        // `catch_unwind` extends the boundary to panics from `on_init` or
        // other host code reached during registration (panics inside an op
        // dispatch are already turned into a JavaScript error by
        // `OpCapture::invoke`) so the runtime is restored before a panic
        // resumes.
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<(), SinterError> {
                if !indices.is_empty() {
                    self.install_ops_namespace();
                    self.bind_ops(first_new..self.ops.len(), &active);
                }

                {
                    let mut state = self
                        .op_state
                        .try_borrow_mut()
                        .map_err(|_| SinterError::OpStateBorrowed)?;
                    state.begin_transaction();
                    extension.on_init(&mut state);
                }

                let bootstrap = extension.bootstrap_js();
                if !bootstrap.is_empty() {
                    let filename = format!("<bootstrap:{}>", extension.name());
                    self.eval_script(&filename, bootstrap)?;
                }
                Ok(())
            },
        ));

        // Always remove the host namespace: no raw-op handle may survive
        // bootstrap, and a failed registration must not leave one behind.
        self.remove_ops_namespace();

        match outcome {
            Ok(Ok(())) => {
                // The state borrow taken for `on_init` was released before
                // `bootstrap_js` ran and cannot outlive the closure.
                self.op_state
                    .try_borrow_mut()
                    .expect("op state borrow is released after extension registration")
                    .commit_transaction();
                self.extension_names.push(name);
                Ok(())
            }
            Ok(Err(error)) => {
                self.rollback_extension_registration(first_new, &active, pending_watermark);
                Err(error)
            }
            Err(payload) => {
                self.rollback_extension_registration(first_new, &active, pending_watermark);
                std::panic::resume_unwind(payload)
            }
        }
    }

    /// Undoes a failed [`Self::register_extension`] attempt: invalidates the
    /// native functions bound for the attempt, restores the op registry to
    /// `first_new`, drops pending promises created since `pending_watermark`,
    /// and drops resources and extension values written since the transaction
    /// began.
    ///
    /// Ordering matters: the op registry is restored first because it runs
    /// no user code, so a panicking resource destructor during the later
    /// `OpState` rollback cannot leave the registry dirty.
    fn rollback_extension_registration(
        &mut self,
        first_new: usize,
        active: &Rc<Cell<bool>>,
        pending_watermark: u32,
    ) {
        active.set(false);
        self.ops.rollback_to(first_new);
        let removed_roots = match self.pending.try_borrow_mut() {
            Ok(mut pending) => pending.rollback_from(pending_watermark),
            Err(_) => Vec::new(),
        };
        drop(removed_roots);
        if let Ok(mut state) = self.op_state.try_borrow_mut() {
            state.rollback_transaction();
        }
    }

    /// Installs a temporary `globalThis.Deno.core.ops` namespace containing
    /// every registered op.
    ///
    /// The op functions and the `core`/`ops` links are frozen (non-writable,
    /// non-configurable); the `Deno` global binding itself is configurable so
    /// [`Self::remove_ops_namespace`] can delete it once bootstrap finishes.
    fn install_ops_namespace(&mut self) {
        let engine = self.vm.vm();
        let realm = self.realm.cell();
        let deno = Object::create(engine, realm, Some(realm.object_prototype()));
        let core = Object::create(engine, realm, Some(realm.object_prototype()));
        let ops = Object::create(engine, realm, Some(realm.object_prototype()));
        // Root the ops object across the allocations performed below.
        let ops_root = CellRoot::new(ops);
        let frozen = frozen_host_property_attributes();
        core.define_direct_property(
            engine,
            &PropertyKey::from_utf8("ops"),
            Value::from_object(ops_root.cell()),
            frozen,
        );
        deno.define_direct_property(
            engine,
            &PropertyKey::from_utf8("core"),
            Value::from_object(core),
            frozen,
        );
        realm.global_object().define_direct_property(
            engine,
            &PropertyKey::from_utf8("Deno"),
            Value::from_object(deno),
            bootstrap_global_attributes(),
        );
        self.ops_object = Some(ops_root);
    }

    /// Deletes the temporary `globalThis.Deno` binding and drops the root for
    /// the bootstrap ops object.
    fn remove_ops_namespace(&mut self) {
        if self.ops_object.take().is_none() {
            return;
        }
        let engine = self.vm.vm();
        let global = self.realm.cell().global_object();
        let key = PropertyKey::from_utf8("Deno");
        // Direct storage deletion ignores attribute checks: the binding was
        // installed by the host and must never outlive bootstrap, even if a
        // bootstrap script replaced its attributes.
        if global.storage_has(&key) {
            global.storage_delete(engine, &key);
        }
    }

    /// Installs native functions for the ops in `range` under the temporary
    /// `Deno.core.ops` object, sharing `active` so rollback can invalidate
    /// them.
    fn bind_ops(&self, range: std::ops::Range<usize>, active: &Rc<Cell<bool>>) {
        let engine = self.vm.vm();
        let realm = self.realm.cell();
        let ops_object = self
            .ops_object
            .as_ref()
            .expect("ops object is installed before binding")
            .cell();
        for index in range {
            let descriptor = *self
                .ops
                .get_by_index(index)
                .expect("op index comes from the registry");
            let captures = OpCapture {
                name: descriptor.name,
                dispatch: descriptor.dispatch,
                state: Rc::clone(&self.op_state),
                pending: async_ops::weak(&self.pending),
                completions: self.completion_tx.clone(),
                metrics: Rc::clone(&self.metrics),
                active: Rc::clone(active),
            };
            let js_name = Utf16FlyString::from_utf8(descriptor.name);
            let function = NativeFunction::create_with_name(
                engine,
                realm,
                &js_name,
                captures,
                |vm, capture: &OpCapture| capture.invoke(vm),
            );
            ops_object.define_direct_property(
                engine,
                &PropertyKey::from_utf8(descriptor.name),
                Value::from_object(function),
                frozen_host_property_attributes(),
            );
        }
    }

    /// Parses and evaluates a classic script, then drains the microtask queue.
    ///
    /// The returned value is the script's completion value. When the script
    /// throws (or parsing fails), an error is returned and the host frame stays
    /// usable.
    ///
    /// # Errors
    ///
    /// Returns [`SinterError::Parse`] for syntax errors and
    /// [`SinterError::Exception`] for an uncaught JavaScript exception.
    pub fn eval_script(&mut self, filename: &str, source: &str) -> Result<Value, SinterError> {
        self.assert_owner();
        let eval_span = self.begin_metric_span();
        let engine = self.vm.vm();
        let realm = self.realm.cell();
        let source_utf16 = Utf16String::from_utf8(source);
        let script = match Script::parse_with_filename(engine, &source_utf16, realm, filename) {
            Ok(script) => script,
            Err(errors) => {
                self.end_js_eval(eval_span);
                let message = errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ");
                return Err(SinterError::Parse {
                    filename: filename.to_owned(),
                    message,
                });
            }
        };
        // Root the script across evaluation: running it may allocate and
        // trigger GC before the first bytecode reads it.
        let script_root = CellRoot::new(script);
        let result = engine.run_script(script_root.cell(), None);
        self.end_js_eval(eval_span);
        match result {
            Ok(value) => {
                drop(script_root);
                self.drain_microtasks();
                Ok(value)
            }
            Err(throw) => Err(SinterError::exception(engine, throw.value())),
        }
    }

    /// Drains queued promise jobs (the microtask checkpoint).
    ///
    /// Called automatically at the end of [`eval_script`](Self::eval_script)
    /// and [`poll_event_loop`](Self::poll_event_loop).
    ///
    /// # No per-checkpoint job budget
    ///
    /// The engine call drains the complete promise-job queue in one pass. The
    /// pinned engine (`libjs-sys` `7d70988`) exposes no public "run one job"
    /// or "run at most N jobs" API, and the two candidate workarounds were
    /// evaluated in Week 11 and rejected:
    ///
    /// * overriding `set_host_enqueue_promise_job` to defer jobs beyond a
    ///   budget cannot preserve `await`: an `await` in an async function
    ///   drives `run_queued_promise_jobs_for_await`, which only drains the
    ///   engine's internal queue and panics (`the awaited promise settled`) if
    ///   the awaited reaction was deferred to the host;
    /// * `request_interrupt()` poisons the VM for good, so it cannot be used
    ///   on a reusable runtime.
    ///
    /// A budget is therefore **not** enforced (no silent truncation, no fake
    /// constant); the limitation is tracked as gap `#1` and locked by the
    /// large-job-chain regression test in `tests/runtime.rs`. Revisit if a
    /// per-job hook lands upstream.
    pub fn drain_microtasks(&mut self) {
        self.assert_owner();
        let span = self.begin_metric_span();
        self.vm.vm().run_queued_promise_jobs();
        self.end_microtask_drain(span);
    }

    /// Settles completed async ops, reaps aborted pending promises (rejecting
    /// them with an `AbortError`), fires due engine timers, dispatches
    /// deferred events, then drains microtasks.
    ///
    /// One call performs one pass; callers that wait for work should loop until
    /// the returned report is idle, no timers are armed and
    /// [`pending_promise_count`](Self::pending_promise_count) is zero.
    pub fn poll_event_loop(&mut self) -> PollReport {
        self.assert_owner();
        let aborted = self.reap_aborted();
        let settled = self.drain_completions();
        let poll_span = self.begin_metric_span();
        let mut report = self.event_loop.poll();
        // Timer/event callbacks are JavaScript execution; op marshalling
        // nested inside them is excluded by the span accounting.
        self.end_js_eval(poll_span);
        report.promises_settled = settled;
        report.promises_aborted = aborted;
        self.drain_microtasks();
        report
    }

    /// Blocks the owning thread until a completion arrives, an event-loop
    /// timer becomes due, or `timeout` elapses.
    ///
    /// Returns `true` when a completion message was received (it is buffered
    /// and settled by the next `poll_event_loop`). Callers that poll while
    /// top-level `await` or async-op promises are pending should use this
    /// instead of spinning with `yield_now`/short sleeps: completion messages
    /// wake the wait immediately, and the wait is capped at the earliest
    /// timer deadline.
    pub fn wait_for_progress(&mut self, timeout: Duration) -> bool {
        self.assert_owner();
        if !self.pending_completions.is_empty() {
            return true;
        }
        let wait = bounded_wait(timeout, self.event_loop.next_deadline(), Instant::now());
        if wait.is_zero() {
            return false;
        }
        match self.completion_rx.recv_timeout(wait) {
            Ok(completion) => {
                self.pending_completions.push_back(completion);
                true
            }
            Err(_) => false,
        }
    }

    /// Marks the pending promise `promise_id` as aborted.
    ///
    /// Equivalent to calling [`OpInvocation::abort_pending`](crate::OpInvocation::abort_pending)
    /// from inside an op: the next [`poll_event_loop`](Self::poll_event_loop)
    /// rejects the promise with an `AbortError` and drops it from the pending
    /// table; a completion arriving for the aborted id afterwards is ignored.
    /// Returns `true` when a pending, cancellable promise existed.
    ///
    /// # Errors
    ///
    /// Returns `false` (instead of erroring) when the pending table is
    /// currently borrowed, mirroring the tolerant settle path.
    #[must_use]
    pub fn abort_pending(&self, promise_id: u32) -> bool {
        self.assert_owner();
        self.pending
            .try_borrow()
            .ok()
            .is_some_and(|pending| pending.abort(promise_id))
    }

    /// Returns a clone of the completion sender used by async ops.
    ///
    /// The sender is `Send`; async ops normally obtain it through
    /// [`OpInvocation::completion_sender`](crate::OpInvocation::completion_sender)
    /// and move a clone to the thread that finishes the work.
    #[must_use]
    pub fn completion_sender(&self) -> CompletionSender {
        self.assert_owner();
        self.completion_tx.clone()
    }

    /// Number of pending promises belonging to async ops.
    #[must_use]
    pub fn pending_promise_count(&self) -> usize {
        self.assert_owner();
        self.pending.try_borrow().map_or(0, |pending| pending.len())
    }

    /// Drains queued completion messages and settles their promises.
    fn drain_completions(&mut self) -> usize {
        let mut settled = 0;
        loop {
            let completion = match self.pending_completions.pop_front() {
                Some(completion) => completion,
                None => match self.completion_rx.try_recv() {
                    Some(completion) => completion,
                    None => break,
                },
            };
            if let Some(queued_at) = completion.queued_at {
                let waited = queued_at.elapsed();
                self.record_metric(|metrics| metrics.queue_wait += waited);
            }
            if self.settle_completion(completion) {
                settled += 1;
            }
        }
        settled
    }

    /// Removes aborted pending promises and rejects each with an `AbortError`.
    ///
    /// Aborted entries are reaped before completion messages are drained, so
    /// an abort observed before the next poll wins over a late completion.
    fn reap_aborted(&mut self) -> usize {
        let roots = match self.pending.try_borrow_mut() {
            Ok(mut pending) => pending.take_aborted(),
            Err(_) => return 0,
        };
        let aborted = roots.len();
        for (_id, root) in roots {
            let engine = self.vm.vm();
            let promise = root.cell();
            promise.reject(
                engine,
                self.abort_error_value(engine, ABORT_DEFAULT_MESSAGE),
            );
            drop(root);
        }
        aborted
    }

    /// Settles one promise on the owning thread.
    ///
    /// The root is removed from the table before settling so user code run by
    /// `Promise::resolve` (a thenable's `then`) cannot reenter the table; the
    /// root stays alive on this stack frame until settling finishes.
    fn settle_completion(&mut self, completion: OpCompletion) -> bool {
        let OpCompletion {
            promise_id, result, ..
        } = completion;
        let root = match self.pending.try_borrow_mut() {
            Ok(mut pending) => pending.take(promise_id),
            Err(_) => None,
        };
        let Some(root) = root else {
            return false;
        };
        let engine = self.vm.vm();
        let promise = root.cell();
        let marshal_start = Instant::now();
        match result {
            Ok(value) => match completion_value_to_value(engine, self.realm.cell(), value) {
                Ok(value) => {
                    self.record_op_marshal(marshal_start.elapsed());
                    promise.resolve(engine, value);
                }
                Err(throw) => {
                    self.record_op_marshal(marshal_start.elapsed());
                    promise.reject(engine, throw.value());
                }
            },
            Err(error) => {
                let reason = self.completion_error_to_value(engine, error);
                self.record_op_marshal(marshal_start.elapsed());
                promise.reject(engine, reason);
            }
        }
        drop(root);
        true
    }

    fn completion_error_to_value(&self, engine: &Vm, error: CompletionError) -> Value {
        let realm = self.realm.cell();
        match error {
            CompletionError::Type(message) => {
                let error =
                    ErrorKind::TypeError.create(engine, realm, Utf16String::from_utf8(&message));
                Value::from_object(error)
            }
            CompletionError::Range(message) => {
                let error =
                    ErrorKind::RangeError.create(engine, realm, Utf16String::from_utf8(&message));
                Value::from_object(error)
            }
            CompletionError::Message(message) => {
                let error =
                    ErrorKind::Error.create(engine, realm, Utf16String::from_utf8(&message));
                Value::from_object(error)
            }
            CompletionError::Abort(message) => self.abort_error_value(engine, &message),
            CompletionError::PermissionDenied(denied) => {
                crate::ops::permission_denied_value(engine, realm, &denied)
            }
        }
    }

    /// Creates an `Error` instance whose `name` is `AbortError`.
    ///
    /// LibJS has no dedicated AbortError kind, so the host overrides the
    /// inherited `name` on the instance (the standard pattern for DOM
    /// exception names). An empty `message` keeps the engine default message
    /// behaviour.
    fn abort_error_value(&self, engine: &Vm, message: &str) -> Value {
        let realm = self.realm.cell();
        let error = ErrorKind::Error.create(engine, realm, Utf16String::from_utf8(message));
        error.upcast::<Object>().define_direct_property(
            engine,
            &PropertyKey::from_utf8("name"),
            Value::from_string(PrimitiveString::create(
                engine,
                Utf16String::from_utf8("AbortError"),
            )),
            host_property_attributes(),
        );
        Value::from_object(error)
    }

    /// Formats a JavaScript value as a UTF-8 string.
    ///
    /// # Errors
    ///
    /// Fails with [`SinterError::Exception`] when `ToString` throws (for
    /// example an object with a throwing `toString`).
    pub fn value_to_string(&self, value: Value) -> Result<String, SinterError> {
        self.assert_owner();
        let engine = self.vm.vm();
        let utf16 = value
            .to_utf16_string(engine)
            .map_err(|throw| SinterError::exception(engine, throw.value()))?;
        Ok(Utf16View::of_string(&utf16).to_utf8())
    }

    /// Runs `f` with exclusive access to the resource table.
    ///
    /// # Errors
    ///
    /// Fails with [`SinterError::OpStateBorrowed`] when called reentrantly from
    /// inside an active op dispatch.
    pub fn with_op_state<R>(&self, f: impl FnOnce(&mut OpState) -> R) -> Result<R, SinterError> {
        self.assert_owner();
        let mut state = self
            .op_state
            .try_borrow_mut()
            .map_err(|_| SinterError::OpStateBorrowed)?;
        Ok(f(&mut state))
    }

    /// Removes a resource of type `T` from the table (`close(rid)`).
    ///
    /// # Errors
    ///
    /// Fails with [`SinterError::OpStateBorrowed`] when the table is borrowed.
    pub fn take_resource<T: 'static>(&self, rid: u32) -> Result<Option<T>, SinterError> {
        self.assert_owner();
        self.with_op_state(|state| state.take::<T>(rid))
    }

    /// Number of resources currently open.
    ///
    /// # Errors
    ///
    /// Fails with [`SinterError::OpStateBorrowed`] when the table is borrowed.
    pub fn resource_count(&self) -> Result<usize, SinterError> {
        self.assert_owner();
        self.with_op_state(|state| state.len())
    }

    /// Snapshot of the task-level timing counters (`RuntimeMetrics`).
    ///
    /// Counters accumulate on the owning thread until
    /// [`Self::take_metrics`] resets them; they hold no GC handles.
    #[must_use]
    pub fn metrics(&self) -> RuntimeMetrics {
        self.assert_owner();
        *self.metrics.borrow()
    }

    /// Returns the accumulated task-level timing counters and resets them to
    /// zero.
    pub fn take_metrics(&mut self) -> RuntimeMetrics {
        self.assert_owner();
        std::mem::take(&mut *self.metrics.borrow_mut())
    }

    /// Adds `duration` to one counter without panicking on reentrant access.
    fn record_metric(&self, update: impl FnOnce(&mut RuntimeMetrics)) {
        if let Ok(mut metrics) = self.metrics.try_borrow_mut() {
            update(&mut metrics);
        }
    }

    /// Starts a JavaScript or microtask span whose final duration excludes
    /// any `op_marshal` recorded while it was running.
    pub(crate) fn begin_metric_span(&self) -> MetricSpan {
        let op_marshal_before = self
            .metrics
            .try_borrow()
            .map_or(Duration::ZERO, |metrics| metrics.op_marshal);
        MetricSpan::new(op_marshal_before)
    }

    fn span_duration_excluding_marshal(&self, span: &MetricSpan) -> Duration {
        let elapsed = span.elapsed();
        let marshal = self.metrics.try_borrow().map_or(Duration::ZERO, |metrics| {
            metrics.op_marshal.saturating_sub(span.op_marshal_before())
        });
        elapsed.saturating_sub(marshal)
    }

    /// Finishes a span and records it as JavaScript evaluation time.
    pub(crate) fn end_js_eval(&self, span: MetricSpan) {
        let duration = self.span_duration_excluding_marshal(&span);
        self.record_metric(|metrics| metrics.js_eval += duration);
    }

    /// Finishes a span and records it as microtask-drain time.
    fn end_microtask_drain(&self, span: MetricSpan) {
        let duration = self.span_duration_excluding_marshal(&span);
        self.record_metric(|metrics| metrics.microtask_drain += duration);
    }

    /// Records `duration` as op-boundary marshalling time.
    fn record_op_marshal(&self, duration: Duration) {
        self.record_metric(|metrics| metrics.op_marshal += duration);
    }

    /// Registered ops.
    #[must_use]
    pub fn ops(&self) -> &OpRegistry {
        self.assert_owner();
        &self.ops
    }

    /// Names of registered extensions in registration order.
    #[must_use]
    pub fn extension_names(&self) -> &[&'static str] {
        self.assert_owner();
        &self.extension_names
    }

    /// JIT mode the process is running with.
    #[must_use]
    pub fn jit_mode(&self) -> JitMode {
        self.assert_owner();
        jit::active_mode()
    }

    /// Host event loop state (timers, unsupported-op counters).
    #[must_use]
    pub fn event_loop(&self) -> &EventLoop {
        self.assert_owner();
        &self.event_loop
    }

    /// The realm cell, for crate-internal engine helpers (module execution).
    pub(crate) fn realm_cell(&self) -> Gc<Realm> {
        self.assert_owner();
        self.realm.cell()
    }

    /// Borrows the underlying engine VM as a low-level escape hatch.
    ///
    /// # Safety contract (documentation only)
    ///
    /// The caller must not create GC roots or store handles that outlive this
    /// runtime, and must not re-enter the host's op state while it is borrowed.
    /// Prefer `eval_script` and extensions; this accessor is for tests and for
    /// functionality that genuinely needs the raw engine.
    #[must_use]
    pub fn engine_vm(&self) -> &Vm {
        self.assert_owner();
        self.vm.vm()
    }

    /// Thread that created and owns this runtime.
    #[must_use]
    pub fn owner_thread(&self) -> ThreadId {
        self.assert_owner();
        self.owner
    }

    /// Panics when called from a thread other than the owning one.
    fn assert_owner(&self) {
        assert_eq!(
            thread::current().id(),
            self.owner,
            "RuntimeCore used from a thread other than its owner"
        );
    }
}

/// Caps a progress wait at the next timer deadline (if any), deterministically
/// given `now`. Split out so zero-timeout and deadline-capping behaviour is
/// unit-testable without sleeping.
fn bounded_wait(timeout: Duration, next_deadline: Option<Instant>, now: Instant) -> Duration {
    match next_deadline {
        Some(deadline) => timeout.min(deadline.saturating_duration_since(now)),
        None => timeout,
    }
}

/// Converts a plain completion value into a JavaScript value on the owning
/// thread.
///
/// `Bytes` allocates a `Uint8Array` copy in `realm`; allocation failures are
/// reported as a throw (which the caller turns into a promise rejection)
/// instead of panicking.
fn completion_value_to_value(
    engine: &Vm,
    realm: Gc<Realm>,
    value: CompletionValue,
) -> ThrowCompletionOr<Value> {
    Ok(match value {
        CompletionValue::Undefined => Value::UNDEFINED,
        CompletionValue::Null => Value::NULL,
        CompletionValue::Bool(true) => Value::TRUE,
        CompletionValue::Bool(false) => Value::FALSE,
        CompletionValue::Int(value) => Value::from_i32(value),
        CompletionValue::Float(value) => Value::from_f64(value),
        CompletionValue::String(value) => crate::ops::js_string_value(engine, &value),
        CompletionValue::Bytes(bytes) => {
            let view = Uint8Array::create(engine, realm, bytes.len())?;
            view.viewed_array_buffer().overwrite(0, &bytes);
            Value::from_object(view.upcast::<Object>())
        }
    })
}

impl std::fmt::Debug for RuntimeCore {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RuntimeCore")
            .field("extensions", &self.extension_names)
            .field("ops", &self.ops.len())
            .field("jit_mode", &self.jit_mode())
            .finish_non_exhaustive()
    }
}

impl Drop for RuntimeCore {
    fn drop(&mut self) {
        self.assert_owner();
        // Realm initialization left the host execution context on the VM's
        // stack; remove it before the context is freed in the field drops.
        let _ = self.vm.vm().pop_execution_context();
    }
}

#[cfg(test)]
mod tests {
    use super::bounded_wait;
    use std::time::{Duration, Instant};

    #[test]
    fn bounded_wait_caps_at_deadline_and_zero_timeout_stays_zero() {
        let now = Instant::now();
        assert_eq!(
            bounded_wait(Duration::ZERO, Some(now + Duration::from_secs(5)), now),
            Duration::ZERO
        );
        assert_eq!(bounded_wait(Duration::ZERO, None, now), Duration::ZERO);
        assert_eq!(
            bounded_wait(Duration::from_secs(10), None, now),
            Duration::from_secs(10)
        );
        assert_eq!(
            bounded_wait(
                Duration::from_secs(10),
                Some(now + Duration::from_millis(250)),
                now
            ),
            Duration::from_millis(250)
        );
        assert_eq!(
            bounded_wait(
                Duration::from_millis(50),
                Some(now + Duration::from_secs(5)),
                now
            ),
            Duration::from_millis(50)
        );
        assert_eq!(
            bounded_wait(
                Duration::from_secs(1),
                Some(now - Duration::from_millis(1)),
                now
            ),
            Duration::ZERO,
            "a deadline already in the past never produces a wait"
        );
    }
}
