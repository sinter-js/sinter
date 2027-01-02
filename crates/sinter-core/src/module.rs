//! ESM module execution over the engine's `SourceTextModule` machinery.
//!
//! # Model
//!
//! `sinter-core` deliberately does not depend on `sinter-ts`: the transpile
//! pipeline owns resolution/caching policy, and this module only executes a
//! host-supplied [`HostModuleGraph`] — plain Rust data with no engine or
//! dependency-policy types. Callers (the CLI, or tests via
//! `sinter-ts::Loader`) map a compiled graph into [`HostModule`]s:
//!
//! * `filename` is the diagnostic name of the module (unique in the graph);
//! * `code` is erased JavaScript with ESM `import`/`export` statements kept
//!   (never CJS);
//! * `dependencies` lists every import specifier in source order;
//! * `edges` holds the node indices of file dependencies and
//!   `builtin_dependencies` the allow-listed `node:*` specifiers, both in
//!   source order. Classification walks `dependencies` and consumes the next
//!   entry of whichever list matches: a specifier equal to the next
//!   `builtin_dependencies` entry is a builtin, otherwise it consumes the
//!   next edge.
//!
//! Deduplication identity is the **node index** (which the pipeline derives
//! from the canonical file path, so `./a` and `./a.ts` are one node): one
//! `SourceTextModule` record is created per node and the host load hook always
//! returns that same record, so the engine links and evaluates it once.
//!
//! # Execution
//!
//! 1. Every node is parsed into a `SourceTextModule` rooted for the duration
//!    of the call.
//! 2. Builtin specifiers become `SyntheticModule`s whose exports are the
//!    enumerable own properties of the namespace returned by the builtin
//!    resolver (`BuiltinModules::JsFunction`, typically
//!    `"nodeLite.importModule"`).
//! 3. The engine's `HostLoadImportedModule` hook (a plain `fn` pointer with
//!    no data argument) looks the current graph up in a thread-local table
//!    installed only for the duration of the load; one VM lives on one
//!    thread, and the guard restores the previous table on drop.
//! 4. `load_requested_modules` → `link` → `evaluate`, polling
//!    `poll_event_loop` while the evaluation promise is pending so top-level
//!    `await` over async ops/timers completes. Between polls the thread blocks
//!    in [`RuntimeCore::wait_for_progress`] until a completion arrives or a
//!    timer is due instead of spinning. A rejected load/link/evaluate is
//!    reported as [`SinterError::Module`] carrying the entry filename; parse
//!    failures are [`SinterError::Parse`] with the failing module's filename;
//!    exceeding the caller's optional timeout (or the host context setter's
//!    deadline) is [`SinterError::Timeout`]. The runtime stays usable
//!    afterwards.
//!
//! Each call creates fresh module records and evaluates the graph once; the
//! `HostModuleGraph` itself is plain data and can be shared across worker
//! threads, but each worker needs its own runtime and therefore its own
//! `SourceTextModule` records (GC belongs to the VM).
//!
//! # CJS `require`
//!
//! CJS module execution is out of scope (ESM-only). Evaluating a module graph
//! installs a `globalThis.require` stub that throws
//! `Error("require() is not supported in this build; ESM only (specifier: <arg>)")`,
//! so a leftover `require('x')` call fails with that explicit error instead of
//! `ReferenceError: require is not defined`. The stub stays installed for the
//! lifetime of the runtime, so `typeof require` is `'function'` in later
//! `eval_script` calls on the same runtime (locked by tests). It is installed
//! with `define_direct_property`, so an existing host-defined
//! `globalThis.require` is intentionally replaced. `require` edges
//! in a `HostModule`'s dependency lists are represented as normal graph nodes
//! by the pipeline, but the engine only loads what `import` statements request,
//! so a module reachable only through `require` is parsed and never evaluated.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::time::{Duration, Instant};

use sinter_libjs::ak::{Utf16FlyString, Utf16String};
use sinter_libjs::api::{
    Attribute, CellRoot, ErrorKind, ForeignCellSlot, Gc, ImportedModulePayload,
    ImportedModuleReferrer, MarkedVec, Module, ModuleRequest, NativeFunction, Promise,
    PromiseCapability, PromiseState, PropertyAttributes, PropertyKey, PropertyKind, SourceCode,
    SourceTextModule, SyntheticModule, Throw, ThrowCompletionOr, Trace, Utf16View, Value, Visitor,
    Vm, call, finish_loading_imported_module,
};

use crate::error::{SinterError, format_exception};
use crate::runtime::RuntimeCore;

/// One module of a host-supplied module graph.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostModule {
    /// Diagnostic filename, unique within the graph.
    pub filename: String,
    /// Erased JavaScript module source (ESM statements kept).
    pub code: String,
    /// Every import specifier in source order (file and builtin together).
    pub dependencies: Vec<String>,
    /// Node indices of file dependencies, in source order.
    pub edges: Vec<usize>,
    /// Allow-listed `node:*` builtin specifiers, in source order.
    pub builtin_dependencies: Vec<String>,
}

impl HostModule {
    /// Creates a module with no dependencies.
    #[must_use]
    pub fn new(filename: impl Into<String>, code: impl Into<String>) -> Self {
        Self {
            filename: filename.into(),
            code: code.into(),
            dependencies: Vec::new(),
            edges: Vec::new(),
            builtin_dependencies: Vec::new(),
        }
    }
}

/// A host-supplied module graph ready for [`RuntimeCore::eval_module_graph`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HostModuleGraph {
    /// Index of the entry module in [`HostModuleGraph::modules`].
    pub entry: usize,
    /// Nodes in discovery order; `modules[entry]` is the entry module.
    pub modules: Vec<HostModule>,
}

/// Where [`RuntimeCore::eval_module_graph`] gets JavaScript namespaces for
/// builtin (`node:*`) dependencies.
#[derive(Clone, Copy, Debug, Default)]
pub enum BuiltinModules<'a> {
    /// No builtin modules are available: any builtin dependency fails at load
    /// time with a clear error.
    #[default]
    Unavailable,
    /// A JavaScript expression evaluated in the runtime's realm that yields a
    /// function `(specifier: string) => namespaceObject` — for example
    /// `"nodeLite.importModule"` after `sinter-node-lite` registered its
    /// bootstrap. Core calls it once per distinct builtin specifier before
    /// linking; the function's enumerable own properties become the synthetic
    /// module's exports.
    JsFunction(&'a str),
}

/// How one dependency specifier of a module resolves.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Dependency {
    /// File dependency: index into [`HostModuleGraph::modules`].
    File(usize),
    /// Allow-listed builtin specifier.
    Builtin(String),
}

/// Thread-local table consulted by the engine's `HostLoadImportedModule` hook.
struct LoadTable {
    indices: HashMap<String, usize>,
    files: Vec<CellRoot<SourceTextModule>>,
    builtins: HashMap<String, CellRoot<SyntheticModule>>,
    /// Per node: specifier → target.
    resolutions: Vec<HashMap<String, Dependency>>,
}

thread_local! {
    static LOAD_TABLE: RefCell<Option<Box<LoadTable>>> = const { RefCell::new(None) };
}

/// Installs `table` for the current thread and restores the previous one on drop.
struct TableGuard {
    previous: Option<Box<LoadTable>>,
}

impl TableGuard {
    fn install(table: LoadTable) -> Self {
        let previous = LOAD_TABLE.with(|cell| cell.borrow_mut().replace(Box::new(table)));
        Self { previous }
    }
}

impl Drop for TableGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        let _ = LOAD_TABLE.try_with(|cell| {
            // `try_borrow_mut` so unwinding through a panic while the table is
            // borrowed cannot double-panic; the stale table is simply left
            // for the next install to replace.
            if let Ok(mut slot) = cell.try_borrow_mut() {
                *slot = previous;
            }
        });
    }
}

/// Engine `HostLoadImportedModule` hook: resolves the current request from the
/// thread-local table and completes it synchronously through
/// `finish_loading_imported_module` (which may recursively re-enter this hook).
fn host_load(
    vm: &Vm,
    referrer: ImportedModuleReferrer,
    request: &ModuleRequest,
    _host_defined: Option<NonNull<c_void>>,
    payload: ImportedModulePayload,
) {
    let specifier = {
        let utf16 = Utf16String::from(&request.module_specifier);
        Utf16View::of_string(&utf16).to_utf8()
    };

    // Resolve and release the table borrow before calling back into the engine
    // (finish_loading_imported_module can recursively trigger this hook).
    let outcome: Result<Gc<Module>, String> = LOAD_TABLE.with(|cell| {
        let borrow = cell.borrow();
        let Some(table) = borrow.as_ref() else {
            return Err("module loading hook called with no module load in progress".to_owned());
        };
        match referrer {
            ImportedModuleReferrer::CyclicModule(cyclic) => {
                let importer = cyclic.filename();
                let Some(&index) = table.indices.get(importer) else {
                    return Err(format!(
                        "module '{importer}' is not part of the active module graph"
                    ));
                };
                let Some(dependency) = table.resolutions[index].get(&specifier) else {
                    return Err(format!(
                        "cannot resolve module specifier '{specifier}' imported from '{importer}'"
                    ));
                };
                match dependency {
                    Dependency::File(target) => Ok(table.files[*target].cell().as_gc()),
                    Dependency::Builtin(builtin) => match table.builtins.get(builtin) {
                        Some(record) => Ok(record.cell().as_gc()),
                        None => Err(format!(
                            "builtin module '{builtin}' imported from '{importer}' is not available \
                             (no builtin module resolver configured)"
                        )),
                    },
                }
            }
            ImportedModuleReferrer::Script(_) | ImportedModuleReferrer::Realm(_) => Err(
                "module loading only supports cyclic-module referrers (dynamic import is not supported)"
                    .to_owned(),
            ),
        }
    });

    match outcome {
        Ok(module) => finish_loading_imported_module(vm, referrer, request, payload, Ok(module)),
        Err(message) => {
            let realm = match referrer {
                ImportedModuleReferrer::CyclicModule(cyclic) => cyclic.realm(),
                ImportedModuleReferrer::Script(script) => script.realm(),
                ImportedModuleReferrer::Realm(realm) => realm,
            };
            let error = ErrorKind::Error.create(vm, realm, Utf16String::from_utf8(&message));
            finish_loading_imported_module(
                vm,
                referrer,
                request,
                payload,
                Err(Throw::new(Value::from_object(error))),
            );
        }
    }
}

/// Captures for a builtin synthetic module: export name → namespace property
/// value, kept alive by the module's `Trace` implementation.
struct SyntheticExports {
    entries: Vec<(Utf16FlyString, Value)>,
}

// SAFETY: the only GC cells are the values in `entries`; the names are plain
// Rust strings. Each value is visited.
unsafe impl Trace for SyntheticExports {
    fn trace<'c>(&'c self, visitor: &mut Visitor<'c>) {
        for (_, value) in &self.entries {
            value.trace(visitor);
        }
    }
}

/// Zero-sized evaluation steps: copy the captured namespace values into the
/// synthetic module's exports. State lives exclusively in `captures`, as
/// `SyntheticModule::create` requires.
fn set_synthetic_exports(
    vm: &Vm,
    module: &SyntheticModule,
    captures: &SyntheticExports,
) -> ThrowCompletionOr<()> {
    for (name, value) in &captures.entries {
        module.set_synthetic_module_export(vm, name, *value)?;
    }
    Ok(())
}

/// Capture for the `require` stub native function (zero-sized; no state).
struct RequireStub;

// SAFETY: `RequireStub` holds no GC cells.
unsafe impl Trace for RequireStub {
    fn trace<'c>(&'c self, _visitor: &mut Visitor<'c>) {}
}

/// Body of `globalThis.require`: explicitly rejects CJS `require` in ESM-only
/// builds with the specifier in the message.
fn require_stub(vm: &Vm, _: &RequireStub) -> ThrowCompletionOr<Value> {
    let argument = vm.argument(0);
    let specifier = match argument.to_utf16_string(vm) {
        Ok(utf16) => Utf16View::of_string(&utf16).to_utf8(),
        Err(_) => "<unprintable>".to_owned(),
    };
    vm.throw_completion_with_message(
        ErrorKind::Error,
        format!("require() is not supported in this build; ESM only (specifier: {specifier})"),
    )
}

/// Host property attributes: writable and configurable, not enumerable.
const fn host_property_attributes() -> PropertyAttributes {
    PropertyAttributes::new(Attribute::WRITABLE | Attribute::CONFIGURABLE)
}

impl RuntimeCore {
    /// Evaluates a host-supplied ES module graph in this runtime.
    ///
    /// Returns the entry module's namespace object. Loading, linking and
    /// evaluation run on the owning thread; the evaluation promise is advanced
    /// with [`poll_event_loop`](Self::poll_event_loop) until it settles, so
    /// top-level `await` over async ops/timers works. While waiting for an
    /// async completion or timer the thread blocks in
    /// [`wait_for_progress`](Self::wait_for_progress) rather than spinning.
    /// Microtasks are drained before returning.
    ///
    /// Evaluating a graph installs the ESM-only `require` stub on the global
    /// object (see the module documentation); it stays installed afterwards.
    ///
    /// Each call parses the graph into fresh engine module records and
    /// evaluates them once: records are tied to this runtime's VM and garbage
    /// collector. The [`HostModuleGraph`] itself is plain data and may be
    /// shared across threads, but every worker thread owns its own runtime and
    /// therefore its own records.
    ///
    /// # Errors
    ///
    /// * [`SinterError::InvalidModuleGraph`] when the graph is malformed
    ///   (empty, out-of-range indices, duplicate filenames, dependency lists
    ///   that do not classify into edges + builtins);
    /// * [`SinterError::Parse`] with the failing module's filename when a
    ///   module has a syntax error;
    /// * [`SinterError::Module`] when loading (unresolvable specifier,
    ///   unavailable builtin), linking, or evaluating (thrown value or
    ///   rejected top-level await) fails;
    /// * [`SinterError::Timeout`] when `timeout` expires while the evaluation
    ///   promise is still pending.
    ///
    /// On error the host execution context and hook are restored and the
    /// runtime remains usable for `eval_script` and another graph evaluation.
    pub fn eval_module_graph(
        &mut self,
        graph: &HostModuleGraph,
        builtins: BuiltinModules<'_>,
    ) -> Result<Value, SinterError> {
        self.eval_module_graph_with_timeout(graph, builtins, None)
    }

    /// [`Self::eval_module_graph`] with an optional wall-clock timeout for the
    /// evaluation wait (top-level `await`, timers, async ops). When the limit
    /// expires the call fails with [`SinterError::Timeout`]; the runtime stays
    /// usable.
    ///
    /// # Timeout semantics (not cancellation)
    ///
    /// Timeout only stops the host's wait for the evaluation promise. It does
    /// **not** abort or cancel an already-dispatched top-level `await`
    /// continuation: if an async op's promise settles later and the caller
    /// drives `poll_event_loop` on this same `RuntimeCore`, the module's code
    /// after `await` still resumes and its side effects still run on the
    /// owning thread. Library callers that reuse a runtime after
    /// [`SinterError::Timeout`] and require post-timeout isolation must drop
    /// and rebuild the runtime instead (the `sinter run` CLI exits the
    /// process). Locked by
    /// `tests/modules.rs::timeout_with_unsettled_async_op_recovers_and_late_completion_settles_it`.
    ///
    /// # Errors
    ///
    /// Same as [`Self::eval_module_graph`], plus [`SinterError::Timeout`].
    pub fn eval_module_graph_with_timeout(
        &mut self,
        graph: &HostModuleGraph,
        builtins: BuiltinModules<'_>,
        timeout: Option<Duration>,
    ) -> Result<Value, SinterError> {
        let deadline = timeout.and_then(|limit| Instant::now().checked_add(limit));
        let ValidatedGraph {
            indices,
            resolutions,
        } = validate_graph(graph)?;

        let parse_span = self.begin_metric_span();
        let parsed = parse_modules(self, graph);
        self.end_js_eval(parse_span);
        let files = parsed?;

        let builtin_map = build_builtin_modules(self, graph, builtins)?;
        install_require_stub(self);

        let previous_hook = self.engine_vm().host_load_imported_module();
        self.engine_vm().set_host_load_imported_module(host_load);
        // `catch_unwind` (instead of a guard borrowing `self`) restores the
        // hook even if evaluation panics; `TableGuard` already restores the
        // thread-local table during unwinding.
        let evaluated = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            evaluate_loaded(
                self,
                graph,
                indices,
                resolutions,
                files,
                builtin_map,
                deadline,
            )
        }));
        self.engine_vm()
            .set_host_load_imported_module(previous_hook);
        match evaluated {
            Ok(result) => result,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
}

/// Validation result: filename → node index and per-node specifier → target.
struct ValidatedGraph {
    indices: HashMap<String, usize>,
    resolutions: Vec<HashMap<String, Dependency>>,
}

/// Validates the graph and classifies each module's dependency list into a
/// specifier → target map.
fn validate_graph(graph: &HostModuleGraph) -> Result<ValidatedGraph, SinterError> {
    if graph.modules.is_empty() {
        return Err(invalid_graph("module graph has no modules"));
    }
    if graph.entry >= graph.modules.len() {
        return Err(invalid_graph(format!(
            "entry index {} is out of range ({} modules)",
            graph.entry,
            graph.modules.len()
        )));
    }

    let mut indices = HashMap::with_capacity(graph.modules.len());
    for (index, module) in graph.modules.iter().enumerate() {
        if module.filename.is_empty() {
            return Err(invalid_graph(format!(
                "module {index} has an empty filename"
            )));
        }
        if indices.insert(module.filename.clone(), index).is_some() {
            return Err(invalid_graph(format!(
                "duplicate module filename '{}'",
                module.filename
            )));
        }
    }

    let mut resolutions = Vec::with_capacity(graph.modules.len());
    for module in &graph.modules {
        let mut map = HashMap::new();
        let mut builtin_position = 0usize;
        let mut edge_position = 0usize;
        for specifier in &module.dependencies {
            if builtin_position < module.builtin_dependencies.len()
                && *specifier == module.builtin_dependencies[builtin_position]
            {
                insert_resolution(
                    &mut map,
                    specifier,
                    Dependency::Builtin(specifier.clone()),
                    &module.filename,
                )?;
                builtin_position += 1;
            } else if edge_position < module.edges.len() {
                let target = module.edges[edge_position];
                if target >= graph.modules.len() {
                    return Err(invalid_graph(format!(
                        "module '{}' has an edge to out-of-range node {target}",
                        module.filename
                    )));
                }
                insert_resolution(
                    &mut map,
                    specifier,
                    Dependency::File(target),
                    &module.filename,
                )?;
                edge_position += 1;
            } else {
                return Err(invalid_graph(format!(
                    "module '{}' dependency '{specifier}' has no matching edge or builtin entry",
                    module.filename
                )));
            }
        }
        if builtin_position != module.builtin_dependencies.len()
            || edge_position != module.edges.len()
        {
            return Err(invalid_graph(format!(
                "module '{}' lists {} dependencies but {} edges and {} builtin dependencies",
                module.filename,
                module.dependencies.len(),
                module.edges.len(),
                module.builtin_dependencies.len()
            )));
        }
        resolutions.push(map);
    }
    Ok(ValidatedGraph {
        indices,
        resolutions,
    })
}

fn insert_resolution(
    map: &mut HashMap<String, Dependency>,
    specifier: &str,
    target: Dependency,
    filename: &str,
) -> Result<(), SinterError> {
    if let Some(existing) = map.get(specifier) {
        if *existing != target {
            return Err(invalid_graph(format!(
                "module '{filename}' resolves specifier '{specifier}' to two different targets"
            )));
        }
        return Ok(());
    }
    map.insert(specifier.to_owned(), target);
    Ok(())
}

fn invalid_graph(message: impl Into<String>) -> SinterError {
    SinterError::InvalidModuleGraph {
        message: message.into(),
    }
}

fn module_error(filename: &str, phase: &'static str, message: String) -> SinterError {
    SinterError::Module {
        filename: filename.to_owned(),
        phase,
        message,
    }
}

/// Parses every node into a rooted `SourceTextModule`.
fn parse_modules(
    core: &RuntimeCore,
    graph: &HostModuleGraph,
) -> Result<Vec<CellRoot<SourceTextModule>>, SinterError> {
    let vm = core.engine_vm();
    let realm = core.realm_cell();
    let mut records = Vec::with_capacity(graph.modules.len());
    for module in &graph.modules {
        let source = SourceCode::create(
            Utf16String::from_utf8(&module.filename),
            Utf16String::from_utf8(&module.code),
        );
        let record =
            SourceTextModule::parse(vm, source, realm, &module.filename).map_err(|errors| {
                let message = errors
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("; ");
                SinterError::Parse {
                    filename: module.filename.clone(),
                    message,
                }
            })?;
        records.push(CellRoot::new(record));
    }
    Ok(records)
}

/// Builds one rooted `SyntheticModule` per distinct builtin specifier used by
/// the graph, when a builtin resolver is configured.
fn build_builtin_modules(
    core: &mut RuntimeCore,
    graph: &HostModuleGraph,
    builtins: BuiltinModules<'_>,
) -> Result<HashMap<String, CellRoot<SyntheticModule>>, SinterError> {
    let mut map = HashMap::new();
    let specifiers = collect_builtins(graph);
    if specifiers.is_empty() {
        return Ok(map);
    }
    let BuiltinModules::JsFunction(expression) = builtins else {
        // Leave the map empty: the load hook reports each builtin dependency
        // as unavailable, rejecting the load promise with a clear message.
        return Ok(map);
    };

    let function_value = core
        .eval_script("<builtin-module-resolver>", expression)
        .map_err(|error| {
            module_error(
                "<builtins>",
                "load",
                format!("failed to evaluate builtin module resolver `{expression}`: {error}"),
            )
        })?;
    if !function_value.is_function() {
        return Err(module_error(
            "<builtins>",
            "load",
            format!("builtin module resolver `{expression}` is not a function"),
        ));
    }
    let function = CellRoot::new(function_value.as_object());

    for specifier in specifiers {
        // Everything that holds GC handles for this builtin stays rooted until
        // `SyntheticModule::create` has moved the captured values into the
        // engine-owned synthetic module: the namespace result via `CellRoot`,
        // each export value via `MarkedVec`.
        let synthetic = {
            let vm = core.engine_vm();
            let realm = core.realm_cell();
            let argument = crate::ops::js_string_value(vm, &specifier);
            let result = call(
                vm,
                Value::from_object(function.cell()),
                Value::UNDEFINED,
                &[argument],
            )
            .map_err(|throw| {
                module_error(
                    "<builtins>",
                    "load",
                    format!(
                        "builtin module resolver failed for '{specifier}': {}",
                        format_exception(vm, throw.value())
                    ),
                )
            })?;
            if !result.is_object() {
                return Err(module_error(
                    "<builtins>",
                    "load",
                    format!("builtin module resolver returned a non-object for '{specifier}'"),
                ));
            }
            let namespace = CellRoot::new(result.as_object());
            let keys = namespace
                .cell()
                .enumerable_own_property_names(vm, PropertyKind::Key)
                .map_err(|throw| {
                    module_error(
                        "<builtins>",
                        "load",
                        format!(
                            "enumerating builtin module '{specifier}' failed: {}",
                            format_exception(vm, throw.value())
                        ),
                    )
                })?;
            let key_list = keys.to_vec();
            let mut names = Vec::with_capacity(key_list.len());
            let values = MarkedVec::with_capacity(vm, key_list.len());
            for key in key_list {
                let key_utf16 = key.to_utf16_string(vm).map_err(|throw| {
                    module_error(
                        "<builtins>",
                        "load",
                        format!(
                            "reading an export name of builtin module '{specifier}' failed: {}",
                            format_exception(vm, throw.value())
                        ),
                    )
                })?;
                let key_name = Utf16View::of_string(&key_utf16).to_utf8();
                let property_key = PropertyKey::from_utf16_string(&key_utf16);
                let value = namespace
                    .cell()
                    .get(vm, &property_key)
                    .map_err(|throw| {
                        module_error(
                            "<builtins>",
                            "load",
                            format!(
                                "reading export '{key_name}' of builtin module '{specifier}' failed: {}",
                                format_exception(vm, throw.value())
                            ),
                        )
                    })?;
                names.push(Utf16FlyString::from_utf8(&key_name));
                values.push(value);
            }
            let mut entries = Vec::with_capacity(names.len());
            for (index, name) in names.iter().enumerate() {
                let value = values.get(index).ok_or_else(|| {
                    module_error(
                        "<builtins>",
                        "load",
                        format!("lost export value {index} of builtin module '{specifier}'"),
                    )
                })?;
                entries.push((name.clone(), value));
            }
            SyntheticModule::create(
                vm,
                realm,
                names,
                SyntheticExports { entries },
                set_synthetic_exports,
                format!("<builtin:{specifier}>"),
            )
        };
        map.insert(specifier, CellRoot::new(synthetic));
    }
    Ok(map)
}

fn collect_builtins(graph: &HostModuleGraph) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut specifiers = Vec::new();
    for module in &graph.modules {
        for specifier in &module.builtin_dependencies {
            if seen.insert(specifier.clone()) {
                specifiers.push(specifier.clone());
            }
        }
    }
    specifiers
}

/// Installs the ESM-only `require` stub on `globalThis`.
fn install_require_stub(core: &RuntimeCore) {
    let vm = core.engine_vm();
    let realm = core.realm_cell();
    let name = Utf16FlyString::from_utf8("require");
    let function = NativeFunction::create_with_name(vm, realm, &name, RequireStub, require_stub);
    realm.global_object().define_direct_property(
        vm,
        &PropertyKey::from_utf8("require"),
        Value::from_object(function),
        host_property_attributes(),
    );
}

/// Loads, links and evaluates the graph with the thread-local table installed.
fn evaluate_loaded(
    core: &mut RuntimeCore,
    graph: &HostModuleGraph,
    indices: HashMap<String, usize>,
    resolutions: Vec<HashMap<String, Dependency>>,
    files: Vec<CellRoot<SourceTextModule>>,
    builtins: HashMap<String, CellRoot<SyntheticModule>>,
    deadline: Option<Instant>,
) -> Result<Value, SinterError> {
    let guard = TableGuard::install(LoadTable {
        indices,
        files,
        builtins,
        resolutions,
    });

    let entry_filename = graph.modules[graph.entry].filename.clone();
    let entry = LOAD_TABLE.with(|cell| {
        cell.borrow()
            .as_ref()
            .map(|table| table.files[graph.entry].cell())
            .expect("table installed")
    });

    // 1. Load requested modules (the hook completes every request synchronously).
    {
        let promise = {
            let vm = core.engine_vm();
            let span = core.begin_metric_span();
            let capability = entry.load_requested_modules(vm, ForeignCellSlot::empty());
            core.end_js_eval(span);
            CellRoot::new(promise_of(capability))
        };
        let vm = core.engine_vm();
        match promise.cell().state() {
            PromiseState::Fulfilled => {}
            PromiseState::Rejected => {
                let message = format_exception(vm, promise.cell().result());
                return Err(module_error(&entry_filename, "load", message));
            }
            PromiseState::Pending => {
                return Err(module_error(
                    &entry_filename,
                    "load",
                    "module loading did not complete synchronously".to_owned(),
                ));
            }
        }
    }

    // 2. Link.
    {
        let vm = core.engine_vm();
        let span = core.begin_metric_span();
        let result = entry.link(vm);
        core.end_js_eval(span);
        if let Err(throw) = result {
            let message = format_exception(vm, throw.value());
            return Err(module_error(&entry_filename, "link", message));
        }
    }

    // 3. Evaluate; poll until the top-level promise settles (handles TLA).
    // LibGC/LibCore keep repeating maintenance timers armed from runtime
    // creation (4 s / 5 s, reloading). They are not module work: only timers
    // above this baseline can ever resolve a module's top-level await. The
    // baseline is captured before evaluation so timers a module registers
    // during evaluation count as module work.
    let baseline_timers = core.event_loop().pending_timer_count();
    let capability = {
        let vm = core.engine_vm();
        let span = core.begin_metric_span();
        let result = entry.evaluate(vm);
        core.end_js_eval(span);
        match result {
            Ok(capability) => capability,
            Err(throw) => {
                let message = format_exception(vm, throw.value());
                return Err(module_error(&entry_filename, "evaluate", message));
            }
        }
    };
    let promise = CellRoot::new(promise_of(capability));
    loop {
        match promise.cell().state() {
            PromiseState::Fulfilled => break,
            PromiseState::Rejected => {
                let message = {
                    let vm = core.engine_vm();
                    format_exception(vm, promise.cell().result())
                };
                return Err(module_error(&entry_filename, "evaluate", message));
            }
            PromiseState::Pending => {
                if let Some(deadline) = deadline
                    && Instant::now() >= deadline
                {
                    return Err(SinterError::Timeout {
                        message: format!(
                            "module '{entry_filename}' evaluation did not settle before the configured timeout"
                        ),
                    });
                }
                let report = core.poll_event_loop();
                if promise.cell().state() == PromiseState::Pending {
                    let no_module_timers =
                        core.event_loop().pending_timer_count() <= baseline_timers;
                    let made_progress = report.promises_settled > 0
                        || report.promises_aborted > 0
                        || report.events_dispatched > 0
                        || report.timers_fired > 0
                        || report.woken
                        || core.pending_promise_count() > 0;
                    if no_module_timers && !made_progress {
                        let message = "module evaluation promise stayed pending with no pending async operations or timers (unresolved top-level await)".to_owned();
                        return Err(module_error(&entry_filename, "evaluate", message));
                    }
                    // Block until a completion arrives or the next timer is
                    // due; never spin the core while awaiting I/O.
                    let mut wait = Duration::from_millis(50);
                    if let Some(deadline) = deadline {
                        wait = wait.min(deadline.saturating_duration_since(Instant::now()));
                    }
                    if !wait.is_zero() {
                        core.wait_for_progress(wait);
                    }
                }
            }
        }
    }
    core.drain_microtasks();

    // 4. Return the entry namespace.
    let namespace = {
        let vm = core.engine_vm();
        entry.get_module_namespace(vm)
    };
    drop(guard);
    Ok(Value::from_object(namespace))
}

fn promise_of(capability: Gc<PromiseCapability>) -> Gc<Promise> {
    capability
        .promise()
        .downcast::<Promise>()
        .expect("a promise capability for %Promise% holds a Promise")
}
