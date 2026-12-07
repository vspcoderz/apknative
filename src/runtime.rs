//! The interpreter: executes Dalvik bytecode against a small object heap,
//! plus a handful of built-in shims for core library methods.

use crate::dex::*;
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};

const MAX_DEPTH: usize = 2000;
const NO_INDEX: u32 = 0xffff_ffff;

/// How many saved cursors sit at the front of a Composer's slot vector. They
/// are a run of Ints and slots hold references, so the two never collide.
fn stack_depth(stack: &[Value]) -> usize {
    stack.iter().take_while(|v| matches!(v, Value::Int(_))).count()
}

/// Instructions executed so far, across every call frame.
static STEPS: AtomicU64 = AtomicU64::new(0);

/// Set `APKNATIVE_MAX_STEPS` to bound execution.
///
/// Any app with a frame loop -- Compose's recomposer, anything animating --
/// never returns on its own, because there is no clock to advance it. That
/// makes the process unkillable by any means short of SIGKILL, which is a
/// bad way to end a run. The budget stops execution deterministically and says
/// so, which is also what makes a hung app debuggable rather than mysterious.
fn max_steps() -> u64 {
    static M: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *M.get_or_init(|| {
        std::env::var("APKNATIVE_MAX_STEPS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(50_000_000)
    })
}

/// Set `APKNATIVE_TRACE=1` to dump every executed instruction.
fn tracing() -> bool {
    use std::sync::OnceLock;
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| std::env::var_os("APKNATIVE_TRACE").is_some())
}

/// Length of an instruction in 16-bit code units, from the Dalvik format
/// table. Getting this wrong desynchronises the whole instruction stream, so
/// it lives in one table instead of being tracked by each opcode arm.
pub(crate) fn insn_width(op: u8) -> usize {
    match op {
        0x01 | 0x04 | 0x07 => 1,       // move*
        0x02 | 0x05 | 0x08 => 2,       // move*/from16
        0x03 | 0x06 | 0x09 => 3,       // move*/16
        0x0a..=0x12 => 1,              // move-result*, return*, const/4
        0x13 | 0x15 | 0x16 | 0x19 => 2, // const/16, const/high16, const-wide/16, high16
        0x14 | 0x17 => 3,              // const, const-wide/32
        0x18 => 5,                     // const-wide
        0x1a | 0x1c => 2,              // const-string, const-class
        0x1b => 3,                     // const-string/jumbo
        0x1d | 0x1e => 1,              // monitor-enter/exit
        0x1f => 2,                     // check-cast
        0x20 => 2,                     // instance-of (22c)
        0x26 => 3,                     // fill-array-data (31t)
        0x21 => 1,                     // array-length
        0x22 => 2,                     // new-instance
        0x23 => 2,                     // new-array (22c)
        0x24 | 0x25 => 3,              // filled-new-array[/range]
        0x27 | 0x28 => 1,              // throw, goto
        0x29 => 2,                     // goto/16
        0x2a..=0x2c => 3,              // goto/32, switch payloads
        0x2d..=0x31 => 2,              // cmp*
        0x32..=0x3d => 2,              // if-test, if-testz
        0x44..=0x51 => 2,              // aget/aput
        0x52..=0x5f => 2,              // iget/iput (22c)
        0x60..=0x6d => 2,              // sget/sput
        0x6e..=0x72 => 3,              // invoke
        0x74..=0x78 => 3,              // invoke/range
        0x7b..=0x8f => 1,              // unop
        0x90..=0xaf => 2,              // binop
        0xb0..=0xcf => 1,              // binop/2addr
        0xd0..=0xd7 => 2,              // binop/lit16
        0xd8..=0xe2 => 2,              // binop/lit8
        0xfa | 0xfb => 4,              // invoke-polymorphic[/range]
        0xfc | 0xfd => 3,              // invoke-custom[/range]
        0xfe | 0xff => 2,              // const-method-handle, const-class
        _ => 1,                        // nop and anything unimplemented
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Void,
    Int(i32),
    Long(i64),
    Float(f32),
    Double(f64),
    Ref(u32), // 0 == null
}

impl Value {
    pub fn as_int(&self) -> i32 {
        match self {
            Value::Int(i) => *i,
            Value::Long(l) => *l as i32,
            Value::Float(f) => *f as i32,
            Value::Double(d) => *d as i32,
            Value::Ref(_) => 0,
            Value::Void => 0,
        }
    }
    pub fn as_f32(&self) -> f32 {
        match self {
            Value::Int(i) => *i as f32,
            Value::Long(l) => *l as f32,
            Value::Float(f) => *f,
            Value::Double(d) => *d as f32,
            _ => 0.0,
        }
    }
    pub fn as_f64(&self) -> f64 {
        match self {
            Value::Int(i) => *i as f64,
            Value::Long(l) => *l as f64,
            Value::Float(f) => *f as f64,
            Value::Double(d) => *d,
            _ => 0.0,
        }
    }
    pub fn as_long(&self) -> i64 {
        match self {
            Value::Int(i) => *i as i64,
            Value::Long(l) => *l,
            Value::Float(f) => *f as i64,
            Value::Double(d) => *d as i64,
            _ => 0,
        }
    }
    pub fn as_ref(&self) -> u32 {
        match self {
            Value::Ref(r) => *r,
            _ => 0,
        }
    }
}

/// How interpretation stops.
///
/// A Java exception is not a failure: app bytecode catches most of them, and
/// each code item carries the try ranges and handlers that say where. A thrown
/// object travels up the Rust call stack until a frame whose current pc falls
/// inside a matching try range resumes execution at its handler. Anything
/// else is fatal and ends the run.
pub enum Trap {
    Throw(Value),
    Fatal(String),
}

impl From<String> for Trap {
    fn from(s: String) -> Trap {
        Trap::Fatal(s)
    }
}

impl From<&str> for Trap {
    fn from(s: &str) -> Trap {
        Trap::Fatal(s.to_string())
    }
}

impl std::fmt::Display for Trap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Trap::Fatal(m) => f.write_str(m),
            Trap::Throw(_) => f.write_str("uncaught exception"),
        }
    }
}

#[derive(Clone)]
pub struct Object {
    /// Which DEX `class_idx` is an index into. A type index means nothing
    /// outside its own file, so resolving a method on an object needs both
    /// halves -- and the object was allocated while some *other* method was
    /// running, which is not necessarily the one calling it now.
    pub dex: usize,
    pub class_idx: TypeIdx,
    /// Instance fields keyed by `class:name` for the same reason statics are:
    /// a field index in classes2.dex names a different field in classes.dex,
    /// and a ScatterMap built in one file then read in another loses its
    /// capacity/mask and probes forever.
    pub fields: HashMap<String, Value>,
    pub string: Option<String>,
    pub elems: Option<Vec<Value>>,
    /// For `java.lang.Class` instances: the type this Class represents.
    pub represents: Option<TypeIdx>,
    /// Single-value slot for boxed primitives and atomics.
    pub value: Option<Value>,
}

/// One emitted Compose node.
#[derive(Default)]
pub struct Node {
    /// Which kind of node this is, e.g. `LayoutNode`. Named from the
    /// `Function0` factory, because no argument ever says so.
    pub kind: String,
    /// Properties set on the node, in the order they were set. Named from the
    /// `Function2` setter passed to `Updater.set-impl`.
    pub props: Vec<(String, String)>,
    /// Indices into `Runtime::nodes`, in emission order.
    pub children: Vec<usize>,
}

/// The readable name of a composable.
///
/// The generated implementation class is always `ComposableLambdaImpl`, which
/// says nothing about which composable this is. The name lives in the enclosing
/// class: `MainContentKt$MainContent$2` is `MainContent`. So take the first
/// `$`-segment that is not one of the compiler's own scaffolding words.
fn lambda_name(class: &str) -> String {
    let tail = class.rsplit('.').next().unwrap_or(class);
    // `MainKt$$ExternalSyntheticLambda8` names a lambda declared in `MainKt`, and
    // the only readable thing about it is the file it came from. Take the facade
    // and drop the `Kt` the Kotlin file-facade convention appends.
    let facade = match tail.find('$') {
        Some(i) => &tail[..i],
        None => tail,
    };
    if !facade.is_empty() && facade != "ComposableLambdaImpl" {
        return facade.strip_suffix("Kt").unwrap_or(facade).to_string();
    }
    for seg in tail.split('$') {
        if !seg.is_empty()
            && seg != "ComposableLambdaImpl"
            && !matches!(seg, "invoke" | "inlined" | "lambda")
            && seg.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
        {
            return seg.to_string();
        }
    }
    class.rsplit('.').next().unwrap_or(class).to_string()
}

/// Set `APKNATIVE_TRACE_COROUTINE=1` to print every coroutine resume and the
/// scheduler drain.
fn trace_coroutine() -> bool {
    use std::sync::OnceLock;
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| std::env::var_os("APKNATIVE_TRACE_COROUTINE").is_some())
}

/// Set `APKNATIVE_TRACE_METHOD=regex` to print every method entered whose
/// class.method matches. This is how a frontier inside a single large method is
/// located: `Main` is 685 instructions, and which call it dies on is a question
/// the bytecode answers and guessing does not.
fn trace_method_match() -> Option<&'static regex_lite::Regex> {
    use std::sync::OnceLock;
    static T: OnceLock<Option<regex_lite::Regex>> = OnceLock::new();
    T.get_or_init(|| {
        std::env::var("APKNATIVE_TRACE_METHOD")
            .ok()
            .and_then(|p| regex_lite::Regex::new(&p).ok())
    })
    .as_ref()
}

/// A deliberately tiny substring matcher, so this does not pull a regex engine
/// in as a dependency. Treats the pattern as a literal.
mod regex_lite {
    pub struct Regex(String);
    impl Regex {
        pub fn new(p: &str) -> Result<Regex, ()> {
            Ok(Regex(p.to_string()))
        }
        pub fn is_match(&self, s: &str) -> bool {
            s.contains(&self.0)
        }
    }
}

/// Set `APKNATIVE_TRACE_COMPOSABLE=1` to print every composable body entered and
/// left, with depth. This is how the composition frontier is found: the last
/// body entered before the tree stops is where it bailed.
fn trace_composable() -> bool {
    use std::sync::OnceLock;
    static T: OnceLock<bool> = OnceLock::new();
    *T.get_or_init(|| std::env::var_os("APKNATIVE_TRACE_COMPOSABLE").is_some())
}

/// Render the node tree as indented text, bounded so a deep composition cannot
/// bury the output.
fn render_tree(nodes: &[Node], idx: usize, depth: usize) -> Vec<String> {
    let mut out = Vec::new();
    if out.len() > 200 {
        return out;
    }
    let n = &nodes[idx];
    let props = if n.props.is_empty() {
        String::new()
    } else {
        format!(
            " {{{}}}",
            n.props
                .iter()
                .map(|(k, v)| {
                    // Long values (a toString of a whole subtree) help nobody.
                    let v = if v.chars().count() > 40 {
                        format!("{}…", v.chars().take(40).collect::<String>())
                    } else {
                        v.clone()
                    };
                    format!("{k}={v}")
                })
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    out.push(format!("{}{}{}", "  ".repeat(depth), n.kind, props));
    for &c in &n.children {
        out.extend(render_tree(nodes, c, depth + 1));
    }
    out
}

/// One unit of scheduled work.
///
/// Starting and resuming are different: a start enters the state machine from
/// the top with its label still 0, while a resume re-enters it at a saved label
/// with a value. Conflating them is what makes a resumed coroutine either
/// restart from the beginning or hand the wrong value to `invokeSuspend`.
#[derive(Clone, Copy)]
pub enum Task {
    Start(u32),
    Resume(u32, u32),
}

/// Superclass links for framework types that never appear as class defs in
/// an app DEX. Without these, `catch (IOException)` cannot match a thrown
/// `FileNotFoundException`, because the walk has no dex superclass to follow
/// past the framework boundary. Descriptors are in slashed form.
fn framework_superclass(desc: &str) -> Option<&'static str> {
    let sup = match desc {
        "Ljava/io/FileNotFoundException;" => "Ljava/io/IOException;",
        "Ljava/io/InterruptedIOException;" | "Ljava/io/SyncFailedException;" => {
            "Ljava/io/IOException;"
        }
        "Ljava/io/IOException;" => "Ljava/lang/Exception;",
        "Ljava/net/ConnectException;" | "Ljava/net/SocketException;" => "Ljava/io/IOException;",
        "Ljava/net/UnknownHostException;" | "Ljava/net/ProtocolException;"
        | "Ljava/net/MalformedURLException;" | "Ljava/net/SocketTimeoutException;" => {
            "Ljava/io/IOException;"
        }
        "Ljava/util/concurrent/TimeoutException;" => "Ljava/lang/Exception;",
        "Ljava/text/ParseException;" => "Ljava/lang/Exception;",
        "Lorg/json/JSONException;" => "Ljava/lang/Exception;",
        "Landroid/os/RemoteException;" => "Ljava/lang/Exception;",
        "Landroid/os/DeadSystemException;" => "Landroid/os/RemoteException;",
        "Ljava/lang/ReflectiveOperationException;" => "Ljava/lang/Exception;",
        "Ljava/lang/ClassNotFoundException;" | "Ljava/lang/NoSuchMethodException;"
        | "Ljava/lang/NoSuchFieldException;" | "Ljava/lang/InstantiationException;"
        | "Ljava/lang/IllegalAccessException;" => "Ljava/lang/ReflectiveOperationException;",
        "Ljava/lang/reflect/InvocationTargetException;" => {
            "Ljava/lang/ReflectiveOperationException;"
        }
        "Ljava/lang/RuntimeException;" => "Ljava/lang/Exception;",
        "Ljava/lang/NullPointerException;" | "Ljava/lang/IllegalArgumentException;"
        | "Ljava/lang/IllegalStateException;" | "Ljava/lang/UnsupportedOperationException;"
        | "Ljava/lang/ClassCastException;" | "Ljava/lang/ArithmeticException;"
        | "Ljava/lang/NoSuchElementException;"
        | "Ljava/util/ConcurrentModificationException;"
        | "Landroid/view/WindowManager$BadTokenException;" => "Ljava/lang/RuntimeException;",
        "Ljava/lang/NumberFormatException;" => "Ljava/lang/IllegalArgumentException;",
        "Ljava/lang/IndexOutOfBoundsException;" => "Ljava/lang/RuntimeException;",
        "Ljava/lang/ArrayIndexOutOfBoundsException;"
        | "Ljava/lang/StringIndexOutOfBoundsException;" => "Ljava/lang/IndexOutOfBoundsException;",
        "Ljava/lang/Exception;" => "Ljava/lang/Throwable;",
        "Ljava/lang/Error;" => "Ljava/lang/Throwable;",
        "Ljava/lang/OutOfMemoryError;" | "Ljava/lang/StackOverflowError;"
        | "Ljava/lang/AssertionError;" | "Ljava/lang/LinkageError;" => "Ljava/lang/Error;",
        "Ljava/lang/IncompatibleClassChangeError;" => "Ljava/lang/LinkageError;",
        // (LinkageError itself is covered by the group arm above.)
        "Ljava/lang/AbstractMethodError;" | "Ljava/lang/NoSuchFieldError;"
        | "Ljava/lang/NoSuchMethodError;" | "Ljava/lang/UnsatisfiedLinkError;" => {
            "Ljava/lang/IncompatibleClassChangeError;"
        }
        "Ljava/lang/Throwable;" => "Ljava/lang/Object;",
        // Android view/activity hierarchy (framework classes never appear
        // as DEX class defs, so catch/instance walks need these links).
        "Landroid/view/View;" => "Ljava/lang/Object;",
        "Landroid/view/ViewGroup;" => "Landroid/view/View;",
        "Landroid/view/SurfaceView;" => "Landroid/view/View;",
        "Landroid/opengl/GLSurfaceView;" => "Landroid/view/SurfaceView;",
        "Landroid/webkit/WebView;" => "Landroid/view/ViewGroup;",
        "Landroid/widget/TextView;" => "Landroid/view/View;",
        "Landroid/widget/ImageView;" => "Landroid/view/View;",
        "Landroid/widget/Button;" => "Landroid/widget/TextView;",
        "Landroid/widget/EditText;" => "Landroid/widget/TextView;",
        "Landroid/widget/LinearLayout;" => "Landroid/view/ViewGroup;",
        "Landroid/widget/FrameLayout;" => "Landroid/view/ViewGroup;",
        "Landroid/widget/RelativeLayout;" => "Landroid/view/ViewGroup;",
        "Landroid/widget/ScrollView;" => "Landroid/view/ViewGroup;",
        "Landroid/content/Context;" => "Ljava/lang/Object;",
        "Landroid/content/ContextWrapper;" => "Landroid/content/Context;",
        "Landroid/app/Activity;" => "Landroid/content/ContextWrapper;",
        "Landroid/app/Service;" => "Landroid/content/ContextWrapper;",
        "Landroid/app/Application;" => "Landroid/content/ContextWrapper;",
        // Kotlin's stdlib exceptions extend the JDK ones.
        "Lkotlin/io/FileAlreadyExistsException;" => "Ljava/io/IOException;",
        "Lkotlin/io/FileSystemException;" => "Ljava/io/IOException;",
        _ => {
            // Unknown java.lang *Exception is a RuntimeException in the vast
            // majority of cases; unknown *Error is an Error.
            if desc.starts_with("Ljava/lang/") && desc.ends_with("Exception;") {
                return Some("Ljava/lang/RuntimeException;");
            }
            if desc.starts_with("Ljava/lang/") && desc.ends_with("Error;") {
                return Some("Ljava/lang/Error;");
            }
            return None;
        }
    };
    Some(sup)
}

/// Feature strings a Chromium WebView provider publishes from
/// `WebViewProviderFactoryBoundaryInterface.getSupportedFeatures()`.
/// androidx.webkit caches this list and tests each feature's provider-side
/// name against it (`WebViewFeatureInternal.isSupportedByWebView`), so an
/// empty or null answer makes every feature look absent. The list includes
/// the names and `:version`-suffixed forms the library checks for, plus the
/// boundary method names themselves.
fn webview_supported_features(legacy_js_bridge: bool) -> Vec<&'static str> {
    let all: &[&str] = &[
        "WEB_MESSAGE_LISTENER",
        "DOCUMENT_START_SCRIPT",
        "DOCUMENT_START_SCRIPT:1",
        "VISUAL_STATE_CALLBACK",
        "OFF_SCREEN_PRERASTER",
        "SAFE_BROWSING_ENABLE",
        "DISABLED_ACTION_MODE_MENU_ITEMS",
        "START_SAFE_BROWSING",
        "SAFE_BROWSING_WHITELIST",
        "SAFE_BROWSING_ALLOWLIST",
        "SAFE_BROWSING_PRIVACY_POLICY_URL",
        "SERVICE_WORKER_BASIC_USAGE",
        "SERVICE_WORKER_CACHE_MODE",
        "SERVICE_WORKER_CONTENT_ACCESS",
        "SERVICE_WORKER_FILE_ACCESS",
        "SERVICE_WORKER_BLOCK_NETWORK_LOADS",
        "SERVICE_WORKER_SHOULD_INTERCEPT_REQUEST",
        "FORCE_DARK",
        "FORCE_DARK_STRATEGY",
        "FORCE_DARK_BEHAVIOR",
        "PROXY_OVERRIDE_REVERSE_BYPASS",
        "GET_VARIATIONS_HEADER",
        "GET_COOKIE_INFO",
        "ENTERPRISE_AUTHENTICATION_APP_LINK_POLICY",
        "REQUESTED_WITH_HEADER_ALLOW_LIST",
        "USER_AGENT_METADATA",
        "MULTI_PROFILE",
        "ATTRIBUTION_BEHAVIOR",
        "ATTRIBUTION_REGISTRATION_BEHAVIOR",
        "WEBVIEW_MEDIA_INTEGRITY_API_STATUS",
        "WEBVIEW_INTEGRITY_API_STATUS",
        "MUTE_AUDIO",
        "WEB_AUTHENTICATION",
        "SPECULATIVE_LOADING",
        "SPECULATIVE_LOADING_STATUS",
        "BACK_FORWARD_CACHE",
        // Boundary method names, for features keyed by method instead.
        "addWebMessageListener",
        "addDocumentStartJavaScript",
        "createWebView",
        "getSupportedFeatures",
        "getStatics",
        "visualStateCallback",
    ];
    if legacy_js_bridge {
        // Report the web-message-listener feature absent so apps take their
        // addJavascriptInterface fallback — the live session can then call
        // the app's real bridge object. Document-start scripts still come
        // through the boundary, which we inject ourselves.
        all.iter()
            .copied()
            .filter(|f| !matches!(*f, "WEB_MESSAGE_LISTENER" | "addWebMessageListener"))
            .collect()
    } else {
        all.to_vec()
    }
}

pub struct Runtime {
    /// Every DEX in the APK. A class hierarchy routinely spans files — in a
    /// real app the Activity lives in `classes2.dex` while its superclass is
    /// in `classes.dex` — so method resolution has to span all of them.
    pub dexes: Vec<Dex>,
    /// Index of the DEX the running method belongs to. Method indices and type
    /// indices are only meaningful relative to their own file.
    cur: usize,
    pub heap: Vec<Object>,
    /// Static fields keyed by `class:name`, not by field index: an index is
    /// only meaningful in its own DEX, so the same field referenced from two
    /// files must still land on one slot.
    pub statics: HashMap<String, Value>,
    /// Classes whose `<clinit>` has run (or been found absent), and those
    /// currently running it. Without this no static initializer ever ran:
    /// enum constants had no ordinals and Kotlin `INSTANCE` singletons were
    /// always null.
    classes_initialized: HashSet<(usize, TypeIdx)>,
    classes_initializing: HashSet<(usize, TypeIdx)>,
    /// The Activity being driven. It is its own ViewModelStoreOwner,
    /// LifecycleOwner, SavedStateRegistryOwner and Context, so the locals
    /// that name those things resolve to it.
    pub activity: u32,
    /// The emitted node tree, as a real tree. This is the UI: until something
    /// records it, a composition runs to completion and leaves no evidence it
    /// happened at all.
    ///
    /// The node kind does not arrive as an argument to `useNode` -- that method
    /// is declared `useNode:()V` and takes none. It arrives as the `Function0`
    /// factory from `ComposeUiNode$Companion.getConstructor()`, and the node's
    /// properties arrive as the `Function2` setters handed to
    /// `Updater.set-impl`. Both are singletons, so identity is the name.
    pub nodes: Vec<Node>,
    /// Stack of indices into `nodes` for the nodes currently open. A node is
    /// open between its `createNode`/`useNode` and its `endNode`.
    node_stack: Vec<usize>,
    /// Heap ref of the `Function0` factory for the node currently being opened,
    /// remembered between `getConstructor()` and `createNode()`.
    pending_kind: u32,
    /// The coroutine scheduler.
    ///
    /// Kotlin compiles every suspend function into a state machine: a class
    /// with an `int label` and an `invokeSuspend(Object)` that reads the label
    /// and jumps to the matching resume block. There are 3,259 of them in
    /// F-Droid alone. So resuming a coroutine needs no stack capture and no CPS
    /// transform -- the bytecode is already written to be re-entered, and
    /// `BaseContinuationImpl.resumeWith` is the whole of the transition.
    ///
    /// What is missing is a place for `dispatch()` to put work, and something
    /// to run it. That is this: a queue of continuations waiting to be entered,
    /// drained until it is empty.
    pub queue: VecDeque<Task>,
    /// Continuations enqueued while the queue is draining, so a coroutine that
    /// resumes another is not run re-entrantly. Draining a work queue by
    /// recursing into it is how a self-resuming coroutine turns into a hang.
    pub queue_running: bool,
    /// Heap ref of the `COROUTINE_SUSPENDED` sentinel. A suspend function
    /// returns this instead of a value, and the caller propagates it upward.
    /// It has to be one object: the propagation is a reference comparison, and
    /// a fresh object per call never compares equal to itself.
    pub suspended: u32,
    /// One dispatcher object per named dispatcher, so `Dispatchers.Main` and a
    /// later `Dispatchers.Main` are the same object -- which is what the
    /// equality checks in a CoroutineContext key on.
    pub dispatchers: HashMap<String, u32>,
    /// Heap ref -> human name, for the singletons Compose identifies things by
    /// object identity rather than by argument.
    ///
    /// `getConstructor()` and the `getSetX()` accessors each hand back one
    /// shared object, and the call site passes that object straight into
    /// `createNode` or `set-impl`. So the ref the call site holds *is* the
    /// node kind or the property name, and mapping it once on first sight is
    /// enough to name every node afterwards.
    ref_names: HashMap<u32, String>,
    /// The recording Applier handed to Composer.getApplier().
    pub applier: u32,
    /// A synthetic Thread. Compose keys snapshots and slot tables off it.
    pub thread: u32,
    pub system_out: u32,
    /// System services are singletons per process: an app routinely asks for
    /// the same service twice and compares the results. Keyed by name so each
    /// service gets one stable object.
    pub services: HashMap<String, u32>,
    /// Compose's `Empty` sentinel. A composable distinguishes "nothing
    /// remembered yet" from any real value by comparing the slot against
    /// this, so it has to be one object: a fresh one per call never compares
    /// equal to itself and the value is never created.
    empty: u32,
    /// Process-start timestamp. `uptimeMillis` is monotonic from here, so
    /// time-based handlers observe real elapsed time instead of a constant.
    start: std::time::Instant,
    /// The interpreted call stack, innermost last, as `(dex, method_idx)`.
    ///
    /// Rust holds the frames on its own stack, but `Thread.getStackTrace` and
    /// every Kotlin null-check message need to *read* them. Kotlin's
    /// `checkNotNullParameter` walks the array looking for the first frame
    /// outside itself: with no stack trace it spins forever, because indexing
    /// past a null array keeps yielding zero and the index keeps growing.
    frames: Vec<(usize, MethodIdx)>,
    /// Interned `java.lang.Class` objects for `const-class`, keyed by
    /// `(dex, type)`. Class identity is compared by reference, so two
    /// const-class sites naming the same class must hand back one object.
    class_objects: HashMap<(usize, TypeIdx), u32>,
    /// Open byte streams, keyed by the heap ref of the stream object that
    /// owns them. The heap stays plain values; the cursor lives here.
    streams: HashMap<u32, Stream>,
    /// Files under the APK's `assets/`, keyed by the name AssetManager uses
    /// (`wynk.js`, not `assets/wynk.js`).
    assets: HashMap<String, Vec<u8>>,
    /// The app's private storage, as `Context.getFilesDir` reports it.
    data_dir: std::path::PathBuf,
    /// Captured `android.webkit.WebView` shells, keyed by heap ref. The
    /// interpreter records what the app asked the WebView to do (loadUrl,
    /// evaluateJavascript, JS interfaces, settings); `browser.rs` replays
    /// that into a real Linux browser for pixels. See `WebViewState`.
    pub webviews: HashMap<u32, WebViewState>,
    /// WebSettings holder ref -> owning WebView ref, so a setter on the
    /// settings object lands on the right shell.
    settings_owner: HashMap<u32, u32>,
    /// The most recently loaded WebView (the one a screenshot should use).
    last_webview: u32,
    /// `addDocumentStartJavaScript` scripts captured from the Chromium
    /// support-library boundary, in call order (process-wide, like the
    /// boundary objects themselves).
    pub document_start_scripts: Vec<String>,
    /// `addWebMessageListener` names captured from the boundary: these are
    /// `window.<name>` JS interfaces on the modern path.
    pub web_message_listeners: Vec<String>,
    /// Runnables handed to `Handler.post`, drained only on an explicit page
    /// simulation (`--simulate-page` / `screenshot`). Recording instead of
    /// running them inline keeps lifecycle behaviour unchanged for apps
    /// that post in a loop.
    posted_runnables: VecDeque<(u32, u64)>,
    /// Runnables from Thread.start()/Executor.execute, pumped by frame().
    spawned_runnables: VecDeque<u32>,
    /// Frame counter for Handler.postDelayed due times (frame = 16ms).
    frame_index: u64,
    /// Absolute step deadline for the current slice (0 = none).
    step_deadline: u64,
    /// The recording Canvas object (one per runtime).
    canvas_obj: u32,
    /// Draw ops recorded since the last frame() call.
    pub draw_ops: Vec<DrawOp>,
    /// Views that already received onSizeChanged.
    sized_views: HashSet<u32>,
    /// Cached playable (drawn) view for frame()/touch dispatch.
    playable_view: u32,
    // Minimal recorded GL state for GLSurfaceView games (see frame()).
    gl_clear_color: u32,
    gl_point_size: f32,
    gl_uniforms: std::collections::HashMap<i32, (f32, f32, f32, f32)>,
    gl_buffers: std::collections::HashMap<i32, Vec<f32>>,
    gl_bound_buffer: i32,
    gl_attribs: std::collections::HashMap<i32, (i32, usize, usize, usize)>,
    gl_next_handle: i32,
    gl_sized: HashSet<u32>,
    /// The APK's package name from its manifest, for `getPackageName`.
    pub package_name: String,
    /// The WebView a Chromium boundary interface was created for
    /// (`createWebView(WebView)` precedes listener registration on it).
    boundary_webview: u32,
    /// Force the legacy JS-bridge path (`addJavascriptInterface`) in the
    /// androidx.webkit feature checks, so a live session can dispatch page
    /// messages into a real bridge object instead of a boundary handler.
    pub force_legacy_js_bridge: bool,
    /// Parsed `org.json` values by heap ref (JSONObject/JSONArray payloads).
    json_values: HashMap<u32, JsonValue>,
    // Memoisation caches. Class/type/field resolution used to re-scan every
    // DEX table (with a fresh String allocation per comparison) on each
    // call; these turn the hot paths into one hash lookup. Contents are
    // pure functions of the immutable DEX set, so they never go stale.
    class_cache: RefCell<HashMap<String, Option<(usize, TypeIdx)>>>,
    type_cache: RefCell<Vec<HashMap<String, TypeIdx>>>,
    field_cache: RefCell<Vec<HashMap<String, HashMap<String, Option<FieldIdx>>>>>,
    field_key_cache: RefCell<Vec<HashMap<FieldIdx, String>>>,
}

/// A parsed JSON value, for the `org.json` shim. Numbers keep their source
/// token so `optString`/`toString` render them the way they were written.
#[derive(Clone, Debug)]
pub enum JsonValue {
    Null,
    Bool(bool),
    Num(String),
    Str(String),
    Arr(Vec<JsonValue>),
    Obj(Vec<(String, JsonValue)>),
}

impl JsonValue {
    fn get(&self, key: &str) -> Option<&JsonValue> {
        match self {
            JsonValue::Obj(pairs) => pairs.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    fn as_display(&self) -> String {
        match self {
            JsonValue::Null => "null".into(),
            JsonValue::Bool(b) => b.to_string(),
            JsonValue::Num(n) => n.clone(),
            JsonValue::Str(s) => s.clone(),
            other => other.to_compact(),
        }
    }
    fn to_compact(&self) -> String {
        match self {
            JsonValue::Null => "null".into(),
            JsonValue::Bool(b) => b.to_string(),
            JsonValue::Num(n) => n.clone(),
            JsonValue::Str(s) => json_quote(s),
            JsonValue::Arr(items) => format!(
                "[{}]",
                items
                    .iter()
                    .map(|v| v.to_compact())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            JsonValue::Obj(pairs) => format!(
                "{{{}}}",
                pairs
                    .iter()
                    .map(|(k, v)| format!("{}:{}", json_quote(k), v.to_compact()))
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        }
    }
}

fn json_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Minimal JSON parser for the `org.json` shim (objects/arrays/strings/
/// numbers/booleans/null, with `\uXXXX` escapes).
fn parse_json(text: &str) -> Result<JsonValue, String> {
    struct P {
        chars: Vec<char>,
        pos: usize,
    }
    impl P {
        fn ws(&mut self) {
            while self.pos < self.chars.len() && self.chars[self.pos].is_whitespace() {
                self.pos += 1;
            }
        }
        fn peek(&self) -> Option<char> {
            self.chars.get(self.pos).copied()
        }
        fn value(&mut self) -> Result<JsonValue, String> {
            self.ws();
            match self.peek().ok_or("unexpected end of JSON")? {
                '{' => {
                    self.pos += 1;
                    let mut pairs = Vec::new();
                    self.ws();
                    if self.peek() == Some('}') {
                        self.pos += 1;
                        return Ok(JsonValue::Obj(pairs));
                    }
                    loop {
                        self.ws();
                        let key = match self.value()? {
                            JsonValue::Str(s) => s,
                            _ => return Err("object key is not a string".into()),
                        };
                        self.ws();
                        if self.peek() != Some(':') {
                            return Err("expected ':' in object".into());
                        }
                        self.pos += 1;
                        let v = self.value()?;
                        pairs.push((key, v));
                        self.ws();
                        match self.peek() {
                            Some(',') => self.pos += 1,
                            Some('}') => {
                                self.pos += 1;
                                break;
                            }
                            _ => return Err("expected ',' or '}' in object".into()),
                        }
                    }
                    Ok(JsonValue::Obj(pairs))
                }
                '[' => {
                    self.pos += 1;
                    let mut items = Vec::new();
                    self.ws();
                    if self.peek() == Some(']') {
                        self.pos += 1;
                        return Ok(JsonValue::Arr(items));
                    }
                    loop {
                        items.push(self.value()?);
                        self.ws();
                        match self.peek() {
                            Some(',') => self.pos += 1,
                            Some(']') => {
                                self.pos += 1;
                                break;
                            }
                            _ => return Err("expected ',' or ']' in array".into()),
                        }
                    }
                    Ok(JsonValue::Arr(items))
                }
                '"' => {
                    self.pos += 1;
                    let mut out = String::new();
                    loop {
                        let c = self.peek().ok_or("unterminated string")?;
                        self.pos += 1;
                        match c {
                            '"' => break,
                            '\\' => {
                                let e = self.peek().ok_or("unterminated escape")?;
                                self.pos += 1;
                                match e {
                                    '"' => out.push('"'),
                                    '\\' => out.push('\\'),
                                    '/' => out.push('/'),
                                    'b' => out.push('\u{8}'),
                                    'f' => out.push('\u{c}'),
                                    'n' => out.push('\n'),
                                    'r' => out.push('\r'),
                                    't' => out.push('\t'),
                                    'u' => {
                                        let mut code = 0u32;
                                        for _ in 0..4 {
                                            let h = self.peek().ok_or("bad \\u escape")?;
                                            self.pos += 1;
                                            code = code * 16
                                                + h.to_digit(16).ok_or("bad \\u escape")?;
                                        }
                                        out.push(char::from_u32(code).unwrap_or('\u{fffd}'));
                                    }
                                    other => return Err(format!("bad escape \\{other}")),
                                }
                            }
                            c => out.push(c),
                        }
                    }
                    Ok(JsonValue::Str(out))
                }
                't' | 'f' => {
                    for (word, val) in [("true", true), ("false", false)] {
                        let rest: String = self.chars[self.pos..].iter().collect();
                        if rest.starts_with(word) {
                            self.pos += word.len();
                            return Ok(JsonValue::Bool(val));
                        }
                    }
                    Err("bad literal".into())
                }
                'n' => {
                    let rest: String = self.chars[self.pos..].iter().collect();
                    if rest.starts_with("null") {
                        self.pos += 4;
                        Ok(JsonValue::Null)
                    } else {
                        Err("bad literal".into())
                    }
                }
                _ => {
                    let start = self.pos;
                    while self.pos < self.chars.len()
                        && matches!(self.chars[self.pos], '-'|'+'|'0'..='9'|'.'|'e'|'E')
                    {
                        self.pos += 1;
                    }
                    if start == self.pos {
                        return Err("unexpected character in JSON".into());
                    }
                    Ok(JsonValue::Num(
                        self.chars[start..self.pos].iter().collect(),
                    ))
                }
            }
        }
    }
    let mut p = P {
        chars: text.chars().collect(),
        pos: 0,
    };
    let v = p.value()?;
    p.ws();
    if p.pos != p.chars.len() {
        return Err("trailing characters after JSON value".into());
    }
    Ok(v)
}

/// Read a float argument from a register Value. Dalvik has no float
/// constant load: float literals arrive as their bit pattern in an
/// integer register (10.0f == 0x41200000), so Int/Long values must be
/// reinterpreted, not converted numerically.
pub fn val_f64(v: &Value) -> f64 {
    match v {
        Value::Double(d) => *d,
        Value::Float(f) => *f as f64,
        Value::Long(l) => f64::from_bits(*l as u64),
        Value::Int(i) => f64::from_bits(*i as u32 as u64),
        _ => 0.0,
    }
}

pub fn val_f32(v: &Value) -> f32 {
    match v {
        Value::Float(f) => *f,
        Value::Int(i) => f32::from_bits(*i as u32),
        Value::Long(l) => f32::from_bits(*l as u32),
        _ => 0.0,
    }
}

/// One recorded Canvas draw operation, in view coordinates. The GUI
/// paints these with egui; the CLI `play` command rasterizes them to PNG.
#[derive(Clone, Debug)]
pub enum DrawOp {
    Color(u32),
    Rect { x1: f32, y1: f32, x2: f32, y2: f32, color: u32, style: i32, stroke_width: f32 },
    Circle { cx: f32, cy: f32, r: f32, color: u32, style: i32, stroke_width: f32 },
    Line { x1: f32, y1: f32, x2: f32, y2: f32, color: u32, stroke_width: f32 },
    Text { x: f32, y: f32, text: String, color: u32, size: f32 },
    Path { pts: Vec<(f32, f32)>, color: u32, style: i32, stroke_width: f32 },
    Bitmap { x: f32, y: f32, w: f32, h: f32, color: u32 },
}

/// What an app asked one `WebView` to do, captured at the shim boundary.
///
/// A WebView-backed app (Wynk is the archetype: one Activity, one WebView,
/// one URL) has its entire UI in the browser engine. The interpreter can
/// run all of the app's own setup bytecode, but the pixels were always the
/// missing half -- so the setup is recorded verbatim here and replayed
/// into Chromium/WebKit on Linux by `browser.rs`.
#[derive(Clone, Default)]
pub struct WebViewState {
    pub url: Option<String>,
    pub history: Vec<String>,
    /// `loadData`/`loadDataWithBaseURL` payload, when the app loads markup
    /// instead of a URL.
    pub html: Option<String>,
    pub html_base_url: Option<String>,
    pub settings_ref: u32,
    pub user_agent: Option<String>,
    pub java_script_enabled: bool,
    pub dom_storage_enabled: bool,
    /// Every other WebSettings setter we saw, name -> rendered argument.
    pub settings_fields: HashMap<String, String>,
    pub js_interfaces: Vec<String>,
    /// JS-interface objects by name (`addJavascriptInterface(obj, name)`),
    /// kept so a live browser session can call back into the app's own
    /// bridge object (`postMessage` and friends) through the interpreter.
    pub js_interface_objects: HashMap<String, u32>,
    /// androidx.webkit web-message handlers by `window.<name>`, for the
    /// modern path where no interface object is ever created.
    pub web_message_handlers: HashMap<String, u32>,
    pub document_start_scripts: Vec<String>,
    pub evaluated_scripts: Vec<String>,
    pub background_color: Option<i32>,
    /// Heap ref of the installed `WebViewClient`, for page simulation.
    pub client: u32,
    pub chrome_client: u32,
}

/// One open byte stream: the bytes and how far they have been read.
struct Stream {
    data: Vec<u8>,
    pos: usize,
}

impl Runtime {
    pub fn new(dexes: Vec<Dex>) -> Runtime {
        assert!(!dexes.is_empty(), "runtime needs at least one DEX");
        Runtime {
            dexes,
            cur: 0,
            heap: Vec::new(),
            statics: HashMap::new(),
            classes_initialized: HashSet::new(),
            classes_initializing: HashSet::new(),
            activity: 0,
            nodes: Vec::new(),
            node_stack: Vec::new(),
            pending_kind: 0,
            ref_names: HashMap::new(),
            queue: VecDeque::new(),
            queue_running: false,
            suspended: 0,
            dispatchers: HashMap::new(),
            applier: 0,
            thread: 0,
            system_out: 0,
            services: HashMap::new(),
            empty: 0,
            start: std::time::Instant::now(),
            frames: Vec::new(),
            class_objects: HashMap::new(),
            streams: HashMap::new(),
            assets: HashMap::new(),
            data_dir: std::env::temp_dir().join("apknative-data"),
            webviews: HashMap::new(),
            settings_owner: HashMap::new(),
            last_webview: 0,
            document_start_scripts: Vec::new(),
            web_message_listeners: Vec::new(),
            posted_runnables: VecDeque::new(),
            spawned_runnables: VecDeque::new(),
            frame_index: 0,
            step_deadline: 0,
            canvas_obj: 0,
            draw_ops: Vec::new(),
            sized_views: HashSet::new(),
            playable_view: 0,
            gl_clear_color: 0xFF00_0000,
            gl_point_size: 2.0,
            gl_uniforms: std::collections::HashMap::new(),
            gl_buffers: std::collections::HashMap::new(),
            gl_bound_buffer: 0,
            gl_attribs: std::collections::HashMap::new(),
            gl_next_handle: 1,
            gl_sized: HashSet::new(),
            package_name: String::new(),
            boundary_webview: 0,
            force_legacy_js_bridge: false,
            json_values: HashMap::new(),
            class_cache: RefCell::new(HashMap::new()),
            type_cache: RefCell::new(Vec::new()),
            field_cache: RefCell::new(Vec::new()),
            field_key_cache: RefCell::new(Vec::new()),
        }
    }

    /// Instructions executed so far (for progress/timing reports).
    pub fn steps_executed(&self) -> u64 {
        STEPS.load(Ordering::Relaxed)
    }

    /// The app's manifest package, set by the CLI before launch.
    pub fn set_package_name(&mut self, pkg: String) {
        self.package_name = pkg;
    }

    /// Allocate an `android.net.Uri` carrying the parsed parts of `raw`.
    fn new_uri(&mut self, raw: &str) -> u32 {
        let r = self.new_holder("Landroid/net/Uri;");
        let (scheme, rest) = match raw.split_once(':') {
            Some((s, rest))
                if !s.is_empty()
                    && s.chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
                    && rest.starts_with("//") =>
            {
                (s.to_string(), rest.to_string())
            }
            _ => (String::new(), raw.to_string()),
        };
        let mut authority = String::new();
        let mut host = String::new();
        let mut port: i32 = -1;
        let mut remainder = rest.clone();
        if let Some(stripped) = remainder.strip_prefix("//") {
            let end = stripped.find(['/', '?', '#']).unwrap_or(stripped.len());
            authority = stripped[..end].to_string();
            remainder = stripped[end..].to_string();
            let hostport = authority.rsplit('@').next().unwrap_or(&authority);
            match hostport.rsplit_once(':') {
                Some((h, p)) if p.parse::<i32>().is_ok() => {
                    host = h.to_string();
                    port = p.parse().unwrap_or(-1);
                }
                _ => host = hostport.to_string(),
            }
        }
        let (no_frag, fragment) = match remainder.split_once('#') {
            Some((a, b)) => (a.to_string(), Some(b.to_string())),
            None => (remainder.clone(), None),
        };
        let (path, query) = match no_frag.split_once('?') {
            Some((a, b)) => (a.to_string(), Some(b.to_string())),
            None => (no_frag, None),
        };
        let parts: Vec<(&str, Option<String>)> = vec![
            ("scheme", if scheme.is_empty() { None } else { Some(scheme) }),
            ("host", if host.is_empty() { None } else { Some(host) }),
            ("authority", if authority.is_empty() { None } else { Some(authority) }),
            ("path", Some(path)),
            ("query", query),
            ("fragment", fragment),
            ("full", Some(raw.to_string())),
        ];
        for (part, value) in parts {
            let v = match value {
                Some(s) => {
                    let sr = self.new_string(&s);
                    Value::Ref(sr)
                }
                None => Value::Ref(0),
            };
            if let Some(o) = self.heap.get_mut(r as usize) {
                o.fields.insert(format!("android.net.Uri:{part}"), v);
            }
        }
        if let Some(o) = self.heap.get_mut(r as usize) {
            o.fields
                .insert("android.net.Uri:port".into(), Value::Int(port));
            o.string = Some(raw.to_string());
        }
        r
    }

    fn uri_full(&self, r: u32) -> Option<String> {
        self.heap
            .get(r as usize)
            .and_then(|o| o.fields.get("android.net.Uri:full"))
            .and_then(|v| self.string_text(v))
            .map(str::to_string)
    }

    /// Deliver a value to a `ValueCallback` the way Android's async
    /// `evaluateJavascript` would.
    fn call_on_receive_value(&mut self, cb: u32, val: u32) {
        let Some((dex, ci)) = self.obj(cb).map(|o| (o.dex, o.class_idx)) else {
            return;
        };
        if let Some((d, enc, m)) = self.lookup(dex, ci, "onReceiveValue", None) {
            if enc.code_off != 0 {
                let _ =
                    self.exec_resolved(d, enc, m, vec![Value::Ref(cb), Value::Ref(val)], 0);
            }
        }
    }

    /// The WebView a screenshot should render: the last one the app loaded
    /// a URL (or data) into, falling back to any that did.
    pub fn primary_webview(&self) -> Option<(u32, WebViewState)> {
        if self.last_webview != 0 {
            if let Some(s) = self.webviews.get(&self.last_webview) {
                if s.url.is_some() || s.html.is_some() {
                    return Some((self.last_webview, s.clone()));
                }
            }
        }
        self.webviews
            .iter()
            .find(|(_, s)| s.url.is_some() || s.html.is_some())
            .map(|(k, v)| (*k, v.clone()))
    }

    /// One line per captured WebView, for CLI reporting.
    pub fn webview_summary(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut refs: Vec<u32> = self.webviews.keys().copied().collect();
        refs.sort_unstable();
        for r in refs {
            let s = &self.webviews[&r];
            out.push(format!(
                "WebView #{r}: url={} ua={:?} js={} dom_storage={} interfaces={:?} \
                 document_start_scripts={} evaluated_scripts={} client={}",
                s.url.as_deref().unwrap_or("<none>"),
                s.user_agent,
                s.java_script_enabled,
                s.dom_storage_enabled,
                s.js_interfaces,
                s.document_start_scripts.len(),
                s.evaluated_scripts.len(),
                s.client,
            ));
        }
        if !self.document_start_scripts.is_empty() {
            out.push(format!(
                "document-start scripts (boundary): {}",
                self.document_start_scripts.len()
            ));
        }
        if !self.web_message_listeners.is_empty() {
            out.push(format!(
                "web-message listeners: {:?}",
                self.web_message_listeners
            ));
        }
        out
    }

    /// Drive the installed `WebViewClient`s the way a real page load would
    /// (`onPageStarted` then `onPageFinished` for the captured URL), then
    /// drain runnables the app posted to its Handler. This is what makes
    /// the app's own `evaluateJavascript(documentStartScript)` in
    /// `onPageStarted` actually execute -- under our interpreter instead of
    /// a browser -- so the script is captured from real bytecode.
    ///
    /// Returns how many scripts `evaluateJavascript` captured during the
    /// simulation. Callback failures are swallowed: a client that throws
    /// on a synthetic load must not abort the run that already succeeded.
    pub fn simulate_webview_page_load(&mut self) -> usize {
        let before: usize = self.webviews.values().map(|s| s.evaluated_scripts.len()).sum();
        let targets: Vec<(u32, u32, String)> = self
            .webviews
            .iter()
            .filter_map(|(w, s)| s.url.clone().map(|u| (*w, s.client, u)))
            .collect();
        for (wv, client, url) in targets {
            if client == 0 {
                continue;
            }
            let url_ref = self.new_string(&url);
            for phase in ["onPageStarted", "onPageFinished"] {
                self.invoke_webview_client(client, wv, url_ref, phase);
            }
        }
        self.run_posted_runnables();
        let after: usize = self.webviews.values().map(|s| s.evaluated_scripts.len()).sum();
        after.saturating_sub(before)
    }

    fn invoke_webview_client(&mut self, client: u32, wv: u32, url_ref: u32, phase: &str) {
        let Some((dex, ci)) = self.obj(client).map(|o| (o.dex, o.class_idx)) else {
            return;
        };
        let Some((d, enc, m)) = self.lookup(dex, ci, phase, None) else {
            return;
        };
        if enc.code_off == 0 {
            return;
        }
        // (WebView, String, Bitmap): the bitmap is null before first paint.
        let _ = self.exec_resolved(
            d,
            enc,
            m,
            vec![
                Value::Ref(client),
                Value::Ref(wv),
                Value::Ref(url_ref),
                Value::Ref(0),
            ],
            0,
        );
    }

    /// Drain runnables recorded from `Handler.post` (public for the live
    /// session loop, which drives them between bridge messages).
    pub fn drain_posted_runnables(&mut self) {
        self.run_posted_runnables();
    }

    fn json_of(&self, r: u32) -> Option<JsonValue> {
        self.json_values.get(&r).cloned()
    }

    fn value_to_json(&self, v: &Value, sig: &str) -> JsonValue {
        match v {
            Value::Int(i) => {
                if sig.contains(",Z)") || sig.contains("(Z)") {
                    JsonValue::Bool(*i != 0)
                } else {
                    JsonValue::Num(i.to_string())
                }
            }
            Value::Long(l) => JsonValue::Num(l.to_string()),
            Value::Float(f) => JsonValue::Num(f.to_string()),
            Value::Double(d) => JsonValue::Num(d.to_string()),
            Value::Ref(0) | Value::Void => JsonValue::Null,
            Value::Ref(r) => {
                if let Some(s) = self.string_text(v) {
                    JsonValue::Str(s.to_string())
                } else if let Some(j) = self.json_values.get(r) {
                    j.clone()
                } else {
                    JsonValue::Str(self.describe(v))
                }
            }
        }
    }

    fn json_to_value(&mut self, j: &JsonValue) -> Value {
        match j {
            JsonValue::Null => Value::Ref(0),
            JsonValue::Bool(b) => Value::Int(i32::from(*b)),
            JsonValue::Num(n) => match n.parse::<i64>() {
                Ok(i) if i >= i32::MIN as i64 && i <= i32::MAX as i64 => Value::Int(i as i32),
                _ => Value::Long(n.parse().unwrap_or(0)),
            },
            JsonValue::Str(s) => {
                let r = self.new_string(s);
                Value::Ref(r)
            }
            JsonValue::Obj(_) => {
                let h = self.new_holder("Lorg/json/JSONObject;");
                self.json_values.insert(h, j.clone());
                Value::Ref(h)
            }
            JsonValue::Arr(_) => {
                let h = self.new_holder("Lorg/json/JSONArray;");
                self.json_values.insert(h, j.clone());
                Value::Ref(h)
            }
        }
    }

    /// Deliver a page-originated JS bridge call into the app's own bridge
    /// object — the receiving half of a live session. `method` is the
    /// property the page invoked (`postMessage` for Wynk); each argument
    /// arrives as the string the page passed (bridge methods are
    /// String-based on Android). Returns whether app code ran. Posted
    /// runnables drain afterwards, so a handler that reacts by calling
    /// `WebView.evaluateJavascript` (e.g. Wynk's inset adjustment) has its
    /// script recorded for the live loop to forward into the page.
    pub fn dispatch_js_bridge(&mut self, iface: &str, method: &str, args: &[String]) -> bool {
        let mut obj_ref = 0u32;
        for s in self.webviews.values() {
            if let Some(&o) = s.js_interface_objects.get(iface) {
                obj_ref = o;
                break;
            }
        }
        if obj_ref == 0 {
            // Modern path: try the web-message InvocationHandler with the
            // (proxy, method, args) shape AndroidX expects. Best-effort —
            // handlers that cast differently simply fail and are reported.
            let mut handler = 0u32;
            for s in self.webviews.values() {
                if let Some(&h) = s.web_message_handlers.get(iface) {
                    handler = h;
                    break;
                }
            }
            if handler == 0 {
                eprintln!("apknative-live: no bridge object for JS interface {iface:?}");
                return false;
            }
            let Some((dex, ci)) = self.obj(handler).map(|o| (o.dex, o.class_idx)) else {
                return false;
            };
            let Some((d, enc, m)) = self.lookup(dex, ci, "invoke", None) else {
                return false;
            };
            if enc.code_off == 0 {
                return false;
            }
            let arr_t = self.type_index_for("Ljava/lang/Object;");
            let mut elems = Vec::new();
            for a in args {
                let sr = self.new_string(a);
                elems.push(Value::Ref(sr));
            }
            let arr = self.new_array(arr_t, elems.len());
            self.heap[arr as usize].elems = Some(elems);
            let r = self.exec_resolved(
                d,
                enc,
                m,
                vec![
                    Value::Ref(handler),
                    Value::Ref(0),
                    Value::Ref(0),
                    Value::Ref(arr),
                ],
                0,
            );
            self.run_posted_runnables();
            return match r {
                Ok(_) => true,
                Err(t) => {
                    eprintln!(
                        "apknative-live: web-message handler {iface} failed: {}",
                        self.trap_text(t)
                    );
                    false
                }
            };
        }
        let Some((dex, ci)) = self.obj(obj_ref).map(|o| (o.dex, o.class_idx)) else {
            return false;
        };
        let Some((d, enc, m)) = self.lookup(dex, ci, method, None) else {
            eprintln!("apknative-live: bridge {iface} has no method {method}");
            return false;
        };
        if enc.code_off == 0 {
            return false;
        }
        let mut call_args = vec![Value::Ref(obj_ref)];
        for a in args {
            let sr = self.new_string(a);
            call_args.push(Value::Ref(sr));
        }
        let r = self.exec_resolved(d, enc, m, call_args, 0);
        self.run_posted_runnables();
        match r {
            Ok(_) => true,
            Err(t) => {
                eprintln!(
                    "apknative-live: JS bridge {iface}.{method} failed: {}",
                    self.trap_text(t)
                );
                false
            }
        }
    }

    /// Run runnables recorded from `Handler.post` (bounded, errors ignored).
    fn run_posted_runnables(&mut self) {
        let mut ran = 0usize;
        while let Some((r, _due)) = self.posted_runnables.pop_front() {
            ran += 1;
            if ran > 1000 {
                break;
            }
            let Some((dex, ci)) = self.obj(r).map(|o| (o.dex, o.class_idx)) else {
                continue;
            };
            if let Some((d, enc, m)) = self.lookup(dex, ci, "run", None) {
                if enc.code_off != 0 {
                    let _ = self.exec_resolved(d, enc, m, vec![Value::Ref(r)], 0);
                }
            }
        }
    }

    // ---- games: frame pump, Canvas recording, touch --------------------

    fn canvas_obj(&mut self) -> u32 {
        if self.canvas_obj == 0 {
            self.canvas_obj = self.new_holder("Landroid/graphics/Canvas;");
        }
        self.canvas_obj
    }

    fn paint_props(&self, r: u32) -> (u32, i32, f32, f32) {
        let get = |key: &str| {
            self.heap
                .get(r as usize)
                .and_then(|o| o.fields.get(key))
                .cloned()
        };
        let color = get("paint:color").map(|v| v.as_int() as u32).unwrap_or(0xFF00_0000);
        let style = get("paint:style").map(|v| v.as_int()).unwrap_or(0);
        let size = get("paint:textSize").map(|v| val_f32(&v)).unwrap_or(14.0);
        let stroke = get("paint:strokeWidth").map(|v| val_f32(&v)).unwrap_or(1.0);
        (color, style, size, stroke)
    }

    fn canvas_transform(&self, canvas: u32) -> (f32, f32, f32, f32) {
        let get = |key: &str, def: f32| {
            self.heap
                .get(canvas as usize)
                .and_then(|o| o.fields.get(key))
                .map(|v| v.as_f32())
                .unwrap_or(def)
        };
        (
            get("canvas:tx", 0.0),
            get("canvas:ty", 0.0),
            get("canvas:sx", 1.0),
            get("canvas:sy", 1.0),
        )
    }

    fn rect_coords(&self, v: &Value) -> (f32, f32, f32, f32) {
        let r = v.as_ref();
        let get = |part: &str| -> f32 {
            for key in [
                format!("rect:{part}"),
                format!("android.graphics.RectF:{part}"),
                format!("Landroid/graphics/RectF;:{part}"),
                format!("android.graphics.Rect:{part}"),
                format!("Landroid/graphics/Rect;:{part}"),
            ] {
                if let Some(val) =
                    self.heap.get(r as usize).and_then(|o| o.fields.get(&key))
                {
                    return val_f32(val);
                }
            }
            0.0
        };
        (get("left"), get("top"), get("right"), get("bottom"))
    }

    /// Record one Canvas call. Returns the value the call should produce
    /// (Void for draws, Int for save()/getWidth()).
    pub fn record_canvas_op(&mut self, name: &str, args: &[Value]) -> Value {
        let canvas = args.first().map(|v| v.as_ref()).unwrap_or(0);
        let (tx, ty, sx, sy) = self.canvas_transform(canvas);
        let tf = |x: f32, y: f32| (x * sx + tx, y * sy + ty);
        let f = |i: usize| args.get(i).map(val_f32).unwrap_or(0.0);
        let paint_ref = args.last().map(|v| v.as_ref()).unwrap_or(0);
        let (color, style, text_size, stroke_w) = self.paint_props(paint_ref);
        match name {
            "drawColor" => {
                let c = args.get(1).map(|v| v.as_int() as u32).unwrap_or(0xFF00_0000);
                self.draw_ops.push(DrawOp::Color(c));
            }
            "drawRect" => {
                let (x1, y1, x2, y2) = if args.len() >= 6 {
                    (f(1), f(2), f(3), f(4))
                } else if let Some(r) = args.get(1) {
                    self.rect_coords(r)
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };
                let (x1, y1) = tf(x1, y1);
                let (x2, y2) = tf(x2, y2);
                self.draw_ops.push(DrawOp::Rect {
                    x1, y1, x2, y2, color, style, stroke_width: stroke_w,
                });
            }
            "drawCircle" => {
                let (cx, cy) = tf(f(1), f(2));
                self.draw_ops.push(DrawOp::Circle {
                    cx, cy, r: f(3) * sx, color, style, stroke_width: stroke_w,
                });
            }
            "drawLine" => {
                let (x1, y1) = tf(f(1), f(2));
                let (x2, y2) = tf(f(3), f(4));
                self.draw_ops.push(DrawOp::Line { x1, y1, x2, y2, color, stroke_width: stroke_w });
            }
            "drawText" => {
                let text = args
                    .get(1)
                    .and_then(|v| self.string_text(v))
                    .unwrap_or("")
                    .to_string();
                let (x, y) = tf(f(2), f(3));
                self.draw_ops.push(DrawOp::Text { x, y, text, color, size: text_size * sy });
            }
            "drawBitmap" => {
                let bmp = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                let (bw, bh) = self
                    .obj(bmp)
                    .map(|o| {
                        (
                            o.fields.get("bmp:w").map(|v| v.as_int() as f32).unwrap_or(64.0),
                            o.fields.get("bmp:h").map(|v| v.as_int() as f32).unwrap_or(64.0),
                        )
                    })
                    .unwrap_or((64.0, 64.0));
                // (Bitmap, x, y, Paint) or (Bitmap, Rect, Rect, Paint).
                let (x, y, w, h) = if args.len() >= 4 && args.get(2).map(|v| v.as_ref()).unwrap_or(0) != 0
                    && matches!(args.get(2), Some(Value::Ref(_)))
                    && self.string_text(args.get(2).unwrap()).is_none()
                    && args.len() >= 5
                {
                    let (dx, dy, dr, db) = self.rect_coords(args.get(3).unwrap());
                    (dx, dy, dr - dx, db - dy)
                } else {
                    (f(2), f(3), bw, bh)
                };
                let (x, y) = tf(x, y);
                self.draw_ops.push(DrawOp::Bitmap {
                    x, y, w: w * sx, h: h * sy, color,
                });
            }
            "drawPath" => {
                let path_ref = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                let flat: Vec<f32> = self
                    .obj(path_ref)
                    .and_then(|o| o.elems.clone())
                    .unwrap_or_default()
                    .iter()
                    .map(|v| v.as_f32())
                    .collect();
                let mut pts = Vec::new();
                let mut i = 0;
                while i + 1 < flat.len() {
                    pts.push(tf(flat[i], flat[i + 1]));
                    i += 2;
                }
                if !pts.is_empty() {
                    self.draw_ops.push(DrawOp::Path { pts, color, style, stroke_width: stroke_w });
                }
            }
            "drawRoundRect" | "drawOval" => {
                let (x1, y1, x2, y2) = if args.len() >= 5 {
                    (f(1), f(2), f(3), f(4))
                } else if let Some(r) = args.get(1) {
                    self.rect_coords(r)
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };
                let (x1, y1) = tf(x1, y1);
                let (x2, y2) = tf(x2, y2);
                self.draw_ops.push(DrawOp::Rect {
                    x1, y1, x2, y2, color, style, stroke_width: stroke_w,
                });
            }
            "drawArc" => {
                let (x1, y1, x2, y2) = args
                    .get(1)
                    .map(|r| self.rect_coords(r))
                    .unwrap_or((0.0, 0.0, 0.0, 0.0));
                let (cx, cy) = tf((x1 + x2) / 2.0, (y1 + y2) / 2.0);
                self.draw_ops.push(DrawOp::Circle {
                    cx, cy, r: ((x2 - x1) / 2.0) * sx, color, style, stroke_width: stroke_w,
                });
            }
            "save" => {
                let n = match self.heap.get_mut(canvas as usize) {
                    Some(o) => {
                        let elems = o.elems.get_or_insert_with(Vec::new);
                        elems.extend([
                            Value::Float(tx),
                            Value::Float(ty),
                            Value::Float(sx),
                            Value::Float(sy),
                        ]);
                        elems.len() / 4
                    }
                    None => 0,
                };
                return Value::Int(n as i32);
            }
            "restore" => {
                if let Some(o) = self.heap.get_mut(canvas as usize) {
                    if let Some(elems) = o.elems.as_mut() {
                        elems.truncate(elems.len().saturating_sub(4));
                        let n = elems.len();
                        let vals: Vec<f32> = if n >= 4 {
                            elems[n - 4..].iter().map(|v| v.as_f32()).collect()
                        } else {
                            vec![0.0, 0.0, 1.0, 1.0]
                        };
                        o.fields.insert("canvas:tx".into(), Value::Float(vals[0]));
                        o.fields.insert("canvas:ty".into(), Value::Float(vals[1]));
                        o.fields.insert("canvas:sx".into(), Value::Float(vals[2]));
                        o.fields.insert("canvas:sy".into(), Value::Float(vals[3]));
                    }
                }
            }
            "translate" => {
                if let Some(o) = self.heap.get_mut(canvas as usize) {
                    o.fields.insert("canvas:tx".into(), Value::Float(tx + f(1) * sx));
                    o.fields.insert("canvas:ty".into(), Value::Float(ty + f(2) * sy));
                }
            }
            "scale" => {
                if let Some(o) = self.heap.get_mut(canvas as usize) {
                    o.fields.insert("canvas:sx".into(), Value::Float(sx * f(1)));
                    o.fields.insert(
                        "canvas:sy".into(),
                        Value::Float(sy * if args.len() > 2 { f(2) } else { f(1) }),
                    );
                }
            }
            "getWidth" => {
                let w = self
                    .heap
                    .get(canvas as usize)
                    .and_then(|o| o.fields.get("canvas:w"))
                    .map(|v| v.as_int())
                    .unwrap_or(0);
                return Value::Int(w);
            }
            "getHeight" => {
                let h = self
                    .heap
                    .get(canvas as usize)
                    .and_then(|o| o.fields.get("canvas:h"))
                    .map(|v| v.as_int())
                    .unwrap_or(0);
                return Value::Int(h);
            }
            _ => {}
        }
        Value::Void
    }

    pub fn record_paint_op(&mut self, name: &str, args: &[Value]) -> Value {
        let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
        if recv == 0 || self.obj(recv).is_none() {
            return Value::Void;
        }
        let set = |rt: &mut Runtime, key: &str, v: Value| {
            if let Some(o) = rt.heap.get_mut(recv as usize) {
                o.fields.insert(key.to_string(), v);
            }
        };
        match name {
            "<init>" => {
                // Paint(Paint copy) — copy modelled props from the source.
                if let Some(src) = args.get(1).map(|v| v.as_ref()) {
                    if src != 0 && src as usize != recv as usize {
                        let fields: Vec<(String, Value)> = self
                            .obj(src)
                            .map(|o| {
                                o.fields
                                    .iter()
                                    .filter(|(k, _)| k.starts_with("paint:"))
                                    .map(|(k, v)| (k.clone(), v.clone()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        if let Some(o) = self.heap.get_mut(recv as usize) {
                            for (k, v) in fields {
                                o.fields.insert(k, v);
                            }
                        }
                    }
                }
            }
            "setColor" => set(self, "paint:color", args.get(1).cloned().unwrap_or(Value::Int(-16_777_216))),
            "setARGB" => {
                let a = args.get(1).map(|v| v.as_int()).unwrap_or(255);
                let r = args.get(2).map(|v| v.as_int()).unwrap_or(0);
                let g = args.get(3).map(|v| v.as_int()).unwrap_or(0);
                let b = args.get(4).map(|v| v.as_int()).unwrap_or(0);
                set(self, "paint:color", Value::Int((a << 24) | (r << 16) | (g << 8) | b));
            }
            "setAlpha" => {
                let a = args.get(1).map(|v| v.as_int()).unwrap_or(255);
                let old = self
                    .heap
                    .get(recv as usize)
                    .and_then(|o| o.fields.get("paint:color"))
                    .map(|v| v.as_int())
                    .unwrap_or(-16_777_216);
                set(self, "paint:color", Value::Int((a << 24) | (old & 0x00FF_FFFF)));
            }
            "setStyle" => {
                let ord = args
                    .get(1)
                    .and_then(|v| self.obj(v.as_ref()))
                    .and_then(|o| {
                        o.value
                            .clone()
                            .or_else(|| o.elems.as_ref().and_then(|e| e.get(1).cloned()))
                    })
                    .map(|v| v.as_int())
                    .unwrap_or(0);
                set(self, "paint:style", Value::Int(ord));
            }
            "setTextSize" => set(
                self,
                "paint:textSize",
                Value::Float(args.get(1).map(val_f32).unwrap_or(14.0)),
            ),
            "setStrokeWidth" => set(
                self,
                "paint:strokeWidth",
                Value::Float(args.get(1).map(val_f32).unwrap_or(1.0)),
            ),
            _ => {}
        }
        Value::Void
    }

    /// MotionEvent accessors/obtain, shared by the builtin path (real
    /// framework class) and the dispatch override (APKs/tests that bundle
    /// a stub MotionEvent in their own DEX).
    pub fn motion_event_op(&mut self, name: &str, args: &[Value]) -> Value {
        let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
        let field = |rt: &Runtime, key: &str, def: Value| -> Value {
            rt.heap
                .get(recv as usize)
                .and_then(|o| o.fields.get(key))
                .cloned()
                .unwrap_or(def)
        };
        match name {
            "obtain" => {
                let src = args
                    .iter()
                    .find(|v| matches!(v, Value::Ref(r) if *r != 0))
                    .cloned();
                if args.len() == 1 {
                    if let Some(Value::Ref(s)) = src {
                        let h = self.new_holder("Landroid/view/MotionEvent;");
                        let fields = self
                            .obj(s)
                            .map(|o| o.fields.clone())
                            .unwrap_or_default();
                        if let Some(o) = self.heap.get_mut(h as usize) {
                            o.fields = fields;
                        }
                        return Value::Ref(h);
                    }
                }
                let h = self.new_holder("Landroid/view/MotionEvent;");
                let action = args.get(3).map(|v| v.as_int()).unwrap_or(0);
                let x = args.get(4).map(val_f32).unwrap_or(0.0);
                let y = args.get(5).map(val_f32).unwrap_or(0.0);
                let down = args.first().map(|v| v.as_long()).unwrap_or(0);
                if let Some(o) = self.heap.get_mut(h as usize) {
                    o.fields.insert("me:action".into(), Value::Int(action));
                    o.fields.insert("me:x".into(), Value::Float(x));
                    o.fields.insert("me:y".into(), Value::Float(y));
                    o.fields.insert("me:down".into(), Value::Long(down));
                }
                Value::Ref(h)
            }
            "getAction" | "getActionMasked" => field(self, "me:action", Value::Int(0)),
            "getX" => field(self, "me:x", Value::Float(0.0)),
            "getY" => field(self, "me:y", Value::Float(0.0)),
            "getDownTime" | "getEventTime" => field(self, "me:down", Value::Long(0)),
            "getPressure" => Value::Float(1.0),
            "getPointerCount" => Value::Int(1),
            _ => Value::Void,
        }
    }

    pub fn record_path_op(&mut self, name: &str, args: &[Value]) -> Value {
        let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
        if recv == 0 || self.obj(recv).is_none() {
            return Value::Void;
        }
        let f = |i: usize| args.get(i).map(val_f32).unwrap_or(0.0);
        let push_pts = |rt: &mut Runtime, pts: &[(f32, f32)]| {
            if let Some(o) = rt.heap.get_mut(recv as usize) {
                let elems = o.elems.get_or_insert_with(Vec::new);
                for (x, y) in pts {
                    elems.push(Value::Float(*x));
                    elems.push(Value::Float(*y));
                }
            }
        };
        match name {
            "moveTo" | "lineTo" => push_pts(self, &[(f(1), f(2))]),
            "quadTo" => push_pts(self, &[(f(1), f(2)), (f(3), f(4))]),
            "cubicTo" => push_pts(self, &[(f(1), f(2)), (f(3), f(4)), (f(5), f(6))]),
            "rMoveTo" | "rLineTo" => {
                let last: (f32, f32) = self
                    .obj(recv)
                    .and_then(|o| o.elems.clone())
                    .map(|e| {
                        let n = e.len();
                        if n >= 2 {
                            (e[n - 2].as_f32(), e[n - 1].as_f32())
                        } else {
                            (0.0, 0.0)
                        }
                    })
                    .unwrap_or((0.0, 0.0));
                push_pts(self, &[(last.0 + f(1), last.1 + f(2))]);
            }
            "addRect" => {
                let (x1, y1, x2, y2) = if args.len() >= 5 {
                    (f(1), f(2), f(3), f(4))
                } else if let Some(r) = args.get(1) {
                    self.rect_coords(r)
                } else {
                    (0.0, 0.0, 0.0, 0.0)
                };
                push_pts(self, &[(x1, y1), (x2, y1), (x2, y2), (x1, y2), (x1, y1)]);
            }
            "addCircle" => {
                let (cx, cy, r) = (f(1), f(2), f(3));
                push_pts(
                    self,
                    &[(cx - r, cy), (cx, cy - r), (cx + r, cy), (cx, cy + r), (cx - r, cy)],
                );
            }
            "reset" => {
                if let Some(o) = self.heap.get_mut(recv as usize) {
                    o.elems = Some(Vec::new());
                }
            }
            "close" => {
                let first: Option<(f32, f32)> = self.obj(recv).and_then(|o| {
                    o.elems.as_ref().and_then(|e| {
                        if e.len() >= 2 {
                            Some((e[0].as_f32(), e[1].as_f32()))
                        } else {
                            None
                        }
                    })
                });
                if let Some(p) = first {
                    push_pts(self, &[p]);
                }
            }
            _ => {}
        }
        Value::Void
    }

    fn run_runnable_slice(&mut self, r: u32, budget: u64) -> bool {
        let Some((dex, ci)) = self.obj(r).map(|o| (o.dex, o.class_idx)) else {
            return true;
        };
        let Some((d, enc, m)) = self.lookup(dex, ci, "run", None) else {
            return true;
        };
        if enc.code_off == 0 {
            return true;
        }
        self.step_deadline = STEPS.load(Ordering::Relaxed) + budget;
        let res = self.exec_resolved(d, enc, m, vec![Value::Ref(r)], 0);
        self.step_deadline = 0;
        !matches!(res, Err(Trap::Fatal(ref msg)) if msg == "__apknative_slice__")
    }

    fn call_view_slice(&mut self, view: u32, name: &str, sig: &str, args: Vec<Value>, budget: u64) -> Option<Value> {
        let (dex, ci) = self.obj(view).map(|o| (o.dex, o.class_idx))?;
        let (d, enc, m) = self.lookup(dex, ci, name, Some(sig))?;
        if enc.code_off == 0 {
            return None;
        }
        self.step_deadline = STEPS.load(Ordering::Relaxed) + budget;
        let res = self.exec_resolved(d, enc, m, args, 0);
        self.step_deadline = 0;
        match res {
            Ok(v) => Some(v),
            Err(Trap::Fatal(ref msg)) if msg == "__apknative_slice__" => None,
            Err(t) => {
                eprintln!("apknative: {name} failed: {}", self.trap_text(t));
                None
            }
        }
    }

    /// The view to draw/touch: the Activity's content view if it is a real
    /// View object, else the most recently allocated View-family object
    /// with an app-defined onDraw (custom game views allocate late).
    pub fn playable_view(&mut self) -> Option<u32> {
        if self.playable_view != 0 && self.obj(self.playable_view).is_some() {
            return Some(self.playable_view);
        }
        if self.activity != 0 {
            if let Some(v) = self
                .obj(self.activity)
                .and_then(|o| o.fields.get("activity:contentView"))
                .map(|v| v.as_ref())
                .filter(|&r| r != 0)
            {
                if self.is_instance_named(v, "Landroid/view/View;") {
                    self.playable_view = v;
                    return Some(v);
                }
            }
        }
        for idx in (0..self.heap.len()).rev() {
            let r = idx as u32;
            let Some(o) = self.obj(r) else { continue };
            if o.string.is_some() {
                continue;
            }
            if !self.is_instance_named(r, "Landroid/view/View;") {
                continue;
            }
            let (dex, ci) = (o.dex, o.class_idx);
            if let Some((_, enc, _)) = self.lookup(dex, ci, "onDraw", Some("(Landroid/graphics/Canvas;)V")) {
                if enc.code_off != 0 {
                    self.playable_view = r;
                    return Some(r);
                }
            }
            // GLSurfaceView with a captured renderer is also playable.
            if self
                .obj(r)
                .map(|o| o.fields.contains_key("gl:renderer"))
                .unwrap_or(false)
            {
                self.playable_view = r;
                return Some(r);
            }
        }
        None
    }

    fn collect_views(&self, root: u32) -> Vec<u32> {
        let mut out = Vec::new();
        let mut stack = vec![root];
        let mut seen = HashSet::new();
        while let Some(v) = stack.pop() {
            if v == 0 || !seen.insert(v) || out.len() >= 128 {
                continue;
            }
            out.push(v);
            if let Some(o) = self.obj(v) {
                if let Some(elems) = &o.elems {
                    for e in elems.iter().rev() {
                        let c = e.as_ref();
                        if c != 0 {
                            stack.push(c);
                        }
                    }
                }
            }
        }
        out
    }

    /// One game frame: pump Handler/Thread slices (bounded), then draw the
    /// view tree into the recording Canvas and return the ops. `budget` is
    /// interpreter steps per slice — game loops restart from their top on
    /// slice exhaustion (callee frames unwind), but heap state persists,
    /// so simulation still advances frame to frame.
    pub fn frame(&mut self, width: i32, height: i32, budget: u64) -> Vec<DrawOp> {
        self.frame_index += 1;
        // Handler queue (due runnables only).
        let mut guard = 0;
        while guard < 10_000 {
            let due = self
                .posted_runnables
                .front()
                .map(|(_, d)| *d <= self.frame_index)
                .unwrap_or(false);
            if !due {
                break;
            }
            let (r, _) = self.posted_runnables.pop_front().unwrap();
            guard += 1;
            if !self.run_runnable_slice(r, budget) {
                self.posted_runnables.push_front((r, self.frame_index));
                break;
            }
        }
        // Thread/Executor runnables: one slice each this frame.
        let mut n = self.spawned_runnables.len();
        while n > 0 {
            n -= 1;
            let Some(r) = self.spawned_runnables.pop_front() else {
                break;
            };
            if !self.run_runnable_slice(r, budget) {
                self.spawned_runnables.push_back(r);
            }
        }
        self.drain_queue();

        let Some(view) = self.playable_view() else {
            return Vec::new();
        };
        if let Some(o) = self.heap.get_mut(view as usize) {
            o.fields.insert("view:w".into(), Value::Int(width));
            o.fields.insert("view:h".into(), Value::Int(height));
        }
        // GLSurfaceView path: pump the renderer's callbacks.
        let renderer = self
            .obj(view)
            .and_then(|o| o.fields.get("gl:renderer"))
            .map(|v| v.as_ref())
            .filter(|&r| r != 0);
        if let Some(renderer) = renderer {
            let gl = self.new_holder("Landroid/opengl/GL10;");
            let cfg = self.new_holder("Landroid/opengl/EGLConfig;");
            if !self.gl_sized.contains(&view) {
                self.gl_sized.insert(view);
                self.call_view_slice(renderer, "onSurfaceCreated", "(Landroid/opengl/GL10;Landroid/opengl/EGLConfig;)V", vec![Value::Ref(renderer), Value::Ref(gl), Value::Ref(cfg)], budget);
                self.call_view_slice(renderer, "onSurfaceChanged", "(Landroid/opengl/GL10;II)V", vec![Value::Ref(renderer), Value::Ref(gl), Value::Int(width), Value::Int(height)], budget);
            }
            self.call_view_slice(renderer, "onDrawFrame", "(Landroid/opengl/GL10;)V", vec![Value::Ref(renderer), Value::Ref(gl)], budget);
            return std::mem::take(&mut self.draw_ops);
        }
        self.draw_ops.clear();
        let canvas = self.canvas_obj();
        if let Some(o) = self.heap.get_mut(canvas as usize) {
            o.fields.insert("canvas:w".into(), Value::Int(width));
            o.fields.insert("canvas:h".into(), Value::Int(height));
            o.fields.insert("canvas:tx".into(), Value::Float(0.0));
            o.fields.insert("canvas:ty".into(), Value::Float(0.0));
            o.fields.insert("canvas:sx".into(), Value::Float(1.0));
            o.fields.insert("canvas:sy".into(), Value::Float(1.0));
            o.elems = Some(Vec::new());
        }
        for v in self.collect_views(view) {
            if !self.sized_views.contains(&v) {
                self.sized_views.insert(v);
                let _ = self.call_view_slice(v, "onSizeChanged", "(IIII)V", vec![Value::Ref(v), Value::Int(width), Value::Int(height), Value::Int(0), Value::Int(0)], budget);
            }
            let _ = self.call_view_slice(v, "onDraw", "(Landroid/graphics/Canvas;)V", vec![Value::Ref(v), Value::Ref(canvas)], budget);
        }
        std::mem::take(&mut self.draw_ops)
    }

    /// Dispatch a touch (action: 0 down, 1 up, 2 move) to the playable
    /// view's onTouchEvent, falling back to performClick on down.
    pub fn dispatch_touch(&mut self, x: f32, y: f32, action: i32) -> bool {
        let Some(view) = self.playable_view() else {
            return false;
        };
        let ev = self.new_holder("Landroid/view/MotionEvent;");
        if let Some(o) = self.heap.get_mut(ev as usize) {
            o.fields.insert("me:action".into(), Value::Int(action));
            o.fields.insert("me:x".into(), Value::Float(x));
            o.fields.insert("me:y".into(), Value::Float(y));
            o.fields.insert("me:down".into(), Value::Long((self.frame_index * 16) as i64));
        }
        if let Some(v) = self.call_view_slice(view, "onTouchEvent", "(Landroid/view/MotionEvent;)Z", vec![Value::Ref(view), Value::Ref(ev)], 50_000) {
            if v.as_int() != 0 {
                return true;
            }
        }
        if action == 0 {
            let _ = self.call_view_slice(view, "performClick", "()V", vec![Value::Ref(view)], 50_000);
        }
        false
    }

    /// The APK's `assets/` tree, keyed by name inside it.
    pub fn set_assets(&mut self, assets: HashMap<String, Vec<u8>>) {
        self.assets = assets;
    }

    /// Where `Context.getFilesDir` points. Real apps persist here between
    /// launches, so a stable directory is the faithful model.
    pub fn set_data_dir(&mut self, dir: std::path::PathBuf) {
        self.data_dir = dir;
    }

    /// Allocate the process-wide sentinels that have to be single objects.
    ///
    /// `Empty` and `COROUTINE_SUSPENDED` are both compared by reference against
    /// whatever a call returned. A fresh object per call never compares equal to
    /// itself, so nothing is ever recognised and both paths silently do the
    /// wrong thing.
    fn boot_sentinels(&mut self) {
        if self.empty == 0 {
            self.empty = self.new_holder("Ljava/lang/Object;");
        }
        if self.suspended == 0 {
            self.suspended = self.new_holder("Ljava/lang/Object;");
        }
    }

    /// The first DEX file, for callers that just need to scan the app.
    pub fn primary(&self) -> &Dex {
        &self.dexes[0]
    }

    /// The DEX the currently-executing method belongs to.
    fn d(&self) -> &Dex {
        &self.dexes[self.cur]
    }

    /// Find a class by descriptor across every DEX file.
    ///
    /// A type can be *referenced* by a DEX that does not define it (`classes.dex`
    /// mentions `DiscoverEntryKt`, `classes3.dex` defines it). Preferring the
    /// first reference makes every cross-DEX static call look unresolvable, so
    /// the DEX that actually defines the class wins; references are the fallback.
    fn resolve_class_any(&self, descriptor: &str) -> Option<(usize, TypeIdx)> {
        if let Some(hit) = self.class_cache.borrow().get(descriptor) {
            return *hit;
        }
        let mut reference: Option<(usize, TypeIdx)> = None;
        for (i, dex) in self.dexes.iter().enumerate() {
            if let Some(pos) = dex
                .types
                .iter()
                .position(|&s| dex.string(s) == descriptor)
            {
                if dex.class_def(pos as TypeIdx).is_some() {
                    reference = Some((i, pos as TypeIdx));
                    break;
                }
                if reference.is_none() {
                    reference = Some((i, pos as TypeIdx));
                }
            }
        }
        self.class_cache
            .borrow_mut()
            .insert(descriptor.to_string(), reference);
        reference
    }

    // ---- heap helpers ----------------------------------------------------

    pub fn alloc(&mut self, class_idx: TypeIdx) -> u32 {
        self.heap.push(Object {
            dex: self.cur,
            class_idx,
            fields: HashMap::new(),
            string: None,
            elems: None,
            represents: None,
            value: None,
        });
        (self.heap.len() - 1) as u32
    }

    fn new_string(&mut self, s: &str) -> u32 {
        let ci = self.type_index_for("Ljava/lang/String;");
        let idx = self.alloc(ci);
        self.heap[idx as usize].string = Some(s.to_string());
        idx
    }

    fn new_array(&mut self, elem_class: TypeIdx, len: usize) -> u32 {
        let idx = self.alloc(elem_class);
        self.heap[idx as usize].elems = Some(vec![Value::Int(0); len]);
        idx
    }

    /// Allocate a collection whose payload lives in `elems`.
    fn new_holder(&mut self, descriptor: &str) -> u32 {
        // Allocate against the DEX that actually defines the class, not the
        // one that happens to be running. A type index means nothing outside
        // its own file, so a holder built for a class in another DEX ends up
        // with an index that names something else entirely -- which is why
        // the emitted node log came back reading "?" for every node.
        let (dexid, t) = self
            .resolve_class_any(descriptor)
            .unwrap_or_else(|| (self.cur, self.type_index_for(descriptor)));
        let saved = self.cur;
        self.cur = dexid;
        let idx = self.alloc(t);
        self.cur = saved;
        self.heap[idx as usize].elems = Some(Vec::new());
        idx
    }

    /// Invoke the `@Composable` content lambda that setContent was given.
    ///
    /// The lambda is a `Function2<Composer, Int, Unit>`. Rather than match on
    /// argument position -- which differs between `setContent` and its
    /// `$default` synthetic -- the receiver is located by its class, since
    /// only one argument is a Function2.
    fn compose_content(&mut self, args: &[Value]) -> Option<Value> {
        // The generated implementation declares a concrete
        // invoke(Composer, int) alongside an erased bridge, so call the
        // concrete one and skip the bridge's casts.
        const SIG: &str = "(Landroidx/compose/runtime/Composer;I)Ljava/lang/Object;";

        // Which argument is the content lambda is decided structurally, not
        // by position or name: in a real app it is a ComposableLambda, whose
        // class name says nothing about being a Function2. The one argument
        // that has an invoke(Composer, Int, Object) is it.
        let mut target: Option<(usize, TypeIdx, Value)> = None;
        for v in args.iter().skip(1) {
            let r = v.as_ref();
            if r == 0 {
                continue;
            }
            let Some(ci) = self.heap.get(r as usize).map(|o| o.class_idx) else {
                continue;
            };
            if ci == NO_INDEX {
                continue;
            }
            // A class index is only meaningful inside the DEX it came from,
            // and we do not know which file the object was allocated in, so
            // search them all. lookup validates the descriptor, so a wrong
            // file simply does not match.
            for dexid in 0..self.dexes.len() {
                if self.lookup(dexid, ci, "invoke", Some(SIG)).is_some() {
                    target = Some((dexid, ci, v.clone()));
                    break;
                }
            }
            if target.is_some() {
                break;
            }
        }
        let Some((dexid, ti, recv)) = target else {
            return Some(Value::Void);
        };

        let composer = self.new_holder("Landroidx/compose/runtime/Composer;");
        self.applier = self.new_holder("Landroidx/compose/runtime/Applier;");
        if self.thread == 0 {
            self.thread = self.new_holder("Ljava/lang/Thread;");
        }
        let saved = self.cur;
        self.cur = dexid;

        // A composable that throws is a real result: report it rather than
        // silently claiming the UI composed.
        let r = match self.lookup(self.cur, ti, "invoke", Some(SIG)) {
            Some((d, enc, m)) if enc.code_off != 0 => self
                // invoke is an instance method: receiver, Composer, changed.
                .exec(d, m, vec![recv, Value::Ref(composer), Value::Int(0)], 0)
                .map(|_| Value::Void),
            _ => Err("content lambda has no invoke".into()),
        };
        self.cur = saved;

        if let Err(e) = &r {
            eprintln!("apknative: composable failed: {e}");
        }

        // Composition has unwound, so anything a composable launched onto the
        // dispatcher is safe to run. Draining here rather than inside `dispatch`
        // is what stops a coroutine from composing in the middle of the
        // composition that started it.
        self.drain_queue();

        if !self.nodes.is_empty() {
            eprintln!("apknative: emitted {} nodes", self.nodes.len());
            for line in render_tree(&self.nodes, 0, 0) {
                eprintln!("  {line}");
            }
        }
        Some(r.unwrap_or(Value::Void))
    }

    /// The class the Compose compiler generates for a composable lambda.
    /// Found by scanning descriptors rather than hardcoded, so an app that
    /// ships a differently-named implementation still works.
    /// The class the Compose compiler generates for a composable lambda, and
    /// the DEX holding it.
    ///
    /// Both halves are needed together: a type index and a field index are only
    /// meaningful inside their own file, and this class lands in whichever DEX
    /// Compose shipped in, not the one the caller is running from.
    fn composable_lambda_class(&mut self) -> (usize, TypeIdx) {
        for (n, dex) in self.dexes.iter().enumerate() {
            if let Some(i) = dex
                .types
                .iter()
                .position(|&s| dex.string(s).ends_with("/ComposableLambdaImpl;"))
            {
                return (n, i as TypeIdx);
            }
        }
        (self.cur, self.type_index_for(
            "Landroidx/compose/runtime/internal/ComposableLambdaImpl;",
        ))
    }

    /// Name a singleton by its heap ref, learning it the first time it is seen.
    ///
    /// Compose hands out one shared object per node kind and per property
    /// setter, and the call site passes that object straight through. So the
    /// ref it holds is the identity, and recording the name against it on first
    /// sight names every later use for free.
    fn name_ref(&mut self, r: u32, name: &str) {
        if r != 0 {
            self.ref_names.entry(r).or_insert_with(|| name.to_string());
        }
    }

    /// The name recorded for a singleton ref, if it has been seen.
    fn ref_name(&self, r: u32) -> Option<&str> {
        self.ref_names.get(&r).map(|s| s.as_str())
    }

    /// Open a node. Called from `createNode` and `useNode`, both of which mean
    /// "a node starts here"; the difference is only where the kind came from.
    fn node_open(&mut self, kind: &str) {
        let idx = self.nodes.len();
        self.nodes.push(Node {
            kind: kind.to_string(),
            ..Default::default()
        });
        if let Some(&parent) = self.node_stack.last() {
            self.nodes[parent].children.push(idx);
        }
        self.node_stack.push(idx);
    }

    /// Close the innermost open node.
    fn node_close(&mut self) {
        self.node_stack.pop();
    }

    /// Record a property on the innermost open node.
    fn node_prop(&mut self, name: &str, value: &str) {
        if let Some(&idx) = self.node_stack.last() {
            self.nodes[idx].props.push((name.to_string(), value.to_string()));
        }
    }

    /// Compose's slot table. A `remember` reads the current slot and writes
    /// back the new value, so a Composer that answers every read with null can
    /// never remember anything -- and every value a composable depends on,
    /// including the ViewModelStoreOwner the Activity is supposed to provide,
    /// comes back null.
    ///
    /// Groups nest, so entering one saves the cursor and leaving restores it.
    /// Put a continuation on the run queue, unless we are already draining.
    ///
    /// The `queue_running` guard is the whole reason this is not a hang. A
    /// coroutine that resumes another while the queue is draining would
    /// otherwise be entered re-entrantly, and a coroutine that resumes itself
    /// would recurse until the stack budget killed it. Appending instead makes
    /// that a loop the drain terminates.
    fn enqueue(&mut self, t: Task) {
        let r = match t {
            Task::Start(r) | Task::Resume(r, _) => r,
        };
        if r == 0 {
            return;
        }
        self.queue.push_back(t);
    }

    /// Run queued coroutines until the queue drains or nothing more can run.
    ///
    /// Each entry is a suspend lambda to *start*. Starting is not resuming: the
    /// label is still 0, so the body runs from the top. A coroutine that
    /// suspends on the way enqueues nothing of its own -- whatever resumes it
    /// will do so by calling `resumeWith`, which enqueues a resume.
    ///
    /// Bounded by the step budget like everything else, because a real app has
    /// infinitely many things it would happily keep doing.
    fn drain_queue(&mut self) {
        if self.queue_running {
            return;
        }
        self.queue_running = true;
        let mut ran = 0usize;
        while let Some(e) = self.queue.pop_front() {
            ran += 1;
            if ran > 100_000 {
                break;
            }
            match e {
                Task::Start(block) => {
                    self.start_suspend_lambda(block);
                }
                Task::Resume(cont, value) => {
                    self.resume_continuation(cont, Value::Ref(value));
                }
            }
            if self.budget_exhausted() {
                break;
            }
        }
        self.queue_running = false;
        if trace_coroutine() {
            eprintln!("apknative: scheduler drained, {ran} coroutines ran");
        }
    }

    /// Whether the step budget is gone.
    fn budget_exhausted(&self) -> bool {
        STEPS.load(Ordering::Relaxed) >= max_steps()
    }

    /// Resume a continuation with a value: hand it to `resumeWith`, which sets
    /// the label and re-enters `invokeSuspend`.
    ///
    /// This is the entire coroutine transition. `label` is the state the state
    /// machine is parked at, and `resumeWith` is what reads it and jumps into
    /// the matching resume block.
    fn resume_continuation(&mut self, r: u32, result: Value) {
        let (dexid, class_idx) = match self.obj(r) {
            Some(o) => (o.dex, o.class_idx),
            None => return,
        };
        // `resumeWith` lives on BaseContinuationImpl. A bare Continuation with
        // no state machine behind it has nothing to re-enter.
        let Some((d, enc, m)) = self.lookup(dexid, class_idx, "resumeWith", None) else {
            return;
        };
        if trace_coroutine() {
            let who = self.dexes[d].class_name(class_idx).to_string();
            eprintln!("apknative: resume {}", lambda_name(&who));
        }
        let _ = self.exec_resolved(d, enc, m, vec![Value::Ref(r), result], 0);
    }

    /// Start a suspend lambda for the first time.
    ///
    /// Read off `BuildersKt__Builders_commonKt.launch` at 0x345074, which ends
    /// in `AbstractCoroutine.start(CoroutineStart, Object, Function2)`. Starting
    /// is *not* resuming: the state machine's label is still 0, so the first
    /// entry runs from the top. The block's own `invokeSuspend` is called with a
    /// Result wrapping Unit, not through `resumeWith`.
    ///
    /// Returns the continuation so a later resume can find it.
    fn start_suspend_lambda(&mut self, block: u32) -> Option<u32> {
        let (dexid, class_idx) = self.obj(block).map(|o| (o.dex, o.class_idx))?;
        let (d, enc, m) = self.lookup(dexid, class_idx, "invokeSuspend", None)?;
        if trace_coroutine() {
            let who = self.dexes[d].class_name(class_idx).to_string();
            eprintln!("apknative: start {}", lambda_name(&who));
        }
        // The state machine is itself the continuation: it implements
        // Continuation and is what `resumeWith` is later called on.
        let cont = block;
        let unit = self.unit();
        let r = self.exec_resolved(
            d,
            enc,
            m,
            vec![Value::Ref(cont), Value::Ref(unit)],
            0,
        );
        if let Err(e) = r {
            if trace_coroutine() {
                eprintln!("apknative: coroutine error: {e}");
            }
        }
        Some(cont)
    }

    /// `kotlin.Unit.INSTANCE`, stable per process. A coroutine that completes
    /// yields it, and the completion check compares it by reference.
    fn unit(&mut self) -> u32 {
        if let Some(&r) = self.services.get("__unit") {
            return r;
        }
        let r = self.new_holder("Lkotlin/Unit;");
        self.services.insert("__unit".into(), r);
        r
    }

    /// The one thread, created on first use and stable thereafter.
    /// `Thread.currentThread()`, `Looper.getThread()` and Compose's
    /// snapshot-owner checks must all see this same object.
    fn main_thread(&mut self) -> u32 {
        if self.thread == 0 {
            self.thread = self.new_holder("Ljava/lang/Thread;");
        }
        self.thread
    }

    /// A named dispatcher, stable per process.
    fn dispatcher(&mut self, name: &str) -> Value {
        let key = format!("__dispatcher:{name}");
        let r = match self.dispatchers.get(name) {
            Some(&r) => r,
            None => {
                let r = self.new_holder("Lkotlinx/coroutines/CoroutineDispatcher;");
                self.dispatchers.insert(name.to_string(), r);
                r
            }
        };
        let _ = key;
        Value::Ref(r)
    }

    /// Walk the chain of synthetic lambdas a composable's block is wrapped in,
    /// until a class name that is not `$$ExternalSyntheticLambda*` turns up.
    ///
    /// Compose wraps a composable lambda more than once before it reaches
    /// `composableLambdaInstance`, and the wrapper names say nothing. Bounded
    /// because the chain is data, and a cycle in a heap of our own making would
    /// otherwise hang the run.
    fn unwrap_lambda_name(&self, mut r: u32) -> Option<String> {
        for _ in 0..8 {
            let o = self.obj(r)?;
            let d = if o.dex < self.dexes.len() { o.dex } else { 0 };
            let name = self.dexes[d].class_name(o.class_idx).to_string();
            // A wrapper is either a synthetic lambda or another
            // ComposableLambdaImpl, because Compose nests composables and each
            // level is wrapped the same way. Neither names anything.
            let is_wrapper = name.contains("ExternalSyntheticLambda")
                || name.ends_with("ComposableLambdaImpl");
            if !is_wrapper {
                return Some(lambda_name(&name));
            }
            // One object field, which is the thing it wraps.
            r = o.fields.values().next()?.as_ref();
            if r == 0 {
                return None;
            }
        }
        None
    }

    /// The class name of an allocated object. A type index only means
    /// something alongside the DEX it came from.
    fn slot_push(&mut self, c: u32) {
        let idx = self.ensure_cell(c, "Landroidx/compose/runtime/Composer;");
        let cur = self.heap[idx as usize].value.clone().unwrap_or(Value::Int(0)).as_int();
        let mut stack = self.heap[idx as usize].elems.take().unwrap_or_default();
        // The slot values and the saved cursors share the vector, with the
        // cursors on the front.
        stack.insert(0, Value::Int(cur));
        self.heap[idx as usize].elems = Some(stack);
    }

    fn slot_pop(&mut self, c: u32) {
        let Some(o) = self.heap.get(c as usize) else { return };
        let Some(mut stack) = o.elems.clone() else { return };
        if stack.is_empty() {
            return;
        }
        let cur = stack.remove(0).as_int();
        self.heap[c as usize].elems = Some(stack);
        self.heap[c as usize].value = Some(Value::Int(cur));
    }

    /// Current slot's value without moving on.
    fn slot_peek(&mut self, c: u32) -> Value {
        let idx = self.ensure_cell(c, "Landroidx/compose/runtime/Composer;");
        let cur = self.heap[idx as usize].value.clone().unwrap_or(Value::Int(0)).as_int();
        let stack = self.heap[idx as usize].elems.clone().unwrap_or_default();
        // Slot values live past the saved cursors.
        stack
            .get(cur as usize + stack_depth(&stack))
            .cloned()
            .unwrap_or(Value::Ref(self.empty))
    }

    /// Write the current slot and move to the next one.
    fn slot_write(&mut self, c: u32, v: Value) {
        let idx = self.ensure_cell(c, "Landroidx/compose/runtime/Composer;");
        let cur = self.heap[idx as usize].value.clone().unwrap_or(Value::Int(0)).as_int();
        let mut stack = self.heap[idx as usize].elems.take().unwrap_or_default();
        let depth = stack_depth(&stack);
        while stack.len() <= depth + cur as usize {
            stack.push(Value::Ref(0));
        }
        stack[depth + cur as usize] = v;
        self.heap[idx as usize].elems = Some(stack);
        self.heap[idx as usize].value = Some(Value::Int(cur + 1));
    }

    /// The process-wide Application object, created on first use.
    fn application(&mut self) -> Value {
        if let Some(i) = self.services.get("__application") {
            return Value::Ref(*i);
        }
        let i = self.new_holder("Landroid/app/Application;");
        self.services.insert("__application".into(), i);
        Value::Ref(i)
    }

    /// A named system service. One object per name, process-wide.
    fn service(&mut self, descriptor: &str) -> Value {
        let key = format!("svc:{descriptor}");
        if let Some(i) = self.services.get(&key) {
            return Value::Ref(*i);
        }
        let i = self.new_holder(descriptor);
        self.services.insert(key, i);
        Value::Ref(i)
    }

    /// `getSystemService` takes a *name* like "layout_inflater" but callers
    /// then call methods on it, so it needs a class descriptor.
    fn service_descriptor(&mut self, name: &str) -> u32 {
        match name {
            "layout_inflater" => self.service("Landroid/view/LayoutInflater;").as_ref(),
            "window" => self.service("Landroid/view/WindowManager;").as_ref(),
            "activity_manager" | "window_manager" => {
                self.service("Landroid/app/ActivityManager;").as_ref()
            }
            "notification" => self.service("Landroid/app/NotificationManager;").as_ref(),
            "uimode" => self.service("Landroid/app/UiModeManager;").as_ref(),
            "accessibility" => self.service("Landroid/accessibilityservice/AccessibilityService;").as_ref(),
            "" => 0,
            other => self.service(&format!("Landroid/system/{other};")).as_ref(),
        }
    }

    /// `NullSurrogateKt.NULL`, the Symbol a StateFlow parks in place of a real
    /// null. Stable per process: it is compared by reference on every read.
    fn stateflow_null(&mut self) -> u32 {
        if let Some(&r) = self.services.get("__flow_null") {
            return r;
        }
        let r = self.new_holder("Lkotlinx/coroutines/internal/Symbol;");
        self.services.insert("__flow_null".into(), r);
        r
    }

    /// A StateFlow holding `initial`.
    fn state_flow(&mut self, initial: Value) -> u32 {
        self.new_cell("Lkotlinx/coroutines/flow/StateFlowImpl;", initial)
    }

    /// Read the single-value slot of an object, tolerating one that never got
    /// a payload attached.
    fn cell_value(&self, r: u32) -> Value {
        self.obj(r)
            .and_then(|o| o.value.clone())
            .unwrap_or(Value::Ref(0))
    }

    /// Write the single-value slot of an object, tolerating one that never got
    /// a payload attached.
    fn set_cell_value(&mut self, r: u32, v: Value) {
        if self.obj(r).is_some() {
            self.heap[r as usize].value = Some(v);
        }
    }

    /// Allocate a mutable single-value cell (boxed values, atomics).
    fn new_cell(&mut self, descriptor: &str, initial: Value) -> u32 {
        let t = self.type_index_for(descriptor);
        let idx = self.alloc(t);
        self.heap[idx as usize].elems = Some(Vec::new());
        self.heap[idx as usize].value = Some(initial);
        idx
    }

    pub fn new_class_object(&mut self, type_idx: TypeIdx) -> u32 {
        let cls_idx = self.type_index_for("Ljava/lang/Class;");
        let idx = self.alloc(cls_idx);
        self.heap[idx as usize].represents = Some(type_idx);
        idx
    }

    /// Java `equals` for the values collections actually compare: strings
    /// by content (a `HashSet<String>` built from one set of String objects
    /// and queried with another is the androidx.webkit feature list), boxed
    /// primitives by payload, everything else by identity.
    fn value_eq(&self, a: &Value, b: &Value) -> bool {
        if a == b {
            return true;
        }
        let (sa, sb) = (self.string_text(a), self.string_text(b));
        if sa.is_some() || sb.is_some() {
            return sa == sb;
        }
        if let (Value::Ref(x), Value::Ref(y)) = (a, b) {
            if let (Some(ox), Some(oy)) = (self.obj(*x), self.obj(*y)) {
                let cx = self.dexes[ox.dex].class_name(ox.class_idx).to_string();
                let cy = self.dexes[oy.dex].class_name(oy.class_idx).to_string();
                let boxed = matches!(
                    cx.rsplit('.').next(),
                    Some(
                        "Integer"
                            | "Long"
                            | "Boolean"
                            | "Character"
                            | "Byte"
                            | "Short"
                            | "Double"
                            | "Float"
                    )
                );
                if boxed && cx == cy {
                    return ox.value.is_some() && ox.value == oy.value;
                }
            }
        }
        false
    }

    fn string_text(&self, v: &Value) -> Option<&str> {
        match v {
            // A reference the heap doesn't actually contain means the code
            // dereferenced something we never allocated (e.g. a stubbed-out
            // framework call). Treat it as absent rather than panicking.
            Value::Ref(r) if *r != 0 && (*r as usize) < self.heap.len() => {
                self.heap[*r as usize].string.as_deref()
            }
            _ => None,
        }
    }

    pub fn type_index_for(&self, descriptor: &str) -> TypeIdx {
        let cur = self.cur;
        {
            let cache = self.type_cache.borrow();
            if let Some(by_dex) = cache.get(cur) {
                if let Some(&hit) = by_dex.get(descriptor) {
                    return hit;
                }
            }
        }
        let hit = self
            .d()
            .types
            .iter()
            .position(|&s| self.d().string(s) == descriptor)
            .map(|i| i as TypeIdx)
            .unwrap_or(NO_INDEX);
        let mut cache = self.type_cache.borrow_mut();
        while cache.len() <= cur {
            cache.push(HashMap::new());
        }
        cache[cur].insert(descriptor.to_string(), hit);
        hit
    }

    fn find_field(&self, class_desc: &str, name: &str) -> Option<FieldIdx> {
        let cur = self.cur;
        {
            let cache = self.field_cache.borrow();
            if let Some(by_dex) = cache.get(cur) {
                if let Some(by_class) = by_dex.get(class_desc) {
                    if let Some(&hit) = by_class.get(name) {
                        return hit;
                    }
                }
            }
        }
        let hit = self
            .d()
            .fields
            .iter()
            .position(|f| {
                self.d().type_name(f.class as TypeIdx) == class_desc
                    && self.d().string(f.name) == name
            })
            .map(|i| i as FieldIdx);
        let mut cache = self.field_cache.borrow_mut();
        while cache.len() <= cur {
            cache.push(HashMap::new());
        }
        cache[cur]
            .entry(class_desc.to_string())
            .or_default()
            .insert(name.to_string(), hit);
        hit
    }

    fn field_key(&self, fidx: FieldIdx) -> String {
        let cur = self.cur;
        {
            let cache = self.field_key_cache.borrow();
            if let Some(by_dex) = cache.get(cur) {
                if let Some(hit) = by_dex.get(&fidx) {
                    return hit.clone();
                }
            }
        }
        let f = &self.d().fields[fidx as usize];
        let key = format!(
            "{}:{}",
            self.d().type_name(f.class as TypeIdx),
            self.d().string(f.name)
        );
        let mut cache = self.field_key_cache.borrow_mut();
        while cache.len() <= cur {
            cache.push(HashMap::new());
        }
        cache[cur].insert(fidx, key.clone());
        key
    }

    /// Run a class's `<clinit>` the first time the class is touched, the way
    /// ART does on first active use. A class currently initializing is not
    /// re-entered: its own statics read as defaults until its `sput`s land.
    fn ensure_clinit(&mut self, dex_id: usize, class_idx: TypeIdx, depth: usize) {
        if class_idx == NO_INDEX || depth > MAX_DEPTH {
            return;
        }
        // Fast path first: a class already touched in this DEX needs no scan.
        let raw = (dex_id, class_idx);
        if self.classes_initialized.contains(&raw) || self.classes_initializing.contains(&raw) {
            return;
        }
        // Prefer the DEX that defines the class over one that merely names it.
        let (dex_id, class_idx) = match self.resolve_class_any(
            self.dexes[dex_id].type_name(class_idx),
        ) {
            Some(pair) => pair,
            None => (dex_id, class_idx),
        };
        let key = (dex_id, class_idx);
        if self.classes_initialized.contains(&key) || self.classes_initializing.contains(&key) {
            self.classes_initialized.insert(raw);
            return;
        }
        self.classes_initialized.insert(key);
        self.classes_initialized.insert(raw);
        let Some((d, enc, m)) = self.lookup(dex_id, class_idx, "<clinit>", None) else {
            return;
        };
        // `<clinit>` is never inherited. `lookup` walks superclasses, so
        // initializing a subclass would otherwise run the superclass's
        // initializer again -- rebuilding its statics from scratch and
        // wiping whatever the app had accumulated in them.
        let declaring = self.dexes[d].methods[m as usize].class as TypeIdx;
        if self.dexes[d].class_name(declaring) != self.dexes[dex_id].class_name(class_idx) {
            return;
        }
        if enc.code_off == 0 {
            return;
        }
        self.classes_initializing.insert(key);
        if let Err(t) = self.exec_resolved(d, enc, m, Vec::new(), depth + 1) {
            // A failed <clinit> is swallowed on purpose -- the class is
            // half-built either way and the app must keep running -- but
            // silence turns "a static set is mysteriously empty" into a
            // mystery. Say so when tracing.
            if tracing() {
                let what = match &t {
                    Trap::Fatal(m) => m.clone(),
                    Trap::Throw(v) => format!("uncaught {}", self.exception_text(v)),
                };
                eprintln!(
                    "<clinit> failed for {}: {what}",
                    self.dexes[dex_id].class_name(class_idx)
                );
            }
        }
        self.classes_initializing.remove(&key);
    }

    /// Allocate the shimmed core objects and bind the static fields that point
    /// at them, so `getstatic System.out` resolves to a real object.
    fn boot(&mut self) {
        // Must exist before any Composer does, and before any coroutine runs: a
        // fresh slot reads as Empty, and a suspension returns
        // COROUTINE_SUSPENDED. Both are compared by reference, so both have to
        // be the same object every time.
        self.boot_sentinels();
        self.system_out = self.alloc(self.type_index_for("Ljava/io/PrintStream;"));
        let out = Value::Ref(self.system_out);
        if let Some(f) = self.find_field("Ljava/lang/System;", "out") {
            let k = self.field_key(f);
            self.statics.insert(k, out.clone());
        }
        if let Some(f) = self.find_field("Ljava/lang/System;", "err") {
            let k = self.field_key(f);
            self.statics.insert(k, out);
        }

        // android.os.Build describes the device. Apps branch on it and some
        // null-check it immediately, so answer as a real device would.
        for (name, value) in [
            ("MANUFACTURER", "Google"),
            ("BRAND", "google"),
            ("MODEL", "Pixel 7"),
            ("DEVICE", "panther"),
            ("PRODUCT", "panther"),
            ("HARDWARE", "panther"),
            (
                "FINGERPRINT",
                "google/panther/panther:14/UQ1A.240205.004/11269751:user/release-keys",
            ),
        ] {
            if let Some(f) = self.find_field("Landroid/os/Build;", name) {
                let s = self.new_string(value);
                let k = self.field_key(f);
                self.statics.insert(k, Value::Ref(s));
            }
        }
        // Build.VERSION.SDK_INT -- apps branch on the API level everywhere.
        if let Some(f) = self.find_field("Landroid/os/Build$VERSION;", "SDK_INT") {
            let k = self.field_key(f);
            self.statics.insert(k, Value::Int(34));
        }
        if let Some(f) = self.find_field("Landroid/os/Build$VERSION;", "RELEASE") {
            let s = self.new_string("14");
            let k = self.field_key(f);
            self.statics.insert(k, Value::Ref(s));
        }
    }

    // ---- entry point -----------------------------------------------------

    /// Find a `public static void main(String[])` to run.
    pub fn find_main(&self) -> Option<(TypeIdx, MethodIdx)> {
        for class in &self.d().classes {
            let data = match self.d().class_data(class.class_data_off) {
                Ok(d) => d,
                Err(_) => continue,
            };
            for em in &data.direct_methods {
                let mid = &self.d().methods[em.method_idx as usize];
                if self.d().string(mid.name) != "main" {
                    continue;
                }
                if em.access_flags & ACC_STATIC == 0 {
                    continue;
                }
                if let Some(p) = self.d().proto(mid.proto) {
                    let ret_void = self.d().type_name(p.ret) == "V";
                    let one_arg = p.params.len() == 1
                        && self.d().type_name(p.params[0]) == "[Ljava/lang/String;";
                    if ret_void && one_arg {
                        return Some((class.class_idx, em.method_idx));
                    }
                }
            }
        }
        None
    }

    pub fn run_main(&mut self) -> Result<(), String> {
        let (class_idx, method_idx) =
            self.find_main().ok_or("no `main(String[])` found in this APK's DEX")?;

        // Boot the shimmed core classes so instance/static reads resolve.
        self.boot();
        let args_ref = self.new_array(self.type_index_for("Ljava/lang/String;"), 0);
        let argv = self.new_array(self.type_index_for("Ljava/lang/String;"), 1);
        self.heap[argv as usize].elems.as_mut().unwrap()[0] = Value::Ref(args_ref);

        println!("apknative: running {}", self.d().class_name(class_idx));
        println!("--- program output ---");
        match self.exec(self.cur, method_idx, vec![Value::Ref(argv)], 0) {
            Ok(_) => {}
            Err(t) => return Err(self.trap_text(t)),
        }
        println!("--- end ---");
        Ok(())
    }

    /// Flatten a trap for the CLI boundary: an uncaught exception becomes the
    /// same one-line report Android would put in logcat.
    fn trap_text(&self, t: Trap) -> String {
        match t {
            Trap::Fatal(m) => m,
            Trap::Throw(v) => format!("uncaught {}", self.exception_text(&v)),
        }
    }

    /// Start an app the way Android does: instantiate the Activity class and call
/// its `onCreate(Bundle)`. Unlike a `main`, this exercises the real framework
/// entry path.
pub fn run_activity(&mut self, class_name: &str) -> Result<(), String> {
    self.boot();
        // The Activity may live in any DEX file, and so may its superclasses,
        // so resolve across all of them and make that file the current one.
        let (dex_id, type_idx) = self
            .resolve_class_any(&Self::descriptor(class_name))
            .ok_or_else(|| format!("class {class_name} is not defined in any DEX file"))?;
        let saved = self.cur;
        self.cur = dex_id;

    println!("apknative: instantiating {class_name}");
    println!("--- program output ---");

    // Allocate the Activity instance, then run its constructor and onCreate.
    let obj = self.alloc(type_idx);
    self.activity = obj;

    // Run the superclass constructor first, as the runtime would.
    if let Some((d, enc, m)) = self.lookup(self.cur, type_idx, "<init>", None) {
        if enc.code_off != 0 {
            let ins = self
                .d()
                .proto(self.d().methods[m as usize].proto)
                .map(|p| p.params.len() + 1) // + receiver
                .unwrap_or(1);
            // Slot 0 is `this`; remaining arguments are all null for now.
            let mut args: Vec<Value> = vec![Value::Void; ins];
            args[0] = Value::Ref(obj);
            if let Err(t) = self.exec(d, m, args, 0) {
                return Err(self.trap_text(t));
            }
        }
    }

    // Android drives an Activity through a fixed lifecycle. onCreate is the
    // only one with a body we can execute; the rest are stubbed overrides, but
    // calling them keeps the app's own onStart/onResume logic running.
    for phase in ["onCreate", "onStart", "onResume"] {
        match self.lookup(self.cur, type_idx, phase, None) {
        Some((d, enc, m)) if enc.code_off != 0 => {
            let params = self
                .d()
                .proto(self.d().methods[m as usize].proto)
                .map(|p| p.params.len() + 1) // + receiver
                .unwrap_or(1);
            let mut args: Vec<Value> = vec![Value::Void; params];
            args[0] = Value::Ref(obj);
            if let Err(t) = self.exec(d, m, args, 0) {
                return Err(self.trap_text(t));
            }
        }
        _ => {}
        }
    }
    self.cur = saved;
    println!("--- end ---");
    Ok(())
}

    /// Invoke an arbitrary static method directly (`--entry`).
    pub fn run_entry(&mut self, method_idx: MethodIdx) -> Result<(), String> {
        self.boot();
        let class_idx = self.class_of_method(method_idx);
        let mname = self.d().string(self.d().methods[method_idx as usize].name).to_string();

        println!(
            "apknative: running {}.{}()",
            self.d().class_name(class_idx),
            mname
        );
        println!("--- program output ---");

        // M1 doesn't marshal real command-line arguments; hand each parameter
        // a type-appropriate empty value so the callee still gets a frame.
        let argc = self
            .d()
            .proto(self.d().methods[method_idx as usize].proto)
            .map(|p| p.params.len())
            .unwrap_or(0);
        let args: Vec<Value> = (0..argc).map(|_| Value::Ref(0)).collect();
        match self.exec(self.cur, method_idx, args, 0) {
            Ok(_) => {}
            Err(t) => return Err(self.trap_text(t)),
        }
        println!("--- end ---");
        Ok(())
    }

    // ---- method resolution ----------------------------------------------


    /// Walk the class then its superclasses looking for `name`.
    ///
    /// When `sig` is given the method must also match it exactly. Kotlin emits
    /// overloads that differ only in primitive types — `coerceAtLeast(I, I)`
    /// and `coerceAtLeast(D, D)` both take two parameters — so arity alone
    /// picks the wrong one.
    fn lookup(
        &self,
        dex_id: usize,
        class_idx: TypeIdx,
        name: &str,
        sig: Option<&str>,
    ) -> Option<(usize, EncodedMethod, MethodIdx)> {
        let mut cur_dex = dex_id;
        let mut cur = class_idx;
        // Remembered across the whole walk: a name-only match is a last resort,
        // and must not win over an exact match found on a superclass.
        let mut fallback: Option<(usize, EncodedMethod, MethodIdx)> = None;
        // Guard against malformed or cyclic hierarchies.
        for _ in 0..64 {
            if cur == NO_INDEX || cur as usize >= self.dexes[cur_dex].types.len() {
                return fallback;
            }
            let dex = &self.dexes[cur_dex];
            let cd = match dex.class_def(cur) {
                Some(cd) => cd,
                None => {
                    // Referenced here, defined elsewhere: hop to the definition.
                    let desc = dex.type_name(cur).to_string();
                    match self.resolve_class_any(&desc) {
                        Some((d2, t2)) if d2 != cur_dex || t2 != cur => {
                            cur_dex = d2;
                            cur = t2;
                            continue;
                        }
                        _ => return fallback,
                    }
                }
            };

            if let Ok(data) = dex.class_data(cd.class_data_off) {
                for em in data.direct_methods.iter().chain(data.virtual_methods.iter()) {
                    let mid = &dex.methods[em.method_idx as usize];
                    if dex.string(mid.name) != name {
                        continue;
                    }
                    match sig {
                        Some(s) => {
                            if self.sig_in_dex(cur_dex, mid) == s {
                                return Some((cur_dex, em.clone(), em.method_idx));
                            }
                            if fallback.is_none() {
                                fallback = Some((cur_dex, em.clone(), em.method_idx));
                            }
                        }
                        None => return Some((cur_dex, em.clone(), em.method_idx)),
                    }
                }
            }

            // Move to the superclass, which may live in a different DEX file.
            let sup = cd.superclass_idx;
            if sup == NO_INDEX {
                return fallback;
            }
            if dex.class_def(sup).is_some() {
                cur = sup;
                continue;
            }
            let desc = dex.type_name(sup).to_string();
            match self.resolve_class_any(&desc) {
                Some((d2, t2)) => {
                    cur_dex = d2;
                    cur = t2;
                }
                None => return fallback,
            }
        }
        fallback
    }

    fn sig_in(&self, mid: &MethodId) -> String {
        self.sig_in_dex(self.cur, mid)
    }

    /// Render a method's signature in one DEX's index space. Method/proto/type
    /// indices are meaningless outside their own file, so reading a classes3
    /// method through classes.dex's tables invents a signature that never
    /// matches -- which is how every cross-DEX call fell through to a shim.
    fn sig_in_dex(&self, dex_id: usize, mid: &MethodId) -> String {
        let dex = &self.dexes[dex_id];
        let params: Vec<&str> = dex
            .proto(mid.proto)
            .map(|p| p.params.iter().map(|&t| dex.type_name(t)).collect())
            .unwrap_or_default();
        format!(
            "{}({}){}",
            dex.string(mid.name),
            params.join(", "),
            dex.return_type(mid)
        )
    }


    /// Whether this DEX defines the named class (dotted form).
pub fn has_class(&self, name: &str) -> bool {
        self.resolve_class_any(&Self::descriptor(name)).is_some()
    }

    /// Build a DEX type descriptor from a dotted class name.
    fn descriptor(dotted: &str) -> String {
        format!("L{};", dotted.replace('.', "/"))
    }

    fn class_of_method(&self, method_idx: MethodIdx) -> TypeIdx {
        self.d().methods[method_idx as usize].class as TypeIdx
    }

    // ---- execution -------------------------------------------------------

    pub fn exec(
        &mut self,
        dex_id: usize,
        method_idx: MethodIdx,
        args: Vec<Value>,
        depth: usize,
    ) -> Result<Value, Trap> {
        if depth > MAX_DEPTH {
            return Err("call stack depth exceeded".into());
        }
        let saved = self.cur;
        self.cur = dex_id;

        let site = &self.d().methods[method_idx as usize];
        let class_idx = site.class as TypeIdx;
        let mname = self.d().string(site.name).to_string();
        // Resolve on the call site's own signature, so a name-only match can't
        // pick a sibling overload such as coerceAtLeast(D, D).
        let sig = self.sig_in(site);

        let result = match self.lookup(dex_id, class_idx, &mname, Some(&sig)) {
            Some((d, enc, m)) => self.exec_resolved(d, enc, m, args, depth),
            // A method_id names a class that need not be *defined* in the same
            // file. A static call across DEX boundaries is routine -- an
            // Activity in classes2.dex calling into a UI class in classes.dex
            // -- and the index alone cannot tell us that, so ask by descriptor
            // when the local file has nothing.
            None => {
                // class_name is dotted; resolve_class_any wants a descriptor.
                let desc = Self::descriptor(&self.d().class_name(class_idx));
                match self
                    .resolve_class_any(&desc)
                    .and_then(|(d2, t2)| self.lookup(d2, t2, &mname, Some(&sig)))
                {
                    Some((d, enc, m)) => self.exec_resolved(d, enc, m, args, depth),
                    None => self.builtin(method_idx, args),
                }
            }
        };
        self.cur = saved;
        result
    }

    /// Execute an already-resolved method. Callers that resolved with an arity
    /// constraint come through here so the method chosen at the call site is
    /// the one that actually runs.
    fn exec_resolved(
        &mut self,
        dex_id: usize,
        enc: EncodedMethod,
        method_idx: MethodIdx,
        args: Vec<Value>,
        depth: usize,
    ) -> Result<Value, Trap> {
        let saved = self.cur;
        self.cur = dex_id;

        // Composable bodies are the frontier. Every composable is an
        // `invoke(Composer, int)`, and `invoke-interface` dispatches straight
        // here rather than through `exec`, so this is the only place that sees
        // all of them. The last body entered before the tree stops is where the
        // composition bailed.
        let (own_class, own_name, own_params, own_static) = {
            let m = &self.d().methods[method_idx as usize];
            let params: Vec<String> = self
                .d()
                .proto(m.proto)
                .map(|p| p.params.iter().map(|&t| self.d().type_name(t).to_string()).collect())
                .unwrap_or_default();
            (
                m.class as TypeIdx,
                self.d().string(m.name).to_string(),
                params,
                enc.access_flags & ACC_STATIC != 0,
            )
        };
        let args = Self::normalize_wide_args(args, &own_params, !own_static);
        let mid = &self.d().methods[method_idx as usize];
        let is_composable = trace_composable()
            && self.d().string(mid.name) == "invoke"
            && {
                let p: Vec<String> = self
                    .d()
                    .proto(mid.proto)
                    .map(|p| {
                        p.params
                            .iter()
                            .map(|&t| self.d().type_name(t).to_string())
                            .collect()
                    })
                    .unwrap_or_default();
                p.first().map(|s| s == "Landroidx/compose/runtime/Composer;").unwrap_or(false)
            };
        if is_composable {
            // The object is typed as the interface, so its class name reads
            // `ComposableLambdaImpl` for every composable. The name recorded
            // when it was built -- from the `_block` it holds -- is the real one.
            let who = args
                .first()
                .map(|v| v.as_ref())
                .and_then(|r| {
                    self.ref_name(r)
                        .map(|s| s.to_string())
                        .or_else(|| self.unwrap_lambda_name(r))
                })
                .unwrap_or_else(|| {
                    let c = self.d().class_name(mid.class as TypeIdx).to_string();
                    lambda_name(&c)
                });
            eprintln!(
                "{}{}> nodes={}",
                "  ".repeat(depth),
                who,
                self.node_stack.len()
            );
        }

        if own_name != "<clinit>" {
            self.ensure_clinit(dex_id, own_class, depth);
            self.cur = dex_id;
        }

        let r = if let Some(re) = trace_method_match() {
            let site = &self.d().methods[method_idx as usize];
            let full = format!(
                "{}.{}",
                self.d().class_name(site.class as TypeIdx),
                self.d().string(site.name)
            );
            if re.is_match(&full) {
                eprintln!("apknative: {} @{}", full, depth);
            }
            self.exec_body(enc, method_idx, args, depth)
        } else {
            self.exec_body(enc, method_idx, args, depth)
        };
        if is_composable {
            match &r {
                Ok(_) => eprintln!("{}< ok", "  ".repeat(depth)),
                Err(e) => eprintln!("{}< ERR {e}", "  ".repeat(depth)),
            }
        }
        self.cur = saved;
        r
    }

    /// Interpret one method's bytecode, recording the frame around it so
    /// stack traces and null-check diagnostics can name the method.
    fn exec_body(
        &mut self,
        enc: EncodedMethod,
        method_idx: MethodIdx,
        args: Vec<Value>,
        depth: usize,
    ) -> Result<Value, Trap> {
        if enc.code_off == 0 {
            return self.builtin(method_idx, args);
        }
        self.frames.push((self.cur, method_idx));
        let r = self.exec_body_inner(enc, method_idx, args, depth);
        self.frames.pop();
        r
    }

    fn exec_body_inner(
        &mut self,
        enc: EncodedMethod,
        method_idx: MethodIdx,
        args: Vec<Value>,
        depth: usize,
    ) -> Result<Value, Trap> {
        if enc.code_off == 0 {
            return self.builtin(method_idx, args);
        }
        let class_idx = self.class_of_method(method_idx);
        let mname = self.d().string(self.d().methods[method_idx as usize].name).to_string();
        let code = self.d().code_item(enc.code_off)?;
        let is_static = enc.access_flags & ACC_STATIC != 0;

        let mut regs: Vec<Value> = vec![Value::Void; code.registers_size as usize];

        // Callee params live in the *last* `ins_size` registers.
        let want = code.ins_size as usize;
        let base = code.registers_size as usize - want;
        // Lay arguments out in the frame. `ins_size` counts 32-bit words, so a
        // long or double parameter occupies two consecutive registers while the
        // caller passes it as a single value (normalized in dispatch).
        let param_types: Vec<String> = self
            .d()
            .proto(self.d().methods[enc.method_idx as usize].proto)
            .map(|p| {
                p.params
                    .iter()
                    .map(|&t| self.d().type_name(t).to_string())
                    .collect()
            })
            .unwrap_or_default();
        let supplied = param_types.len() + usize::from(!is_static);
        if args.len() < supplied {
            return Err(Trap::Fatal(format!(
                "{}: resolved to {}.{}({}) needing {} args, call supplied {}",
                mname,
                self.d().class_name(class_idx),
                mname,
                param_types.join(", "),
                supplied,
                args.len()
            )));
        }

        let mut arg_i = 0usize;
        let mut slot = 0usize;
        if !is_static {
            if let Some(v) = args.first() {
                regs[base] = v.clone();
            }
            arg_i = 1;
            slot = 1;
        }
        for t in &param_types {
            if slot >= want {
                break;
            }
            if let Some(v) = args.get(arg_i) {
                regs[base + slot] = v.clone();
            }
            if t == "J" || t == "D" {
                regs[base + slot + 1] = Value::Void;
                slot += 2;
            } else {
                slot += 1;
            }
            arg_i += 1;
        }
        if arg_i > args.len() {
            return Err(Trap::Fatal(format!(
                "{mname}: needs {arg_i} argument(s), call supplied {}",
                args.len()
            )));
        }

        let insns = &code.insns;
        let mut pc: usize = 0;
        // Holds the most recent call's result so `move-result` can pick it up,
        // which matters when d8 picks a different register for the pair.
        let mut pending: Value = Value::Void;
        // The exception waiting at a handler, read by `move-exception`.
        let mut pending_exception: Option<Value> = None;

        // Convenience accessors. `unit` is the current 16-bit code unit.
        macro_rules! reg {
            // Out-of-range indices degrade to Void instead of aborting; a
            // desynchronised stream should not take the whole process down.
            ($i:expr) => {
                regs.get($i).cloned().unwrap_or(Value::Void)
            };
        }
        macro_rules! setreg {
            ($i:expr, $v:expr) => {
                if $i < regs.len() {
                    regs[$i] = $v
                }
            };
        }
        // An invoke can throw. Before letting the exception leave this frame,
        // check the try table at the call site: a matching handler resumes
        // execution there with the exception parked for `move-exception`.
        macro_rules! invoke {
            ($call:expr) => {
                match $call {
                    Ok(v) => pending = v,
                    Err(Trap::Throw(e)) => match self.find_handler(&code, pc, &e) {
                        Some(addr) => {
                            pending_exception = Some(e);
                            pc = addr;
                            continue;
                        }
                        None => return Err(Trap::Throw(e)),
                    },
                    Err(f) => return Err(f),
                }
            };
        }

        while pc < insns.len() {
            let step_no = STEPS.fetch_add(1, Ordering::Relaxed);
            if self.step_deadline != 0 && step_no >= self.step_deadline {
                return Err(Trap::Fatal("__apknative_slice__".into()));
            }
            if step_no >= max_steps() {
                return Err(Trap::Fatal(format!(
                    "step budget exhausted ({}); the app is waiting on a frame \
                     clock that does not exist",
                    max_steps()
                )));
            }
            let unit = insns[pc];
            let op = (unit & 0xff) as u8;
            let aa = ((unit >> 8) & 0xff) as usize;
            let mut next = pc + insn_width(op);

            if tracing() {
                eprintln!("[{}.{}] pc={pc} op=0x{op:02x} aa={aa}", self.d().class_name(class_idx), mname);
            }

            match op {
                0x00 => {} // nop

                // ---- moves ----
                0x01 => {
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    setreg!(a, reg!(b));
                }
                0x04 => {
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    setreg!(a, reg!(b));
                }
                0x07 => {
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    setreg!(a, reg!(b));
                }
                0x02 | 0x05 | 0x08 => {
                    setreg!(aa, reg!(insns[pc + 1] as usize));
                }
                0x03 | 0x06 | 0x09 => {
                    // move/16, move-wide/16, move-object/16 (32x)
                    setreg!(insns[pc + 1] as usize, reg!(insns[pc + 2] as usize));
                }
                0x0a | 0x0b => setreg!(aa, pending.clone()), // move-result[-wide]
                0x0c => setreg!(aa, pending.clone()), // move-result-object
                0x0d => setreg!(aa, pending_exception.take().unwrap_or(Value::Void)), // move-exception

                // ---- returns ----
                0x0e => return Ok(Value::Void), // return-void
                0x0f => return Ok(reg!(aa)),
                0x10 => return Ok(reg!(aa)),
                0x11 => return Ok(reg!(aa)),

                // ---- constants ----
                0x12 => {
                    // const/4 (11n): layout is `B|A|op`, so the destination
                    // is the low nibble of byte 1 and B is the literal.
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as i32;
                    let lit = if b > 7 { b - 16 } else { b };
                    setreg!(a, Value::Int(lit));
                }
                0x13 => setreg!(aa, Value::Int(insns[pc + 1] as i16 as i32)),
                0x14 => {
                    let lit = insns[pc + 1] as u32 | ((insns[pc + 2] as u32) << 16);
                    setreg!(aa, Value::Int(lit as i32));
                }
                0x15 => {
                    let lit = ((insns[pc + 1] as u32) << 16) as i32;
                    setreg!(aa, Value::Int(lit));
                }
                0x16 => setreg!(aa, Value::Long(insns[pc + 1] as i16 as i64)),
                0x17 => {
                    let lit = insns[pc + 1] as u32 | ((insns[pc + 2] as u32) << 16);
                    setreg!(aa, Value::Long(lit as i64));
                }
                0x18 => {
                    let mut lit: u64 = 0;
                    for k in 0..4 {
                        lit |= (insns[pc + 1 + k] as u64) << (16 * k);
                    }
                    setreg!(aa, Value::Long(lit as i64));
                }
                0x19 => {
                    let lit = ((insns[pc + 1] as u64) << 48) as i64;
                    setreg!(aa, Value::Long(lit));
                }
                0x1a => {
                    let s = self.d().string(insns[pc + 1] as u32).to_string();
                    let r = self.new_string(&s);
                    setreg!(aa, Value::Ref(r));
                }
                0x1b => {
                    let idx = insns[pc + 1] as u32 | ((insns[pc + 2] as u32) << 16);
                    let s = self.d().string(idx).to_string();
                    let r = self.new_string(&s);
                    setreg!(aa, Value::Ref(r));
                }
                0x1c => {
                    // const-class. The value is a java.lang.Class object, not
                    // the type index: Kotlin's null-check intrinsic reads
                    // `U/c.class.getName()` and compares it against stack
                    // frames, and a bare Int answers that with "" -- which
                    // matches nothing and walks the array forever. Interned
                    // per (dex, type) so two const-class sites of the same
                    // class compare equal, as on the JVM.
                    let t = insns[pc + 1] as TypeIdx;
                    let key = (self.cur, t);
                    let r = match self.class_objects.get(&key) {
                        Some(&r) => r,
                        None => {
                            let ci = self.type_index_for("Ljava/lang/Class;");
                            let class_type = if ci != NO_INDEX { ci } else { t };
                            let r = self.alloc(class_type);
                            self.heap[r as usize].represents = Some(t);
                            self.class_objects.insert(key, r);
                            r
                        }
                    };
                    setreg!(aa, Value::Ref(r));
                }

                // ---- object/array ----
                0x1f => {} // check-cast: no-op, we are dynamically typed
                0x1e => {} // monitor-enter
                0x1d => {} // monitor-exit
                0x20 => {
                    // instance-of (22c): vA = (vB is-a type@CCCC)
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    let want = insns[pc + 1] as TypeIdx;
                    let obj = reg!(b).as_ref();
                    let mut result = 0;
                    if obj != 0 && (obj as usize) < self.heap.len() {
                        let mut cur = self.heap[obj as usize].class_idx;
                        while cur != NO_INDEX {
                            if cur == want {
                                result = 1;
                                break;
                            }
                            match self.d().class_def(cur) {
                                Some(cd) => cur = cd.superclass_idx,
                                None => break,
                            }
                        }
                    }
                    setreg!(a, Value::Int(result));
                }
                0x22 => {
                    let t = insns[pc + 1] as TypeIdx;
                    self.ensure_clinit(self.cur, t, depth);
                    let r = self.alloc(t);
                    setreg!(aa, Value::Ref(r));
                }
                0x23 => {
                    // new-array (22c): `A|B|op CCCC` — A is the destination,
                    // B holds the length, CCCC is the element type.
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    let t = insns[pc + 1] as TypeIdx;
                    let len = reg!(b).as_int().max(0) as usize;
                    let r = self.new_array(t, len);
                    setreg!(a, Value::Ref(r));
                }
                0x24 => {
                    // filled-new-array {..}, type@CCCC (35c shape). Unlike
                    // invoke, the type sits in unit 1 and the register list
                    // in unit 2.
                    let (idxs, _, _) = self.decode_35c(insns, pc);
                    let elems: Vec<Value> = idxs
                        .iter()
                        .map(|&i| regs.get(i).cloned().unwrap_or(Value::Void))
                        .collect();
                    let t = insns[pc + 1] as TypeIdx;
                    let r = self.new_array(t, elems.len());
                    self.heap[r as usize].elems = Some(elems);
                    setreg!(aa, Value::Ref(r));
                }
                0x25 => {
                    // filled-new-array/range {vC..vC+AA-1}, type@BBBB (3rc)
                    let count = ((unit >> 8) & 0xff) as usize;
                    let t = insns[pc + 1] as TypeIdx;
                    let start = insns[pc + 2] as usize;
                    let elems: Vec<Value> = (start..start + count)
                        .map(|i| reg!(i))
                        .collect();
                    let r = self.new_array(t, elems.len());
                    self.heap[r as usize].elems = Some(elems);
                    setreg!(aa, Value::Ref(r));
                }
                0x21 => {
                    // array-length (12x): `B|A|op`, destination is the low nibble.
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    let rv = reg!(b).as_ref();
                    let len = self
                        .obj(rv)
                        .and_then(|o| o.elems.as_ref())
                        .map(|e| e.len() as i32)
                        .unwrap_or(0);
                    setreg!(a, Value::Int(len));
                }
                0x27 => {
                    // throw
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let v = reg!(a);
                    match self.find_handler(&code, pc, &v) {
                        Some(addr) => {
                            pending_exception = Some(v);
                            pc = addr;
                            continue;
                        }
                        None => return Err(Trap::Throw(v)),
                    }
                }

                // ---- arrays ----
                // 0x44-0x4a aget family, 0x4b-0x51 aput family. The type
                // variants all move the same Value representation.
                0x44..=0x4a => {
                    // aget / aget-wide / aget-object / aget-boolean
                    let bb = (insns[pc + 1] & 0xff) as usize;
                    let cc = (insns[pc + 1] >> 8) as usize;
                    let arr = reg!(bb).as_ref();
                    let i = reg!(cc).as_int() as usize;
                    let v = self
                        .obj(arr)
                        .and_then(|o| o.elems.as_ref())
                        .and_then(|e| e.get(i).cloned())
                        .unwrap_or(Value::Int(0));
                    setreg!(aa, v);
                }
                0x4b..=0x51 => {
                    // aput / aput-wide / aput-object / aput-boolean
                    let bb = (insns[pc + 1] & 0xff) as usize;
                    let cc = (insns[pc + 1] >> 8) as usize;
                    let arr = reg!(bb).as_ref();
                    let i = reg!(cc).as_int() as usize;
                    let v = reg!(aa);
                    if arr != 0 {
                        if let Some(e) = self.heap[arr as usize].elems.as_mut() {
                            if i < e.len() {
                                e[i] = v;
                            }
                        }
                    }
                }

                // ---- instance fields (22c: `A|B|op CCCC`, 2 units) ----
                // 0x52-0x58 iget family, 0x59-0x5f iput family.
                0x52..=0x58 => {
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    let fidx = insns[pc + 1] as FieldIdx;
                    let obj = reg!(b).as_ref();
                    let key = self.field_key(fidx);
                    let v = self
                        .obj(obj)
                        .and_then(|o| o.fields.get(&key).cloned())
                        .unwrap_or(Value::Int(0));
                    setreg!(a, v);
                }
                0x59..=0x5f => {
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    let fidx = insns[pc + 1] as FieldIdx;
                    let obj = reg!(b).as_ref();
                    let v = reg!(a);
                    if obj != 0 {
                        let key = self.field_key(fidx);
                        self.heap[obj as usize].fields.insert(key, v);
                    }
                }

                // ---- static fields ----
                0x60..=0x66 => {
                    let fidx = insns[pc + 1] as FieldIdx;
                    let fclass = self.d().fields[fidx as usize].class as TypeIdx;
                    self.ensure_clinit(self.cur, fclass, depth);
                    let key = self.field_key(fidx);
                    let v = self.statics.get(&key).cloned().unwrap_or(Value::Int(0));
                    setreg!(aa, v);
                }
                0x67..=0x6d => {
                    let fidx = insns[pc + 1] as FieldIdx;
                    let v = reg!(aa);
                    let key = self.field_key(fidx);
                    self.statics.insert(key, v);
                }

                // ---- invokes ----
                0x6e..=0x72 => {
                    let (idxs, _, mid) = self.decode_35c(insns, pc);
                    let args: Vec<Value> = idxs.iter().map(|&i| reg!(i)).collect();
                    // The invoke itself does not name a destination register —
                    // the following `move-result` does, and the verifier always
                    // pairs them. So park the result in `pending` and let
                    // move-result place it, rather than guessing a register.
                    invoke!(self.dispatch(self.cur, op, mid, args, depth));
                }
                0x74..=0x78 => {
                    let (mid, start, count) = self.decode_3rc(insns, pc);
                    let args: Vec<Value> = (start..start + count).map(|i| reg!(i)).collect();
                    invoke!(self.dispatch(self.cur, op, mid, args, depth));
                }

                // ---- control flow ----
                0x28 => {
                    let off = ((unit >> 8) & 0xff) as i8 as i32;
                    next = (pc as i32 + off) as usize;
                }
                0x29 => {
                    let off = insns[pc + 1] as i16 as i32;
                    next = (pc as i32 + off) as usize;
                }
                0x2a => {
                    let off = (insns[pc + 1] as i32) | ((insns[pc + 2] as i32) << 16);
                    next = (pc as i32 + off) as usize;
                }
                0x2b => {
                    // packed-switch: [ident][size][first_key i32][targets...]
                    // — keys are first_key..first_key+size, targets are
                    // signed offsets from this instruction.
                    let q = Self::switch_payload(insns, pc)
                        .ok_or("packed-switch payload not found")?;
                    let size = insns.get(q + 1).copied().unwrap_or(0) as u32;
                    let rd32 = |at: usize| -> i32 {
                        let lo = insns.get(at).copied().unwrap_or(0) as u32;
                        let hi = insns.get(at + 1).copied().unwrap_or(0) as u32;
                        (lo | (hi << 16)) as i32
                    };
                    let first_key = rd32(q + 2) as u32;
                    let idx = (reg!(aa).as_int() as u32).wrapping_sub(first_key);
                    if idx < size {
                        let off = rd32(q + 4 + idx as usize * 2);
                        next = (pc as i32 + off) as usize;
                    }
                }
                0x26 => {
                    // fill-array-data vAA, +offset (31t): payload is
                    // [ident 0x0300][elem_width u16][size u32][data...].
                    let off = (insns[pc + 1] as u32 | ((insns[pc + 2] as u32) << 16)) as i32;
                    let q = (pc as i32 + off) as usize;
                    let width = insns.get(q + 1).copied().unwrap_or(0) as usize;
                    let size = (insns.get(q + 2).copied().unwrap_or(0) as u32
                        | ((insns.get(q + 3).copied().unwrap_or(0) as u32) << 16))
                        as usize;
                    let arr_ref = reg!(aa).as_ref();
                    let elem_desc = self
                        .obj(arr_ref)
                        .map(|o| self.dexes[o.dex].type_name(o.class_idx).to_string())
                        .unwrap_or_default();
                    if width > 0 && insns.get(q).copied() == Some(0x0300) && arr_ref != 0 {
                        // Rebuild the payload bytes from code units.
                        let mut bytes: Vec<u8> = Vec::with_capacity(size * width);
                        let mut u = q + 4;
                        while bytes.len() < size * width {
                            let Some(unit) = insns.get(u) else { break };
                            bytes.extend_from_slice(&unit.to_le_bytes());
                            u += 1;
                        }
                        if let Some(o) = self.heap.get_mut(arr_ref as usize) {
                            if let Some(elems) = o.elems.as_mut() {
                                for i in 0..size.min(elems.len()) {
                                    let at = i * width;
                                    if at + width > bytes.len() {
                                        break;
                                    }
                                    let b = &bytes[at..at + width];
                                    elems[i] = match (width, elem_desc.as_str()) {
                                        (1, _) => Value::Int(b[0] as i8 as i32),
                                        (2, _) => Value::Int(
                                            (u16::from_le_bytes([b[0], b[1]]) as i16) as i32,
                                        ),
                                        (4, "[F") => {
                                            Value::Float(f32::from_bits(u32::from_le_bytes([
                                                b[0], b[1], b[2], b[3],
                                            ])))
                                        }
                                        (4, _) => Value::Int(
                                            u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as i32,
                                        ),
                                        (8, "[D") => Value::Double(f64::from_bits(
                                            u64::from_le_bytes([
                                                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                                            ]),
                                        )),
                                        (8, _) => Value::Long(i64::from_le_bytes([
                                            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
                                        ])),
                                        _ => elems[i].clone(),
                                    };
                                }
                            }
                        }
                    }
                }
                0x2c => {
                    // sparse-switch: parallel key and target tables.
                    let q = Self::switch_payload(insns, pc)
                        .ok_or("sparse-switch payload not found")?;
                    let size = insns.get(q + 1).copied().unwrap_or(0) as usize;
                    let keys = q + 2;
                    let targets = keys + size * 2;
                    let val = reg!(aa).as_int() as u32;
                    for i in 0..size {
                        let Some(lo) = insns.get(keys + i * 2) else { break };
                        let hi = insns.get(keys + i * 2 + 1).copied().unwrap_or(0);
                        let k = *lo as u32 | ((hi as u32) << 16);
                        if k == val {
                            let Some(off) = insns.get(targets + i * 2) else { break };
                            next = (pc as i32 + *off as i16 as i32) as usize;
                            break;
                        }
                    }
                }
                0x2d..=0x31 => {
                    // cmpl-float/cmpg-float/cmpl-double/cmpg-double/cmp-long.
                    // Float/double operands arrive as bit patterns in
                    // Int/Long registers (no float const load exists), so
                    // reinterpret — comparing them as longs ordered every
                    // pair wrong. NaN: l-variants -1, g-variants +1.
                    // cmp-xxx vAA, vBB, vCC (23x, byte fields like the
                    // arith/aget arms): dest is the full second byte, BB
                    // is the low byte of unit 2, CC the high byte.
                    let a = aa;
                    let b = (insns[pc + 1] & 0xff) as usize;
                    let c_reg = (insns[pc + 1] >> 8) as usize;
                    let c = match op {
                        0x31 => {
                            let (x, y) = (reg!(b).as_long(), reg!(c_reg).as_long());
                            (x > y) as i32 - (x < y) as i32
                        }
                        0x2d | 0x2e => {
                            let (x, y) = (val_f32(&reg!(b)), val_f32(&reg!(c_reg)));
                            if x.is_nan() || y.is_nan() {
                                if op == 0x2d { -1 } else { 1 }
                            } else {
                                (x > y) as i32 - (x < y) as i32
                            }
                        }
                        _ => {
                            let (x, y) = (val_f64(&reg!(b)), val_f64(&reg!(c_reg)));
                            if x.is_nan() || y.is_nan() {
                                if op == 0x2f { -1 } else { 1 }
                            } else {
                                (x > y) as i32 - (x < y) as i32
                            }
                        }
                    };
                    setreg!(a, Value::Int(c));
                }

                // if-<cond> vA, vB, +CCCC   (22t)
                0x32..=0x37 => {
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    let off = insns[pc + 1] as i16 as i32;
                    let (rv_x, rv_y) = (reg!(a), reg!(b));
                    // Equality must compare the register's actual contents.
                    // Coercing to a number first turns every object reference
                    // into 0, which makes `a == b` true for all a and b --
                    // and object identity checks are everywhere in real app
                    // code. Dalvik compares floats bitwise, so NaN equals
                    // itself here too; match that.
                    let bits = |v: &Value| -> u64 {
                        match v {
                            Value::Void => 0,
                            Value::Int(i) => *i as u32 as u64,
                            Value::Ref(r) => *r as u64,
                            Value::Long(l) => *l as u64,
                            Value::Float(f) => f.to_bits() as u64,
                            Value::Double(d) => d.to_bits(),
                        }
                    };
                    let (x, y) = (rv_x.as_long(), rv_y.as_long());
                    let take = match op {
                        0x32 => bits(&rv_x) == bits(&rv_y),
                        0x33 => bits(&rv_x) != bits(&rv_y),
                        0x34 => x < y,
                        0x35 => x >= y,
                        0x36 => x > y,
                        _ => x <= y,
                    };
                    if take {
                        next = (pc as i32 + off) as usize;
                    }
                }
                // if-<cond>z vAA, +BBBB   (21t)
                0x38..=0x3d => {
                    let off = insns[pc + 1] as i16 as i32;
                    let v = reg!(aa);
                    // A reference is tested for null, not coerced to a number.
                    // Coercion returns 0 for every object, so `if (x != null)`
                    // was always taken -- which made non-null objects behave
                    // as null everywhere, and is invisible until an app
                    // asserts on the difference.
                    let take = match &v {
                        Value::Ref(r) => match op {
                            0x38 => *r == 0,
                            _ => *r != 0,
                        },
                        _ => {
                            let x = v.as_long();
                            match op {
                                0x38 => x == 0,
                                0x39 => x != 0,
                                0x3a => x < 0,
                                0x3b => x >= 0,
                                0x3c => x > 0,
                                _ => x <= 0,
                            }
                        }
                    };
                    if take {
                        next = (pc as i32 + off) as usize;
                    }
                }

                // ---- integer arithmetic ----
                0x90..=0xcf => {
                    // 3addr (23x) is vA = vB op vCC; 2addr (12x) is vA = vA op vB.
                    // The long variants sit at 0x9b-0xa5 and 0xbb-0xc5.
                    let (a, b, c, is_long) = if op >= 0xb0 {
                        let a = ((unit >> 8) & 0x0f) as usize;
                        let b = ((unit >> 12) & 0x0f) as usize;
                        (a, b, b, op >= 0xbb)
                    } else {
                        let b = (insns[pc + 1] & 0xff) as usize;
                        let c = (insns[pc + 1] >> 8) as usize;
                        (aa, b, c, op >= 0x9b)
                    };
                    // Float and double sit inside the ranges the int and long
                    // tables claim, so they have to be picked off first:
                    // 0xcb-0xcf would otherwise read as long 2addr.
                    let v = if (0xc6..=0xcf).contains(&op) {
                        self.arith_fp(op, reg!(a), reg!(b), op >= 0xcb)
                    } else if (0xa6..=0xaf).contains(&op) {
                        self.arith_fp(op, reg!(b), reg!(c), op >= 0xab)
                    } else if op >= 0xb0 {
                        self.arith(op, reg!(a), reg!(b), is_long)
                    } else {
                        self.arith(op, reg!(b), reg!(c), is_long)
                    };
                    setreg!(a, v);
                }

                0xd0..=0xd7 => {
                    // <op>-int/lit16 vA, vB, #+CCCC  (`A|B|op CCCC`, 2 units)
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    let lit = insns[pc + 1] as i16 as i32;
                    let v = self.arith(op, reg!(b), Value::Int(lit), false);
                    setreg!(a, v);
                }
                0xd8..=0xe2 => {
                    // <op>-int/lit8 vAA, vBB, #+CC  (2 units: the register is in
                    // the low byte of unit 1, the signed literal in the high byte)
                    let bb = (insns[pc + 1] & 0xff) as usize;
                    let lit = ((insns[pc + 1] >> 8) & 0xff) as u8 as i8 as i32;
                    let v = self.arith(op, reg!(bb), Value::Int(lit), false);
                    setreg!(aa, v);
                }

                // ---- unary ops (12x: `B|A|op`, so vA = op vB) ----
                0x7b..=0x8f => {
                    let a = ((unit >> 8) & 0x0f) as usize;
                    let b = ((unit >> 12) & 0x0f) as usize;
                    let v = self.unop(op, reg!(b));
                    setreg!(a, v);
                }

                other => {
                    return Err(Trap::Fatal(format!(
                        "unimplemented opcode 0x{other:02x} at pc={pc} in {}.{}",
                        self.d().class_name(class_idx),
                        mname
                    )));
                }
            }
            pc = next;
        }
        Ok(Value::Void)
    }

    /// Unary operations and numeric conversions (12x forms).
    ///
    /// Float/double conversions are passed through unchanged: the interpreter
    /// doesn't model Java's narrowing rules for them yet, but they only appear
    /// in code that is already doing float math.
    fn unop(&self, op: u8, x: Value) -> Value {
        match op {
            0x7b => Value::Int(x.as_int().wrapping_neg()),
            0x7c => Value::Int(!x.as_int()),
            0x7d => Value::Long(x.as_long().wrapping_neg()),
            0x7e => Value::Long(!x.as_long()),
            0x81 => Value::Long(x.as_int() as i64),  // int-to-long
            0x84 => Value::Int(x.as_long() as i32),  // long-to-int
            0x8d => Value::Int(x.as_int() as i8 as i32),   // int-to-byte
            0x8e => Value::Int(x.as_int() as u16 as i32),  // int-to-char
            0x8f => Value::Int(x.as_int() as i16 as i32),  // int-to-short
            0x7f => Value::Float(-val_f32(&x)),            // neg-float
            0x80 => Value::Double(-val_f64(&x)),           // neg-double
            0x82 => Value::Float(x.as_int() as f32),       // int-to-float
            0x83 => Value::Double(x.as_int() as f64),      // int-to-double
            0x85 => Value::Float(x.as_long() as f32),      // long-to-float
            0x86 => Value::Double(x.as_long() as f64),     // long-to-double
            0x87 => Value::Int(val_f32(&x) as i32),        // float-to-int
            0x88 => Value::Long(val_f32(&x) as i64),       // float-to-long
            0x89 => Value::Double(val_f32(&x) as f64),     // float-to-double
            0x8a => Value::Int(val_f64(&x) as i32),        // double-to-int
            0x8b => Value::Long(val_f64(&x) as i64),       // double-to-long
            0x8c => Value::Float(val_f64(&x) as f32),      // double-to-float
            _ => x,
        }
    }

    /// Locate the data payload that precedes a switch instruction. The payload sits
/// immediately before it, optionally separated by nop padding, so walk back
/// over zero words.
fn switch_payload(insns: &[u16], pc: usize) -> Option<usize> {
    // 31t format: the payload offset is the signed unit after the opcode,
    // relative to this instruction. Payloads carry ident 0x0100 (packed) or
    // 0x0200 (sparse). Walking backwards for a non-zero word lands on an
    // unrelated instruction whenever sizes run past the code end.
    let lo = *insns.get(pc + 1)? as u32;
    let hi = *insns.get(pc + 2)? as u32;
    let off = (lo | (hi << 16)) as i32;
    let q = pc as i32 + off;
    if q < 0 || q as usize >= insns.len() {
        return None;
    }
    let ident = insns[q as usize];
    if ident == 0x0100 || ident == 0x0200 {
        Some(q as usize)
    } else {
        None
    }
}

/// Float and double arithmetic. The 23x forms are 0xa6-0xaf and the 2addr
/// forms 0xc6-0xcf, laid out identically: add, sub, mul, div, rem, floats
/// first and doubles second. These sat outside the int/long tables entirely,
/// so any expression that mixed in a float died on an unimplemented opcode.
fn arith_fp(&self, op: u8, x: Value, y: Value, is_double: bool) -> Value {
    if is_double {
        let (a, b) = (val_f64(&x), val_f64(&y));
        let r = match op {
            0xab | 0xcb => a + b,
            0xac | 0xcc => a - b,
            0xad | 0xcd => a * b,
            0xae | 0xce => a / b,
            0xaf | 0xcf => a % b,
            _ => a,
        };
        Value::Double(r)
    } else {
        let (a, b) = (val_f32(&x), val_f32(&y));
        let r = match op {
            0xa6 | 0xc6 => a + b,
            0xa7 | 0xc7 => a - b,
            0xa8 | 0xc8 => a * b,
            0xa9 | 0xc9 => a / b,
            0xaa | 0xca => a % b,
            _ => a,
        };
        Value::Float(r)
    }
}

fn arith(&self, op: u8, x: Value, y: Value, is_long: bool) -> Value {
        if is_long {
            let a = x.as_long();
            let b = y.as_long();
            return Value::Long(match op {
                0x9b | 0xbb => a.wrapping_add(b),
                0x9c | 0xbc => a.wrapping_sub(b),
                0x9d | 0xbd => a.wrapping_mul(b),
                0x9e | 0xbe => {
                    if b == 0 { 0 } else { a.wrapping_div(b) }
                }
                0x9f | 0xbf => {
                    if b == 0 { 0 } else { a.wrapping_rem(b) }
                }
                0xa0 | 0xc0 => a & b,
                0xa1 | 0xc1 => a | b,
                0xa2 | 0xc2 => a ^ b,
                0xa3 | 0xc3 => a.wrapping_shl(b as u32),
                0xa4 | 0xc4 => a.wrapping_shr(b as u32),
                0xa5 | 0xc5 => ((a as u64).wrapping_shr(b as u32)) as i64,
                _ => a,
            });
        }
        let a = x.as_int();
        let b = y.as_int();
        Value::Int(match op {
            // 3addr (0x90..=0x9a) and 2addr (0xb0..=0xba) families
            0x90 | 0xb0 => a.wrapping_add(b),
            0x91 | 0xb1 => a.wrapping_sub(b),
            0x92 | 0xb2 => a.wrapping_mul(b),
            0x93 | 0xb3 => {
                if b == 0 { 0 } else { a.wrapping_div(b) }
            }
            0x94 | 0xb4 => {
                if b == 0 { 0 } else { a.wrapping_rem(b) }
            }
            0x95 | 0xb5 => a & b,
            0x96 | 0xb6 => a | b,
            0x97 | 0xb7 => a ^ b,
            0x98 | 0xb8 => a.wrapping_shl(b as u32),
            0x99 | 0xb9 => a.wrapping_shr(b as u32),
            0x9a | 0xba => ((a as u32).wrapping_shr(b as u32)) as i32,
            // lit16 family — x is the register, y the literal
            0xd0 => a.wrapping_add(b),
            0xd1 => b.wrapping_sub(a), // rsub: vA = lit - vB
            0xd2 => a.wrapping_mul(b),
            0xd3 => {
                if b == 0 { 0 } else { a.wrapping_div(b) }
            }
            0xd4 => {
                if b == 0 { 0 } else { a.wrapping_rem(b) }
            }
            0xd5 => a & b,
            0xd6 => a | b,
            0xd7 => a ^ b,
            // lit8 family — x is the register, y the literal
            0xd8 => a.wrapping_add(b),
            0xd9 => b.wrapping_sub(a), // rsub: vA = lit - vB
            0xda => a.wrapping_mul(b),
            0xdb => {
                if b == 0 { 0 } else { a.wrapping_div(b) }
            }
            0xdc => {
                if b == 0 { 0 } else { a.wrapping_rem(b) }
            }
            0xdd => a & b,
            0xde => a | b,
            0xdf => a ^ b,
            0xe0 => a.wrapping_shl(b as u32),
            0xe1 => a.wrapping_shr(b as u32),
            0xe2 => ((a as u32).wrapping_shr(b as u32)) as i32,
            _ => a,
        })
    }

    /// Decode a format 35c instruction: returns (arg register indices, count,
    /// method index).
    ///
    /// Verified against d8 output for 1- through 5-register call sites: byte1
    /// carries A in bits 6-4 and G in bits 3-0, and the third code unit holds
    /// C|D in its low byte and E|F in its high byte.
    fn decode_35c(&self, insns: &[u16], pc: usize) -> (Vec<usize>, usize, MethodIdx) {
        let byte1 = (insns[pc] >> 8) as u8;
        let a = ((byte1 >> 4) & 0x07) as usize;
        let g = (byte1 & 0x0f) as usize;
        let mid = insns[pc + 1] as MethodIdx;
        let u = insns[pc + 2];
        let c = (u & 0x0f) as usize;
        let d = ((u >> 4) & 0x0f) as usize;
        let e = ((u >> 8) & 0x0f) as usize;
        let f = ((u >> 12) & 0x0f) as usize;
        let all = [c, d, e, f, g];
        (all[..a.min(5)].to_vec(), a.min(5), mid)
    }

    fn decode_3rc(&self, insns: &[u16], pc: usize) -> (MethodIdx, usize, usize) {
        let count = ((insns[pc] >> 8) as u8) as usize;
        let mid = insns[pc + 1] as MethodIdx;
        let start = insns[pc + 2] as usize;
        (mid, start, count)
    }

    /// Resolve a call site. `invoke-virtual` dispatches on the receiver's
    /// runtime class; every other form binds to the method named directly.
    /// Framework methods we answer directly, *before* method resolution.
    ///
    /// Some AndroidX methods ship real bytecode that depends on framework state
    /// we don't model — `Lifecycle$State.isAtLeast` compares ordinals against a
    /// static `STARTED` we can never populate. Resolving those would run the
    /// real code and fail, so they are intercepted here instead.
    fn framework_override(&mut self, class: &str, name: &str, args: &[Value]) -> Option<Value> {
        let r = match (class, name) {
            // Canvas/Paint/Path recording wins over any bundled stub class:
            // draw calls become DrawOps for the GUI painter / PNG rasterizer.
            _ if class == "android/graphics/Canvas" => self.record_canvas_op(name, args),
            _ if class == "android/view/MotionEvent" => self.motion_event_op(name, args),
            _ if class == "android/graphics/Paint" => self.record_paint_op(name, args),
            _ if class == "android/graphics/Path" => self.record_path_op(name, args),
            _ if matches!(name, "getWidth" | "getHeight" | "getLeft" | "getTop" | "getRight" | "getBottom")
                && self.is_instance_named(
                    args.first().map(|v| v.as_ref()).unwrap_or(0),
                    "Landroid/view/View;",
                ) =>
            {
                let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                let get = |key: &str| {
                    self.heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get(key))
                        .map(|v| v.as_int())
                        .unwrap_or(0)
                };
                let x = get("view:x");
                let y = get("view:y");
                Value::Int(match name {
                    "getWidth" => get("view:w"),
                    "getHeight" => get("view:h"),
                    "getLeft" => x,
                    "getTop" => y,
                    "getRight" => x + get("view:w"),
                    _ => y + get("view:h"),
                })
            }
            ("androidx/lifecycle/LifecycleOwner", "getLifecycle") => {
                Value::Ref(self.new_holder("Landroidx/lifecycle/Lifecycle;"))
            }
            ("androidx/lifecycle/Lifecycle", "getCurrentState") => {
                Value::Ref(self.new_holder("Landroidx/lifecycle/Lifecycle$State;"))
            }
            // Obfuscated library Activities (AppCompatActivity & friends
            // renamed to e.g. d/l): a super.onX call whose receiver is the
            // launched Activity itself and whose defining class is outside
            // the app's own package is framework plumbing (delegate +
            // FragmentManager install, sub-decor themes) we cannot satisfy
            // without a window. The app's own onCreate still runs: it is
            // entered via exec_resolved from run_activity, bypassing this
            // dispatch, and an app-defined intermediate Activity (same
            // package) is not intercepted either.
            _ if matches!(
                name,
                "onStart"
                    | "onResume"
                    | "onPause"
                    | "onStop"
                    | "onDestroy"
                    | "onSaveInstanceState"
                    | "onRestoreInstanceState"
                    | "onPostCreate"
                    | "onPostResume"
            ) && self.activity != 0
                && args.first().map(|v| v.as_ref()) == Some(self.activity)
                && {
                    let own = self
                        .obj(self.activity)
                        .map(|o| self.dexes[o.dex].class_name(o.class_idx).to_string())
                        .unwrap_or_default();
                    !own.is_empty()
                        && class != own
                        && !class.starts_with(&format!(
                            "{}/",
                            own.rsplit_once('/').map(|(p, _)| p).unwrap_or("")
                        ))
                } =>
            {
                Value::Void
            }
            // findViewById on the launched Activity: AppCompat's override
            // installs its delegate (and sub-decor) just to look a view up.
            // There are no inflated views in this runtime; a modelled View
            // keeps the caller's code moving.
            _ if name == "findViewById"
                && self.activity != 0
                && args.first().map(|v| v.as_ref()) == Some(self.activity) =>
            {
                Value::Ref(self.new_holder("Landroid/view/View;"))
            }
            // setContentView on the launched Activity: there is no window
            // to attach the decor to, and AppCompat's delegate installs its
            // sub-decor (theme checks, layout inflation) from here. Record
            // the content view and move on — the app's own onCreate
            // continues after this call either way.
            _ if name == "setContentView"
                && self.activity != 0
                && args.first().map(|v| v.as_ref()) == Some(self.activity) =>
            {
                if let Some(view) = args.get(1).cloned() {
                    if let Some(o) = self.heap.get_mut(self.activity as usize) {
                        o.fields.insert("activity:contentView".into(), view);
                    }
                }
                Value::Void
            }
            // The Activity lifecycle itself. Fragment/ViewModel setup needs a
            // real FragmentManager and windowing, so the lifecycle callbacks
            // become no-ops and the Activity's own onCreate does the work.
            (
                "androidx/fragment/app/FragmentActivity"
                | "androidx/activity/ComponentActivity"
                | "android/app/Activity",
                "onCreate" | "onStart" | "onResume" | "onPause" | "onStop" | "onDestroy"
                | "onNewIntent" | "onSaveInstanceState" | "onRestoreInstanceState",
            ) => Value::Void,
            ("androidx/lifecycle/ViewModelProvider", "get") => {
                Value::Ref(0)
            }
            // Jetpack Compose. setContent builds a composable tree and hands it
            // Jetpack Compose. setContent is normally handed a ComposeView
            // and a WindowRecomposer -- real Android view plumbing we have no
            // window for. But the content lambda itself is ordinary bytecode,
            // and it is the thing that actually builds the UI, so invoke it
            // directly against our own Composer. Skipping the View is the
            // whole trick: no window means nothing would otherwise ever
            // compose.
            (
                "androidx/activity/compose/ComponentActivityKt",
                "setContent$default" | "setContent",
            ) => return self.compose_content(args),
            // The Compose group protocol. The compiler brackets each
            // composable's emissions with start/endRestartGroup; a Composer
            // that hands itself straight back and reports nothing changed keeps
            // the structure flat, but the composable body runs to the end --
            // which is the point. Claiming "changed" would restart the group
            // forever and re-emit nothing.
            (
                "androidx/compose/runtime/Composer",
                "startRestartGroup" | "startReplaceableGroup" | "startRestartGroupPassingParams",
            ) => {
                let c = args.first().map(|v| v.as_ref()).unwrap_or(0);
                self.slot_push(c);
                args.first().cloned().unwrap_or(Value::Ref(0))
            }
            (
                "androidx/compose/runtime/Composer",
                "endRestartGroup" | "endReplaceableGroup" | "endRestartGroupPassingParams",
            ) => {
                let c = args.first().map(|v| v.as_ref()).unwrap_or(0);
                self.slot_pop(c);
                Value::Ref(self.new_holder("Landroidx/compose/runtime/internal/ScopeUpdateScope;"))
            }
            // A first composition compares against an empty slot table, so
            // nothing has changed. Reporting a real comparison looked more
            // correct and went less far: a composable that decides it was
            // invalidated then re-emits, and with no slot table to re-emit
            // into it loses its place. Optimistic is the safe answer here.
            ("androidx/compose/runtime/Composer", "changed" | "changedInstance") => Value::Int(0),
            // The gate every composable opens with. Answering false makes the
            // body skip itself entirely, which is why the tree came out empty.
            ("androidx/compose/runtime/Composer", "shouldExecute") => Value::Int(1),
            // `remember` reads the current slot then writes the new value
            // back and moves on. Answering reads with a constant null, as this
            // used to, means nothing is ever remembered.
            ("androidx/compose/runtime/Composer", "rememberedValue") => {
                let c = args.first().map(|v| v.as_ref()).unwrap_or(0);
                return Some(self.slot_peek(c));
            }
            ("androidx/compose/runtime/Composer", "updateRememberedValue") => {
                let c = args.first().map(|v| v.as_ref()).unwrap_or(0);
                let v = args.get(1).cloned().unwrap_or(Value::Ref(0));
                self.slot_write(c, v);
                return Some(Value::Void);
            }
            ("androidx/compose/runtime/Composer$Companion", "getEmpty") => {
                Value::Ref(self.empty)
            }
            ("androidx/compose/runtime/ComposerKt", "isTraceInProgress") => Value::Int(0),
            ("androidx/compose/runtime/Composer", "skipToGroupEnd") => Value::Void,
            // Replacement groups bracket content the runtime may skip. None is
            // ever skipped here, so open and close them as no-ops -- but they
            // still have to be accepted, or the composable aborts on a missing
            // method rather than producing its nodes.
            ("androidx/compose/runtime/Composer", "startReplaceGroup") => Value::Void,
            ("androidx/compose/runtime/Composer", "endReplaceGroup") => Value::Void,
            // Side effects run after composition applies. Running them during
            // composition would call back into a tree that does not exist yet.
            ("androidx/compose/runtime/Composer", "recordSideEffect") => Value::Void,
            ("androidx/compose/runtime/Composer", "getCompositeKeyHashCode") => {
                Value::Long(0)
            }
            ("androidx/compose/runtime/Composer", "getApplyCoroutineContext") => {
                Value::Ref(self.new_holder("Lkotlin/coroutines/CoroutineContext;"))
            }
            // ComponentActivity.setContent provides these before the content
            // runs: the Activity is its own ViewModelStoreOwner,
            // LifecycleOwner, SavedStateRegistryOwner and Context. We invoke
            // the content lambda directly instead, so nothing ever provides
            // them and every read of one comes back null. That is how F-Droid
            // ended up failing a null check on its ViewModelStoreOwner and
            // abandoning the screen before emitting anything.
            _ if name == "getCurrent"
                && self.activity != 0
                && (class.contains("LocalViewModelStoreOwner")
                    || class.contains("LocalLifecycleOwner")
                    || class.contains("LocalSavedStateRegistryOwner")
                    || class.ends_with("platform/LocalContext")
                    || class.ends_with("platform/LocalActivity")) =>
            {
                Value::Ref(self.activity)
            }
            // The provided value for a CompositionLocal. With no provider in
            // the tree the local itself is the closest truthful answer, and it
            // keeps callers off their null checks.
            ("androidx/compose/runtime/Composer", "consume") => {
                args.get(1).cloned().unwrap_or(Value::Ref(0))
            }
            ("androidx/compose/runtime/ScopeUpdateScope", "updateScope") => Value::Void,
            // A checkcast guard Kotlin emits before invoking a Function2 of a
            // known arity. Passing the object through is the whole job. The
            // arity is the second argument because this one is static, so the
            // object is first -- reading args[1] returns the arity and the
            // composable body never gets invoked.
            // Real checkRadix throws on a radix outside 2..=36. The radix it
            // receives here can be a modelled zero (a density/property shim
            // upstream), never a real app bug, so clamp instead of letting
            // the composition die on an exception Android would not throw.
            ("kotlin/text/CharsKt__CharJVMKt", "checkRadix") => {
                let r = args.first().map(|v| v.as_int()).unwrap_or(10);
                Value::Int(if (2..=36).contains(&r) { r } else { 10 })
            }
            ("kotlin/jvm/internal/TypeIntrinsics", "beforeCheckcastToFunctionOfArity") => {
                args.first().cloned().unwrap_or(Value::Ref(0))
            }
            // The ComposableLambda returned here is the implementation class,
            // not the interface: the interface declares no methods, so a
            // lookup starting from it finds nothing to call.
            (
                "androidx/compose/runtime/internal/ComposableLambdaKt",
                "composableLambdaInstance"
                | "composableLambdaInstance$default"
                | "rememberComposableLambda"
                | "rememberComposableLambda$default",
            ) => {
                let (owner, ci) = self.composable_lambda_class();
                let l = self.alloc(ci);
                self.heap[l as usize].elems = Some(Vec::new());
                // `_block` is the actual lambda. For `composableLambdaInstance`
                // it is the third argument -- a static file-facade factory, so
                // no receiver shifts the positions. `rememberComposableLambda`
                // carries a `Function2` instead, and its block is the second
                // argument. Without one stored the generated invoke() calls
                // null and the composable body never runs.
                let block = args.get(2).cloned().or_else(|| args.get(1).cloned());
                if let Some(block) = block.clone() {
                    let key = format!(
                        "{}:_block",
                        self.dexes[owner].type_name(ci)
                    );
                    self.heap[l as usize].fields.insert(key, block);
                }
                // The object is typed as the interface, so its class name says
                // nothing. The `_block` it holds names the composable.
                if let Some(name) = block
                    .map(|v| v.as_ref())
                    .and_then(|b| self.unwrap_lambda_name(b))
                {
                    self.ref_names.insert(l, name);
                }
                Value::Ref(l)
            }
            // androidx.webkit's feature detection walks the provider's
            // supported-feature list (see the getSupportedFeatures shim).
            // Answer from that same list: the features our Chromium-backed
            // WebView captures and replays are supported; anything else
            // still reports unsupported so the app takes its fallback,
            // which is the plain loadUrl path.
            ("androidx/webkit/WebViewFeature", "isFeatureSupported") => {
                let fname = args
                    .first()
                    .and_then(|v| self.string_text(v))
                    .unwrap_or("")
                    .to_string();
                Value::Int(i32::from(
                    webview_supported_features(self.force_legacy_js_bridge).iter().any(|f| *f == fname.as_str()),
                ))
            }
            // android.content.Context. These have no real answer without a
            // system server, but stable non-null placeholders keep callers off
            // their own null paths.
            _ if class.ends_with("Context") || class.ends_with("Activity") => match name {
                "getApplicationContext" | "getApplication" => self.application(),
                "getResources" => self.service("Landroid/content/res/Resources;"),
                "getSystemService" => {
                    let n = args
                        .get(1)
                        .map(|v| v.as_ref())
                        .and_then(|i| self.heap.get(i as usize))
                        .and_then(|o| o.string.clone())
                        .unwrap_or_default();
                    Value::Ref(self.service_descriptor(&n))
                }
                "getPackageName" => {
                    let pkg = if self.package_name.is_empty() {
                        "com.example.apknative".to_string()
                    } else {
                        self.package_name.clone()
                    };
                    Value::Ref(self.new_string(&pkg))
                }
                // ComponentActivity's constructor null-checks these before it
                // stores them, so returning null aborts startup with a
                // NullPointerException rather than anything useful. Keyed per
                // class so two Activities do not share one instance.
                "getLifecycle" | "getViewModelStore" | "getSavedStateRegistryOwner"
                | "getOnBackPressedDispatcher" => {
                    self.service(&format!("L{class};$member;"))
                }
                _ => return None,
            },
            // R8 outlines `checkNotNull` into a synthetic single-call helper
            // that reports the failure and then throws null. These guard
            // framework state we deliberately do not model -- ComponentActivity
            // asserting its own Lifecycle exists, for instance -- so failing
            // them tells us nothing we can act on and only aborts startup.
            // Matched on the shape R8 guarantees, not on one app's name.
            _ if class.contains("ExternalSyntheticBUOutline")
                && matches!(name, "m" | "m0" | "$$m" | "lambda$") =>
            {
                Value::Void
            }
            // SnapshotKt.readable/writable decide whether a state may be read
            // under the current snapshot, and throw KotlinNothingValueException
            // when it may not. With no snapshot system there is never a valid
            // snapshot, so every state read fails and the composition dies at
            // the first one. Passing the record straight back is what these
            // return on the happy path.
            (
                "androidx/compose/runtime/snapshots/SnapshotKt",
                "readable" | "writable",
            ) => args.first().cloned().unwrap_or(Value::Ref(0)),
            // Snapshot.setWriteCount$runtime compares the write count against
            // the one the snapshot recorded when it was opened and throws when
            // they differ. With writes happening outside any snapshot there is
            // no recorded count to match, so this always throws and takes the
            // composition with it. There is no concurrent writer to detect.
            _ if class.contains("runtime/snapshots/Snapshot") && name == "setWriteCount$runtime" => {
                Value::Void
            }
            // A ColorSpace we hand back is the default one, sRGB, which has
            // three colour components. Left to run, getComponentCount reads a
            // field off an object with nothing in it and reports a count that
            // matches no colour, so Color() rejects every colour it is asked
            // to build and the whole screen fails on its first paint.
            _ if class.contains("ui/graphics/colorspace")
                && name.starts_with("getComponentCount") =>
            {
                Value::Int(3)
            }
            // ComposeUiNode checks that the Composer's applier can accept the
            // node it was handed, and calls this when it cannot. Our Composer
            // has no applier field at all, so the check always fails and the
            // composition dies on its first node. Letting it pass is the
            // deliberate degradation: the applier we do have records what was
            // emitted, which is the point of running this far.
            ("androidx/compose/runtime/ComposablesKt", "invalidApplier") => Value::Void,
            // `launch`/`async` take (scope, context, start, Function2). The
            // body is the last argument. With no dispatcher there was nowhere
            // for it to go and nothing ever ran: the call returned a Job and
            // the coroutine body was simply dropped. Enqueue the body so the
            // drain picks it up.
            (
                "kotlinx/coroutines/BuildersKt"
                | "kotlinx/coroutines/BuildersKt__Builders_commonKt"
                | "kotlinx/coroutines/BuildersKt__Builders_commonKt$default",
                "launch" | "launch$default" | "async" | "async$default",
            ) => {
                if let Some(block) = args.iter().rev().find(|v| v.as_ref() != 0) {
                    self.enqueue(Task::Start(block.as_ref()));
                }
                Value::Ref(self.new_holder("Lkotlinx/coroutines/Job;"))
            }
            // A scope is a context plus nothing else, which is all it is asked
            // for here.
            ("kotlinx/coroutines/CoroutineScopeKt", "CoroutineScope") => {
                args.first().cloned().unwrap_or(Value::Ref(0))
            }
            (
                "kotlinx/coroutines/SupervisorKt",
                "SupervisorJob" | "SupervisorJob$default",
            ) => Value::Ref(self.new_holder("Lkotlinx/coroutines/Job;")),
            (
                "kotlin/coroutines/JobKt",
                "CompletableJob" | "CompletableJob$default",
            ) => Value::Ref(self.new_holder("Lkotlinx/coroutines/Job;")),
            // ---- state flows -------------------------------------------------------
            //
            // `StateFlowKt.MutableStateFlow(value)`, read off
            // StateFlowKt.MutableStateFlow at 0x35a734: a null argument becomes
            // `NullSurrogateKt.NULL`, a Symbol, because a StateFlow must never
            // hold null -- in a StateFlow "null" and "no value yet" are the
            // same thing, and it has to tell them apart. So the sentinel is
            // stored and unwrapped again on read.
            //
            // The value lives in the object's single-value slot. Reads and
            // writes go through it, so the same flow read twice in a row gives
            // the same answer, which is the entire contract.
            (
                "kotlinx/coroutines/flow/StateFlowKt",
                "MutableStateFlow" | "MutableStateFlow$default",
            ) => {
                let initial = args.first().cloned().unwrap_or(Value::Ref(0));
                let v = if initial.as_ref() == 0 {
                    Value::Ref(self.stateflow_null())
                } else {
                    initial
                };
                Value::Ref(self.state_flow(v))
            }
            // `getValue()` unwraps the null sentinel on the way out.
            (
                "kotlinx/coroutines/flow/StateFlowImpl"
                | "kotlinx/coroutines/flow/StateFlow"
                | "kotlinx/coroutines/flow/MutableStateFlow",
                "getValue",
            ) => {
                let v = args.first().map(|v| v.as_ref()).unwrap_or(0);
                let stored = self.cell_value(v);
                if stored.as_ref() == self.stateflow_null() {
                    Value::Ref(0)
                } else {
                    stored
                }
            }
            // Writing the value. Nothing is listening for it -- recomposition
            // does not exist yet -- so this only has to leave the object
            // holding the new value.
            (
                "kotlinx/coroutines/flow/StateFlowImpl"
                | "kotlinx/coroutines/flow/MutableStateFlow",
                "setValue",
            ) => {
                let v = args.first().map(|v| v.as_ref()).unwrap_or(0);
                if let Some(new) = args.get(1) {
                    self.set_cell_value(v, new.clone());
                }
                Value::Void
            }
            // ---- coroutines -------------------------------------------------
            //
            // Kotlin compiles a suspend function into a state machine: a class
            // with an `int label` and an `invokeSuspend(Object)` whose first
            // instructions are `iget label` / `if-nez label -> resume_block`.
            // Resuming is therefore just "set the label, call invokeSuspend",
            // and `BaseContinuationImpl.resumeWith` is real bytecode that
            // already does it. What is missing is a queue for `dispatch()` to
            // hand work to.
            //
            // The dispatcher is where a runnable coroutine waits to be started.
            // Returning a stable object per name is enough: the only method
            // that matters on it is `dispatch`, which enqueues.
            (
                "kotlinx/coroutines/Dispatchers",
                "getMain" | "getIO" | "getDefault" | "getUnconfined" | "getImmediate",
            ) => {
                let which = name.trim_start_matches("get").to_string();
                self.dispatcher(&which)
            }
            // `CoroutineDispatcher.dispatch(Runnable)` is the scheduler's front
            // door. Enqueue and return: the queue is drained after the current
            // composition unwinds, which is what makes a coroutine started
            // during composition run *after* it rather than inside it.
            ("kotlinx/coroutines/CoroutineDispatcher", "dispatch") => {
                if let Some(r) = args.first().map(|v| v.as_ref()) {
                    self.enqueue(Task::Start(r));
                }
                Value::Void
            }
            // An unconfined dispatcher runs inline, which is what "unconfined"
            // means. Nothing to enqueue.
            (
                "kotlinx/coroutines/CoroutineDispatcher",
                "isDispatchNeeded" | "isDispatchNeeded$default",
            ) => Value::Int(1),
            // The suspension point.
            //
            // `suspendCoroutineUninterceptedOrReturn(Continuation, Object)` is
            // what every genuine suspension bottoms out in: it either hands back
            // a real value, or hands back COROUTINE_SUSPENDED to tell the caller
            // to propagate it upward. The coroutine is then parked -- nothing
            // runs until something resumes it.
            //
            // With nothing able to resume, the honest answer is to stay parked:
            // return the sentinel and let the caller unwind. Returning the value
            // instead would run the rest of the coroutine at the wrong place,
            // with the continuation never told to re-enter at all.
            (
                "kotlin/coroutines/intrinsics/IntrinsicsKt__IntrinsicsJvmKt",
                "suspendCoroutineUninterceptedOrReturn"
                | "suspendCoroutineUninterceptedOrReturn$GLOBAL_SCOPE",
            ) => {
                let value = args.get(1).cloned().unwrap_or(Value::Ref(0));
                let parked = self.suspended;
                if value.as_ref() == parked {
                    value
                } else {
                    Value::Ref(parked)
                }
            }
            // Resuming is the other half. Hand the work to the queue rather than
            // re-entering inline: the resuming coroutine is usually itself
            // mid-execution, and resuming a state machine inside another state
            // machine's frame is how a mutual resume pair turns into a hang.
            ("kotlin/coroutines/Continuation", "resumeWith")
            | ("kotlin/coroutines/jvm/internal/BaseContinuationImpl", "resumeWith") => {
                let cont = args.first().map(|v| v.as_ref()).unwrap_or(0);
                let value = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                if cont != 0 {
                    self.enqueue(Task::Resume(cont, value));
                }
                Value::Void
            }
            // `COROUTINE_SUSPENDED` is a single sentinel, compared by reference
            // against whatever a suspend function returned. A fresh object per
            // call never compares equal to itself, so the sentinel would never
            // propagate and every suspension would look like a value.
            (
                "kotlin/coroutines/intrinsics/IntrinsicsKt__IntrinsicsKt",
                "getCOROUTINE_SUSPENDED",
            ) => Value::Ref(self.suspended),
            ("kotlin/coroutines/jvm/internal/DebugProbesKt", "probeCoroutineResumed")
            | ("kotlin/coroutines/jvm/internal/DebugProbesKt", "probeCoroutineSuspended") => {
                Value::Void
            }
            // A fresh continuation is not a coroutine with work to do; it is
            // the object that will be resumed later. One object per call, and
            // `resumeWith` on it drives the state machine.
            (
                "kotlin/coroutines/jvm/internal/IntrinsicsKt__IntrinsicsJvmKt",
                "createCoroutineUnintercepted" | "createCoroutineUnintercepted$default",
            ) => {
                // (suspendFunction, receiver, completion)
                args.get(2).cloned().unwrap_or(Value::Ref(0))
            }
            // The completion chain is a linked list terminating in Unit. With no
            // dispatcher in it, EmptyCoroutineContext is the honest answer.
            (
                "kotlin/coroutines/EmptyCoroutineContext",
                "plus" | "plus$default" | "fold" | "get" | "minusKey" | "minusKey$default",
            ) => args.first().cloned().unwrap_or(Value::Ref(0)),
            // The node emission API. This is where a composable says "I am
            // emitting a node"; without it a composition builds its theme and
            // its Surface and then quietly stops, having emitted nothing.
            ("androidx/compose/runtime/Composer", "getApplier") => Value::Ref(self.applier),
            // The node kind, named by the factory object the call site is
            // already holding. Read off `HintAnchorKt$hintAnchor$1$1$1` at
            // 0x4beca:
            //   ComposeUiNode$Companion.getConstructor() -> Function0
            // where that Function0 news up a LayoutNode. One shared object per
            // kind, so its identity is the kind.
            (
                "androidx/compose/ui/node/ComposeUiNode$Companion",
                "getConstructor" | "getVirtualConstructor",
            ) => {
                // One stable object per kind, reused for every node. A fresh
                // object per call would make identity useless, which is the
                // whole mechanism: the call site holds this ref and hands it
                // straight to `createNode`, or drops it entirely when
                // `getInserting()` is false and `useNode()` takes the branch.
                // So the ref has to be both stable and known *before* use.
                let r = match self.services.get("__node_constructor") {
                    Some(&r) => r,
                    None => {
                        let r = self.new_holder("Lkotlin/jvm/functions/Function0;");
                        self.name_ref(r, "LayoutNode");
                        self.services.insert("__node_constructor".into(), r);
                        r
                    }
                };
                self.pending_kind = r;
                Value::Ref(r)
            }
            // The property setters, same story: one shared Function2 each, named
            // by the field the accessor reads.
            (
                "androidx/compose/ui/node/ComposeUiNode$Companion",
                "getSetMeasurePolicy"
                | "getSetModifier"
                | "getSetCompositeKeyHash"
                | "getSetResolvedCompositionLocals"
                | "getSetDensity"
                | "getSetLayoutDirection"
                | "getSetViewConfiguration"
                | "getApplyOnDeactivatedNodeAssertion",
            ) => {
                // Same identity trick: one stable object per setter, named on
                // creation, so `Updater.set-impl` can read the property name off
                // the ref the call site passed.
                let prop = name
                    .trim_start_matches("getSet")
                    .trim_start_matches("getApplyOn")
                    .to_string();
                let key = format!("__node_setter:{prop}");
                let r = match self.services.get(&key) {
                    Some(&r) => r,
                    None => {
                        let r = self.new_holder("Lkotlin/jvm/functions/Function2;");
                        self.name_ref(r, &prop);
                        self.services.insert(key, r);
                        r
                    }
                };
                Value::Ref(r)
            }
            // `useNode` takes no arguments and returns nothing -- it is
            // declared `useNode:()V`. The old shim read args[1] for the node
            // kind and so always logged "?". The kind comes from the Function0
            // the call site fetched beforehand and held in a register.
            ("androidx/compose/runtime/Composer", "useNode" | "useNodeUnmodified") => {
                let kind = self
                    .ref_name(self.pending_kind)
                    .unwrap_or("LayoutNode")
                    .to_string();
                self.node_open(&kind);
                Value::Void
            }
            // The other half of the same branch. `getInserting()` decides
            // between these two; both mean "a node starts here".
            ("androidx/compose/runtime/Composer", "createNode") => {
                let kind = args
                    .get(1)
                    .map(|v| v.as_ref())
                    .and_then(|r| self.ref_name(r).map(|s| s.to_string()))
                    .unwrap_or_else(|| {
                        self.ref_name(self.pending_kind)
                            .unwrap_or("LayoutNode")
                            .to_string()
                    });
                self.node_open(&kind);
                Value::Void
            }
            // The composition is inserting, not reusing: there is no node to
            // reuse yet, and reporting false sends `useNode()` down a path that
            // expects a slot we never wrote.
            ("androidx/compose/runtime/Composer", "getInserting") => Value::Int(1),
            ("androidx/compose/runtime/Composer", "startReusableNode") => Value::Void,
            ("androidx/compose/runtime/Composer", "endNode") => {
                self.node_close();
                Value::Void
            }
            // The node payload. `Updater.set-impl` is where a node's properties
            // actually land -- measured from the bytecode at 0x3aa5b0:
            //   updateRememberedValue(value); apply(value, setter)
            // The `Function2` is the setter, so its identity names the property.
            ("androidx/compose/runtime/Updater", "set-impl") => {
                if let (Some(v), Some(s)) = (args.get(1), args.get(2)) {
                    let prop = self
                        .ref_name(s.as_ref())
                        .unwrap_or("property")
                        .to_string();
                    let rendered = self.describe(v);
                    self.node_prop(&prop, &rendered);
                }
                Value::Void
            }
            ("androidx/compose/runtime/Updater", "constructor-impl" | "init-impl") => {
                args.first().cloned().unwrap_or(Value::Ref(0))
            }
            ("androidx/compose/runtime/Updater", "reconcile-impl") => Value::Void,
            // Applier is how the Composer is told what was emitted. The base
            // class throws invalidApplier() from beginNode, which is how a
            // composition dies once it actually reaches a node -- so the
            // default applier has to exist and record.
            ("androidx/compose/runtime/Applier", "beginNode") => Value::Void,
            ("androidx/compose/runtime/Applier", "endNode") => Value::Void,
            // The rest of Applier is the mutation protocol. Nothing mutates
            // the tree here -- this is one composition, recorded once.
            _ if class == "androidx/compose/runtime/Applier" => Value::Void,
            // ScatterMap.get probes with a slot index masked by _capacity. On
            // a real map that terminates; invoked on a null receiver the
            // capacity reads 0, the index never advances and the lookup spins
            // until the step budget runs out -- a hang, not a crash, which is
            // the worst kind to diagnose.
            //
            // The receiver is null because our Composer is a bare holder with
            // no fields, so every field Compose reads off it is null too. A
            // lookup against no map has no entry, so null is the truthful
            // answer. Anything that genuinely needs the map wants a Recomposer
            // and a Composition, which is the next subsystem.
            _ if class == "androidx/collection/ScatterMap"
                && matches!(name, "get" | "getOrDefault")
                && args.first().map(|v| v.as_ref()) == Some(0) =>
            {
                Value::Ref(0)
            }
            // Compose's snapshot consistency checks. These only run when the
            // snapshot machinery is unhappy -- a state being read outside a
            // valid snapshot -- and there is no snapshot here to be unhappy
            // about. Left to run, the first one aborts the composition with an
            // IllegalStateException that says nothing we can act on.
            _ if class.starts_with("androidx/compose/runtime/snapshots/SnapshotKt")
                && name.ends_with("Error") =>
            {
                Value::Void
            }
            // An inline value class is mangled with a dash; this one packs
            // the window's width and height as two floats. A window that does
            // not exist has no size, and zero is what an absent one means.
            _ if class.ends_with("WindowInfo") && name.starts_with("getContainerSize") => {
                Value::Long(0)
            }
            // Kotlin's lateinit guard. The getter compiles to
            //   sfield; if-eqz -> throwUninitializedProperty
            // so the read already happened by the time we're called; returning
            // lets the caller use that (unset) value rather than abort.
            // Both spellings exist in the wild: the property getter calls
            // throwUninitializedPropertyAccessException, and the $delegate
            // path calls throwUninitializedProperty.
            ("kotlin/jvm/internal/Intrinsics", "throwUninitializedProperty")
            | ("kotlin/jvm/internal/Intrinsics", "throwUninitializedPropertyAccessException")
            | ("kotlin/jvm/internal/Intrinsics", "checkNotNullExpressionValue") => Value::Void,
            ("kotlin/jvm/internal/Intrinsics", "checkNotNull") => {
                args.first().cloned().unwrap_or(Value::Ref(0))
            }
            // Dagger/Hilt assertion helpers. They exist to abort startup when
            // a component graph is misconfigured; since there is no real graph
            // here, treating them as satisfied is what lets startup continue.
            ("dagger/hilt/internal/Preconditions", "checkState") | ("dagger/internal/Preconditions", "checkState") => {
                Value::Void
            }
            ("dagger/hilt/internal/Preconditions", "checkNotNull")
            | ("dagger/internal/Preconditions", "checkNotNull")
            | ("dagger/hilt/internal/Preconditions", "checkBuilderRequirement") => {
                args.first().cloned().unwrap_or(Value::Ref(0))
            }
            _ => {
                // `isAtLeast` is checked during registration, where AndroidX
                // requires the owner to *not* be STARTED yet ("must call
                // register before they are STARTED"). We present a fresh,
                // pre-started lifecycle, so the answer is false. Bridge methods
                // vary the declaring class, so match on the name.
                if name == "isAtLeast" {
                    Value::Int(0)
                } else {
                    return None;
                }
            }
        };
        Some(r)
    }

    /// Caller-collected invoke arguments are in *register words*: a long or
    /// double occupies two slots (value + padding). Internal callers pass
    /// one Value per parameter. Strip the padding slots when the argument
    /// count matches the word count, so `fill$default([J,J,I,I,I,Object)`
    /// does not feed its from/to/mask slots from the long's padding register.
    fn normalize_wide_args(args: Vec<Value>, params: &[String], has_receiver: bool) -> Vec<Value> {
        let logical = params.len() + has_receiver as usize;
        let words: usize =
            params.iter().map(|p| if p == "J" || p == "D" { 2 } else { 1 }).sum::<usize>()
                + has_receiver as usize;
        if args.len() != words || words == logical {
            return args;
        }
        let mut out: Vec<Value> = Vec::with_capacity(logical);
        let mut it = args.into_iter();
        if has_receiver {
            if let Some(r) = it.next() {
                out.push(r);
            }
        }
        for p in params {
            match it.next() {
                Some(v) => out.push(v),
                None => break,
            }
            if p == "J" || p == "D" {
                it.next();
            }
        }
        out
    }

    /// Resolve a call site and invoke it.
    ///
    /// Non-virtual forms already name the exact method in their method_id, so
    /// they are called directly. `invoke-virtual` has to find the receiver
    /// class's override, matched on the call site's full signature.
    fn dispatch(
        &mut self,
        dex_id: usize,
        op: u8,
        mid: MethodIdx,
        args: Vec<Value>,
        depth: usize,
    ) -> Result<Value, Trap> {
        let saved = self.cur;
        self.cur = dex_id;

        // Intercept framework methods whose real bytecode we can't satisfy.
        let args = {
            let site = &self.d().methods[mid as usize];
            let cls = self.d().class_name(site.class as TypeIdx);
            let mname = self.d().string(site.name).to_string();
            let params: Vec<String> = self
                .d()
                .proto(site.proto)
                .map(|p| p.params.iter().map(|&t| self.d().type_name(t).to_string()).collect())
                .unwrap_or_default();
            let is_static = matches!(op, 0x71 | 0x75);
            let args = Self::normalize_wide_args(args, &params, !is_static);
            if let Some(v) = self.framework_override(&cls, &mname, &args) {
                self.cur = saved;
                return Ok(v);
            }
            args
        };

        // invoke-interface resolves on the receiver's runtime class, exactly
        // like invoke-virtual -- the method_id names an abstract interface
        // method with no code, so dispatching straight to it silently does
        // nothing. That swallowed every Kotlin lambda and every Compose
        // composable body.
        let result = if matches!(op, 0x6e | 0x72 | 0x74 | 0x78) {
            let name = self.d().string(self.d().methods[mid as usize].name).to_string();
            let sig = self.sig_in(&self.d().methods[mid as usize]);
            // Resolve against the receiver's own file, not the caller's. A
            // Compose lambda allocated in classes2.dex is still being invoked
            // from a method in classes.dex, and reading its class index there
            // names an unrelated class -- so the call silently found nothing.
            let recv = args
                .first()
                .and_then(|v| self.obj(v.as_ref()))
                .map(|o| (o.dex, o.class_idx));
            match recv.and_then(|(rd, rc)| self.lookup(rd, rc, &name, Some(&sig))) {
                Some((d, enc, m)) => self.exec_resolved(d, enc, m, args, depth + 1),
                None => self.exec(dex_id, mid, args, depth + 1),
            }
        } else {
            self.exec(dex_id, mid, args, depth + 1)
        };
        self.cur = saved;
        // AppCompatDelegate's theme-feature validation throws when the
        // modelled theme doesn't carry windowActionBar & friends — values
        // that live in resources.arsc, which we don't parse. The rest of
        // AppCompat works fine without a decor view, so treat those two
        // exact complaints as "checked, and fine" instead of aborting the
        // Activity's onCreate (which also skips FragmentManager attach).
        if let Err(Trap::Throw(ref e)) = result {
            let txt = self.exception_text(e);
            if txt.contains("Theme.AppCompat theme")
                || txt.contains("AppCompat does not support the current theme features")
            {
                eprintln!("apknative: (modelled theme) ignoring AppCompat check: {txt}");
                let ret = self.dexes[dex_id]
                    .proto(self.dexes[dex_id].methods[mid as usize].proto)
                    .map(|pr| self.dexes[dex_id].type_name(pr.ret).to_string())
                    .unwrap_or_else(|| "V".into());
                return Ok(match ret.as_str() {
                    "Z" | "B" | "C" | "S" | "I" => Value::Int(0),
                    "J" => Value::Long(0),
                    "F" => Value::Float(0.0),
                    "D" => Value::Double(0.0),
                    "V" => Value::Void,
                    _ => Value::Ref(0),
                });
            }
        }
        result
    }

    /// Lazily attach an `elems` payload to an object we allocated as null
    /// (framework constructors we don't model often return uninitialised).
    ///
    /// The payload must land on the app's own object: a fresh holder looks
    /// fine for one call, but the next call on the same receiver would create
    /// yet another empty one, so a set built through `add` reads back empty
    /// forever.
    fn ensure_holder(&mut self, r: u32, class: &str) -> u32 {
        if r != 0 {
            if let Some(o) = self.heap.get_mut(r as usize) {
                if o.elems.is_none() {
                    o.elems = Some(Vec::new());
                }
                return r;
            }
        }
        let t = self.type_index_for(&Self::descriptor(&class.replace('/', ".")));
        let idx = self.alloc(t);
        self.heap[idx as usize].elems = Some(Vec::new());
        idx
    }

    /// Build `Thread.getStackTrace()` from the interpreted call stack.
    ///
    /// The shim itself has no frame (framework methods are answered from
    /// `builtin` without entering `exec_body`), so the innermost entry is the
    /// method that called it -- which is exactly what the JVM's array starts
    /// with after the `getStackTrace` frame. Kotlin's null-check intrinsic
    /// scans for the first frame outside itself, so order and class names
    /// have to agree: both sides use the DEX's slashed form.
    fn stack_trace(&mut self) -> Value {
        let t = self.type_index_for("Ljava/lang/StackTraceElement;");
        let frames: Vec<(usize, MethodIdx)> = self.frames.iter().rev().cloned().collect();
        let mut elems = Vec::with_capacity(frames.len());
        for (dex, mid) in frames {
            let m = &self.dexes[dex].methods[mid as usize];
            // Dotted, like the JVM's StackTraceElement: Kotlin compares this
            // against Class.getName(), which is dotted too.
            let class_name = self.dexes[dex]
                .class_name(m.class as TypeIdx)
                .replace('/', ".");
            let method_name = self.dexes[dex].string(m.name).to_string();
            let cn = self.new_string(&class_name);
            let mn = self.new_string(&method_name);
            let r = self.alloc(t);
            let o = &mut self.heap[r as usize];
            o.fields.insert(
                "java.lang.StackTraceElement:className".into(),
                Value::Ref(cn),
            );
            o.fields.insert(
                "java.lang.StackTraceElement:methodName".into(),
                Value::Ref(mn),
            );
            elems.push(Value::Ref(r));
        }
        let a = self.new_array(t, elems.len());
        self.heap[a as usize].elems = Some(elems);
        Value::Ref(a)
    }

    /// The handler address for an exception thrown at `pc`, or `None` to
    /// propagate it out of this frame.
    ///
    /// Type indices are DEX-local, so a catch clause's type is compared by
    /// name against the exception's own class chain rather than by index.
    fn find_handler(&self, code: &CodeItem, pc: usize, e: &Value) -> Option<usize> {
        for t in &code.tries {
            let start = t.start_addr as usize;
            if pc < start || pc >= start + t.insn_count as usize {
                continue;
            }
            for h in code.catch_clauses(t.handler_off).unwrap_or(&[]) {
                match h.type_idx {
                    None => return Some(h.addr as usize),
                    Some(ti) => {
                        if self.is_instance_named(e.as_ref(), self.d().type_name(ti)) {
                            return Some(h.addr as usize);
                        }
                    }
                }
            }
            return None;
        }
        None
    }

    /// A `java.io.File` for `path`: a holder carrying the path string.
    /// A modelled TypedArray with `len` present attributes. Values are
    /// not modelled (they live in resources.arsc), so getters answer with
    /// presence-consistent defaults: booleans true, numbers zero.
    fn new_typed_array(&mut self, len: usize) -> u32 {
        let h = self.new_holder("Landroid/content/res/TypedArray;");
        if let Some(o) = self.heap.get_mut(h as usize) {
            o.fields.insert("ta:len".into(), Value::Int(len as i32));
            o.elems = Some(vec![Value::Int(0); len]);
        }
        h
    }

    /// Length of the first int[]-shaped argument after the receiver.
    fn styleable_len(&self, args: &[Value]) -> usize {
        for a in args.iter().skip(1) {
            if let Value::Ref(r) = a {
                if let Some(o) = self.heap.get(*r as usize) {
                    if let Some(elems) = &o.elems {
                        if elems.iter().all(|v| matches!(v, Value::Int(_))) {
                            return elems.len();
                        }
                    }
                }
            }
        }
        0
    }

    fn new_file(&mut self, path: &str) -> u32 {
        let r = self.new_holder("Ljava/io/File;");
        let s = self.new_string(path);
        self.heap[r as usize]
            .fields
            .insert("java.io.File:path".into(), Value::Ref(s));
        r
    }

    fn file_path(&self, r: u32) -> Option<String> {
        self.heap
            .get(r as usize)
            .and_then(|o| o.fields.get("java.io.File:path"))
            .and_then(|v| self.string_text(v))
            .map(str::to_string)
    }

    /// A Java exception ready to throw: the object carries its message, so a
    /// catch handler or the final report can both read it.
    fn throw_java(&mut self, desc: &str, msg: &str) -> Trap {
        let r = self.new_holder(desc);
        let m = self.new_string(msg);
        self.heap[r as usize]
            .fields
            .insert("detailMessage".into(), Value::Ref(m));
        Trap::Throw(Value::Ref(r))
    }

    /// Is heap ref `r` an instance of the class named `desc`? Walks the
    /// object's own DEX, because its class index means nothing in another.
    ///
    /// Framework exception classes (`java.io.IOException` and friends) are
    /// not defined in any app DEX, so the walk leaves the DEX at the first
    /// framework type and would never reach the `IOException` an app is
    /// actually catching. `framework_superclass` supplies those links.
    fn is_instance_named(&self, r: u32, desc: &str) -> bool {
        let Some(o) = self.obj(r) else { return false };
        let mut name = self.dexes[o.dex].type_name(o.class_idx).to_string();
        for _ in 0..64 {
            if name == desc {
                return true;
            }
            let resolved = self.resolve_class_any(&name);
            let next = resolved
                .and_then(|(d, t)| {
                    let cd = self.dexes[d].class_def(t)?;
                    if cd.superclass_idx == NO_INDEX {
                        None
                    } else {
                        Some(self.dexes[d].type_name(cd.superclass_idx).to_string())
                    }
                })
                .or_else(|| framework_superclass(&name).map(str::to_string));
            match next {
                Some(n) => name = n,
                None => return false,
            }
        }
        false
    }

    /// Invoke a `Function0`'s own `invoke()`. The lambda body is real app
    /// bytecode; resolving on the object's runtime class -- which may live in
    /// a different DEX than the caller -- is the whole trick.
    fn call_function0(&mut self, r: u32) -> Value {
        let Some(o) = self.obj(r).map(|o| (o.dex, o.class_idx)) else {
            return Value::Ref(0);
        };
        match self.lookup(o.0, o.1, "invoke", Some("()Ljava/lang/Object;")) {
            Some((d, enc, m)) => {
                self.exec_resolved(d, enc, m, vec![Value::Ref(r)], 1)
                    .unwrap_or(Value::Ref(0))
            }
            None => Value::Ref(0),
        }
    }

    fn ensure_cell(&mut self, r: u32, class: &str) -> u32 {
        // Same rule as ensure_holder: the cell belongs to the receiver, or
        // every read would look at a different object than the last write.
        if r != 0 {
            if let Some(o) = self.heap.get_mut(r as usize) {
                if o.value.is_none() {
                    o.value = Some(Value::Int(0));
                }
                return r;
            }
        }
        self.new_cell(&Self::descriptor(&class.replace('/', ".")), Value::Int(0))
    }

    /// Borrow a heap object by reference, rejecting null and out-of-range refs.
///
/// Stubbed framework methods return null or placeholder values, so the app's
/// own code will happily dereference something we never allocated. Returning
/// `None` lets execution degrade instead of aborting the process.
pub fn obj(&self, r: u32) -> Option<&Object> {
    if r == 0 || r as usize >= self.heap.len() {
        return None;
    }
    self.heap.get(r as usize)
}

/// Render one `%`-conversion for the `String.format` shim.
    fn format_one(&self, spec: char, width: usize, v: &Value) -> String {
        let body = match spec {
            'd' | 'x' | 'X' | 'o' => match spec {
                'x' => format!("{:x}", v.as_int()),
                'X' => format!("{:X}", v.as_int()),
                'o' => format!("{:o}", v.as_int()),
                _ => v.as_int().to_string(),
            },
            'f' => format!("{}", v.as_int() as f64),
            'b' => (v.as_int() != 0 || matches!(v, Value::Ref(r) if *r != 0)).to_string(),
            _ => self.describe(v),
        };
        if body.chars().count() >= width {
            body
        } else {
            format!("{}{}", " ".repeat(width - body.chars().count()), body)
        }
    }

    /// Name a thrown object's class, which is usually the most useful part of the
    /// diagnostic — it tells us which framework call the app was attempting.
    fn exception_text(&self, v: &Value) -> String {
        match self.obj(v.as_ref()) {
            Some(o) => {
                // Name the class in the exception's own DEX: the throw may
                // happen while another file is current.
                let mut s = self.dexes[o.dex].class_name(o.class_idx).to_string();
                if let Some(Value::Ref(m)) = o.fields.get("detailMessage") {
                    if let Some(msg) = self.heap.get(*m as usize).and_then(|o| o.string.as_deref()) {
                        s.push_str(": ");
                        s.push_str(msg);
                    }
                }
                s
            }
            None => self.describe(v),
        }
    }

    /// Log framework methods that fell through to the default return value.
    ///
    /// This is how you discover which parts of the Android surface an app
    /// actually needs: run it with `APKNATIVE_TRACE_MISSING=1` and collect the
    /// set. Enable it with `APKNATIVE_TRACE_MISSING=1`.
    fn note_missing(&self, class: &str, sig: &str) {
        use std::sync::OnceLock;
        static ON: OnceLock<bool> = OnceLock::new();
        if !*ON.get_or_init(|| std::env::var_os("APKNATIVE_TRACE_MISSING").is_some()) {
            return;
        }
        eprintln!("missing shim: {class}.{sig}");
    }

    fn describe(&self, v: &Value) -> String {
        match self.string_text(v) {
            Some(s) => s.to_string(),
            None => match v {
                Value::Int(i) => i.to_string(),
                Value::Long(l) => l.to_string(),
                Value::Ref(0) | Value::Void => "null".into(),
                Value::Ref(r) => format!("object#{r}"),
                _ => "?".into(),
            },
        }
    }

    // ---- built-in shims --------------------------------------------------

    fn builtin(&mut self, mid: MethodIdx, args: Vec<Value>) -> Result<Value, Trap> {
        let m = &self.d().methods[mid as usize];
        let class = self.d().class_name(m.class as TypeIdx);
        let name = self.d().string(m.name).to_string();
        let ret = self.d().type_name(self.d().proto(m.proto).unwrap().ret).to_string();
        // The callee's own signature. javac calls StringBuilder.append(Z)
        // directly, so the only place the boolean-ness survives is here -- a
        // Value::Int(1) is otherwise indistinguishable from the integer 1.
        let sig = self.sig_in(m);

        // Several branches below compare dotted names; older ones expect the
        // DEX's slashed form. Carry both: `class` raw, `cdot` dotted.
        let cdot = class.replace('/', ".");

        // new String(source): the copy is the whole point -- two instances
        // with the same content are equal but not identical.
        if class == "java/lang/String" && name == "<init>" {
            if let Some(recv) = args.first().map(|v| v.as_ref()) {
                let copy = args.get(1).and_then(|v| self.string_text(v)).map(str::to_string);
                if let Some(o) = self.heap.get_mut(recv as usize) {
                    o.string = Some(copy.unwrap_or_default());
                }
            }
            return Ok(Value::Void);
        }
        // ---- java.io, modelled on the real filesystem -------------------
        //
        // File objects carry their path; streams live in `self.streams`
        // keyed by the object's ref. A read loop is `while (n >= 0)`, so the
        // one thing that must never lie is EOF: `read` returns -1 exactly
        // when the bytes run out.
        if cdot == "java.io.File" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            match name.as_str() {
                "<init>" => {
                    let path = match args.get(1) {
                        Some(v) if self.file_path(v.as_ref()).is_some() => {
                            let parent = self.file_path(v.as_ref()).unwrap_or_default();
                            let child = args
                                .get(2)
                                .and_then(|v| self.string_text(v))
                                .unwrap_or("");
                            format!("{parent}/{child}")
                        }
                        Some(v) => {
                            let base = self.string_text(v).unwrap_or("").to_string();
                            match args.get(2).and_then(|v| self.string_text(v)) {
                                Some(child) => format!("{base}/{child}"),
                                None => base,
                            }
                        }
                        None => String::new(),
                    };
                    let s = self.new_string(&path);
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        o.fields.insert("java.io.File:path".into(), Value::Ref(s));
                    }
                    return Ok(Value::Void);
                }
                "mkdirs" | "mkdir" => {
                    let ok = self
                        .file_path(recv)
                        .map(|p| std::fs::create_dir_all(p).is_ok())
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(ok)));
                }
                "exists" => {
                    let e = self.file_path(recv).map(|p| std::path::Path::new(&p).exists());
                    return Ok(Value::Int(i32::from(e.unwrap_or(false))));
                }
                "isDirectory" => {
                    let d = self.file_path(recv).map(|p| std::path::Path::new(&p).is_dir());
                    return Ok(Value::Int(i32::from(d.unwrap_or(false))));
                }
                "isFile" => {
                    let f = self.file_path(recv).map(|p| std::path::Path::new(&p).is_file());
                    return Ok(Value::Int(i32::from(f.unwrap_or(false))));
                }
                "length" => {
                    let n = self
                        .file_path(recv)
                        .and_then(|p| std::fs::metadata(p).ok())
                        .map(|m| m.len() as i64)
                        .unwrap_or(0);
                    return Ok(Value::Long(n));
                }
                "delete" => {
                    let ok = self
                        .file_path(recv)
                        .map(|p| {
                            std::fs::remove_file(&p).is_ok() || std::fs::remove_dir(&p).is_ok()
                        })
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(ok)));
                }
                "getName" => {
                    let n = self
                        .file_path(recv)
                        .and_then(|p| p.rsplit('/').next().map(str::to_string))
                        .unwrap_or_default();
                    let s = self.new_string(&n);
                    return Ok(Value::Ref(s));
                }
                "getPath" | "getAbsolutePath" | "getCanonicalPath" | "toString" => {
                    let p = self.file_path(recv).unwrap_or_default();
                    let s = self.new_string(&p);
                    return Ok(Value::Ref(s));
                }
                "getParentFile" => {
                    let parent = self
                        .file_path(recv)
                        .and_then(|p| p.rsplit_once('/').map(|(d, _)| d.to_string()))
                        .unwrap_or_default();
                    let f = self.new_file(&parent);
                    return Ok(Value::Ref(f));
                }
                "listFiles" | "list" => {
                    let names: Vec<String> = self
                        .file_path(recv)
                        .and_then(|p| std::fs::read_dir(p).ok())
                        .map(|rd| {
                            rd.filter_map(|e| e.ok())
                                .map(|e| e.file_name().to_string_lossy().into_owned())
                                .collect()
                        })
                        .unwrap_or_default();
                    let t = self.type_index_for("Ljava/io/File;");
                    let a = self.new_array(t, names.len());
                    let mut elems = Vec::with_capacity(names.len());
                    for n in names {
                        if name == "list" {
                            elems.push(Value::Ref(self.new_string(&n)));
                        } else {
                            let base = self.file_path(recv).unwrap_or_default();
                            let f = self.new_file(&format!("{base}/{n}"));
                            elems.push(Value::Ref(f));
                        }
                    }
                    self.heap[a as usize].elems = Some(elems);
                    return Ok(Value::Ref(a));
                }
                _ => {}
            }
        }
        if cdot == "java.io.FileInputStream" && name == "<init>" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let path = args.get(1).and_then(|v| self.file_path(v.as_ref()));
            let data = path.as_ref().and_then(|p| std::fs::read(p).ok());
            return match data {
                Some(d) => {
                    self.streams.insert(recv, Stream { data: d, pos: 0 });
                    Ok(Value::Void)
                }
                // Java throws here, and apps catch it: pretending the file is
                // empty would send them down the "parse nothing" path instead.
                None => Err(self.throw_java(
                    "Ljava/io/FileNotFoundException;",
                    &format!("{} (No such file or directory)", path.unwrap_or_default()),
                )),
            };
        }
        if matches!(
            cdot.as_str(),
            "java.io.InputStreamReader"
                | "java.io.BufferedReader"
                | "java.io.FileReader"
                | "java.io.StringReader"
                | "java.io.LineNumberReader"
        ) && name == "<init>"
        {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let src = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
            if let Some(o) = self.heap.get_mut(recv as usize) {
                o.fields.insert("java.io.Reader:in".into(), Value::Ref(src));
            }
            return Ok(Value::Void);
        }
        if cdot == "java.io.Reader" && name == "read" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let arr = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
            // Follow the wrapper chain (BufferedReader -> InputStreamReader ->
            // the stream) to the object that actually holds bytes.
            let mut cur = recv;
            let mut stream = None;
            for _ in 0..8 {
                if self.streams.contains_key(&cur) {
                    stream = Some(cur);
                    break;
                }
                cur = self
                    .heap
                    .get(cur as usize)
                    .and_then(|o| o.fields.get("java.io.Reader:in"))
                    .map(|v| v.as_ref())
                    .unwrap_or(0);
                if cur == 0 {
                    break;
                }
            }
            let Some(sr) = stream else { return Ok(Value::Int(-1)) };
            let cap = self
                .heap
                .get(arr as usize)
                .and_then(|o| o.elems.as_ref())
                .map(|e| e.len())
                .unwrap_or(0);
            let st = self.streams.get_mut(&sr).unwrap();
            if st.pos >= st.data.len() || cap == 0 {
                return Ok(Value::Int(-1));
            }
            // Decode one whole UTF-8 char at a time so a multi-byte
            // character split across reads is never mangled.
            let mut chars: Vec<char> = Vec::new();
            while chars.len() < cap && st.pos < st.data.len() {
                let rest = &st.data[st.pos..];
                let n = match rest[0] {
                    b if b < 0x80 => 1,
                    b if b >> 5 == 0b110 => 2,
                    b if b >> 4 == 0b1110 => 3,
                    b if b >> 3 == 0b11110 => 4,
                    _ => 1,
                };
                let n = n.min(rest.len());
                let Ok(s) = std::str::from_utf8(&rest[..n]) else { break };
                if let Some(c) = s.chars().next() {
                    chars.push(c);
                }
                st.pos += n;
            }
            if let Some(o) = self.heap.get_mut(arr as usize) {
                if let Some(elems) = o.elems.as_mut() {
                    for (i, c) in chars.iter().enumerate() {
                        if i < elems.len() {
                            elems[i] = Value::Int(*c as i32);
                        }
                    }
                }
            }
            return Ok(Value::Int(chars.len() as i32));
        }
        if cdot == "java.io.Writer" && name == "write" {
            // The call site is often typed as the Writer interface even
            // though the object is a StringWriter: reuse its buffer model.
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            if let Some(buf) = self
                .heap
                .get(recv as usize)
                .and_then(|o| o.fields.get("java.io.StringWriter:buf"))
                .cloned()
            {
                let mut text = String::new();
                match args.get(1) {
                    Some(Value::Ref(a)) => {
                        let off = args.get(2).map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
                        let len = args.get(3).map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
                        if let Some(elems) =
                            self.heap.get(*a as usize).and_then(|o| o.elems.as_ref())
                        {
                            for i in off..(off + len).min(elems.len()) {
                                if let Some(c) = char::from_u32(elems[i].as_int() as u32) {
                                    text.push(c);
                                }
                            }
                        }
                    }
                    Some(v) => text = self.string_text(v).unwrap_or("").to_string(),
                    None => {}
                }
                let cur = self.string_text(&buf).unwrap_or("").to_string();
                let full = format!("{cur}{text}");
                let ns = self.new_string(&full);
                if let Some(o) = self.heap.get_mut(recv as usize) {
                    o.fields.insert("java.io.StringWriter:buf".into(), Value::Ref(ns));
                }
                return Ok(Value::Void);
            }
            return Ok(Value::Void);
        }
        if cdot == "java.io.Closeable" && name == "close" {
            return Ok(Value::Void);
        }
        if cdot == "java.lang.Thread" && name == "setDaemon" {
            return Ok(Value::Void);
        }
        if cdot == "java.lang.Thread" && name == "start" {
            // Queue the target for the frame pump: game loops and worker
            // threads get cooperative slices in frame() instead of being
            // dropped (or, worse, run to completion synchronously).
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let target = self
                .heap
                .get(recv as usize)
                .and_then(|o| o.fields.get("thread:target"))
                .map(|v| v.as_ref())
                .filter(|&r| r != 0)
                .unwrap_or(recv);
            if target != 0 {
                self.spawned_runnables.push_back(target);
            }
            return Ok(Value::Void);
        }
        if cdot == "java.lang.Throwable" && name == "getStackTrace" {
            let t = self.type_index_for("Ljava/lang/StackTraceElement;");
            let a = self.new_array(t, 0);
            return Ok(Value::Ref(a));
        }
        if cdot == "java.lang.Throwable" && name == "setStackTrace" {
            return Ok(Value::Void);
        }
        if cdot == "java.util.regex.Pattern" && name == "compile" {
            let p = args
                .first()
                .and_then(|v| self.string_text(v))
                .unwrap_or("")
                .to_string();
            let idx = self.new_holder("Ljava/util/regex/Pattern;");
            self.heap[idx as usize].string = Some(p);
            return Ok(Value::Ref(idx));
        }
        if cdot == "java.util.Arrays" && name == "copyOfRange" {
            let src = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let from = args.get(1).map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
            let to = args.get(2).map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
            let elems = self
                .obj(src)
                .and_then(|o| o.elems.clone())
                .unwrap_or_default();
            let slice: Vec<Value> = elems
                .get(from.min(elems.len())..to.min(elems.len()))
                .map(|s| s.to_vec())
                .unwrap_or_default();
            let t = self
                .obj(src)
                .map(|o| o.class_idx)
                .unwrap_or_else(|| self.type_index_for("Ljava/lang/Object;"));
            let a = self.new_array(t, slice.len());
            self.heap[a as usize].elems = Some(slice);
            return Ok(Value::Ref(a));
        }
        if cdot == "java.io.StringWriter" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            match name.as_str() {
                "<init>" => {
                    let s = self.new_string("");
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        o.fields.insert("java.io.StringWriter:buf".into(), Value::Ref(s));
                    }
                    return Ok(Value::Void);
                }
                "write" => {
                    // write([CII) or write(String)
                    let mut text = String::new();
                    match args.get(1) {
                        Some(Value::Ref(a)) => {
                            let off = args.get(2).map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
                            let len = args.get(3).map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
                            if let Some(elems) =
                                self.heap.get(*a as usize).and_then(|o| o.elems.as_ref())
                            {
                                for i in off..(off + len).min(elems.len()) {
                                    if let Some(c) = char::from_u32(elems[i].as_int() as u32) {
                                        text.push(c);
                                    }
                                }
                            }
                        }
                        Some(v) => {
                            text = self.string_text(v).unwrap_or("").to_string();
                        }
                        None => {}
                    }
                    let cur = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("java.io.StringWriter:buf"))
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let full = format!("{cur}{text}");
                    let ns = self.new_string(&full);
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        o.fields.insert("java.io.StringWriter:buf".into(), Value::Ref(ns));
                    }
                    return Ok(Value::Void);
                }
                "toString" => {
                    let buf = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("java.io.StringWriter:buf"))
                        .cloned()
                        .unwrap_or(Value::Ref(0));
                    return Ok(buf);
                }
                "close" | "flush" => return Ok(Value::Void),
                _ => {}
            }
        }

        // ---- Android surface: storage and the WebView shell --------------
        if cdot == "android.content.Context" {
            match name.as_str() {
                "getSharedPreferences" => {
                    let n = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("default")
                        .to_string();
                    let p = self.service(&format!("Landroid/content/SharedPreferences;#name={n}"));
                    return Ok(p);
                }
                "getFilesDir" => {
                    let p = self.data_dir.to_string_lossy().to_string();
                    let f = self.new_file(&p);
                    return Ok(Value::Ref(f));
                }
                "getCacheDir" => {
                    let p = self.data_dir.join("cache").to_string_lossy().to_string();
                    let f = self.new_file(&p);
                    return Ok(Value::Ref(f));
                }
                "obtainStyledAttributes" => {
                    let len = self.styleable_len(&args);
                    let h = self.new_typed_array(len);
                    return Ok(Value::Ref(h));
                }
                "getString" | "getText" => {
                    let st = self.new_string("");
                    return Ok(Value::Ref(st));
                }
                "getAssets" => {
                    let a = self.new_holder("Landroid/content/res/AssetManager;");
                    return Ok(Value::Ref(a));
                }
                _ => {}
            }
        }
        if cdot == "android.content.res.AssetManager" && name == "open" {
            let n = args
                .get(1)
                .and_then(|v| self.string_text(v))
                .unwrap_or("")
                .to_string();
            let data = self.assets.get(&n).cloned().unwrap_or_default();
            let t = self.type_index_for("Ljava/io/InputStream;");
            let r = self.alloc(t);
            self.streams.insert(r, Stream { data, pos: 0 });
            return Ok(Value::Ref(r));
        }
        // ---- android.net.Uri ---------------------------------------------
        // Host/scheme checks gate real app paths (Wynk's `X/q.d(Uri)` decides
        // whether to inject its bridge script), so a Uri has to answer as
        // the URI it was parsed from, not as a null.
        if cdot == "android.net.Uri" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            match name.as_str() {
                "parse" => {
                    let raw = args
                        .first()
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let r = self.new_uri(&raw);
                    return Ok(Value::Ref(r));
                }
                "fromFile" => {
                    let p = args
                        .first()
                        .and_then(|v| self.file_path(v.as_ref()))
                        .unwrap_or_default();
                    let r = self.new_uri(&format!("file://{p}"));
                    return Ok(Value::Ref(r));
                }
                "getScheme" | "getHost" | "getPath" | "getQuery" | "getFragment"
                | "getAuthority" | "getEncodedPath" | "getEncodedQuery" => {
                    let part = match name.as_str() {
                        "getScheme" => "scheme",
                        "getHost" => "host",
                        "getPath" | "getEncodedPath" => "path",
                        "getQuery" | "getEncodedQuery" => "query",
                        "getFragment" => "fragment",
                        _ => "authority",
                    };
                    let key = format!("android.net.Uri:{part}");
                    let v = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get(&key))
                        .cloned()
                        .unwrap_or(Value::Ref(0));
                    // Android returns null for an absent query/fragment.
                    return Ok(v);
                }
                "getPort" => {
                    let v = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("android.net.Uri:port"))
                        .cloned()
                        .unwrap_or(Value::Int(-1));
                    return Ok(v);
                }
                "getLastPathSegment" => {
                    let p = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("android.net.Uri:path"))
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let last = p.rsplit('/').next().unwrap_or("").to_string();
                    let s = self.new_string(&last);
                    return Ok(Value::Ref(s));
                }
                "getPathSegments" => {
                    let p = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("android.net.Uri:path"))
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let list = self.new_holder("Ljava/util/ArrayList;");
                    let mut elems = Vec::new();
                    for seg in p.split('/').filter(|s| !s.is_empty()) {
                        let s = self.new_string(seg);
                        elems.push(Value::Ref(s));
                    }
                    self.heap[list as usize].elems = Some(elems);
                    return Ok(Value::Ref(list));
                }
                "getQueryParameter" => {
                    let q = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("android.net.Uri:query"))
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let want = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let mut found: Option<String> = None;
                    for pair in q.split('&') {
                        if let Some((k, v)) = pair.split_once('=') {
                            if k == want {
                                found = Some(v.to_string());
                            }
                        }
                    }
                    return Ok(match found {
                        Some(f) => {
                            let s = self.new_string(&f);
                            Value::Ref(s)
                        }
                        None => Value::Ref(0),
                    });
                }
                "toString" | "toSafeString" => {
                    let full = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("android.net.Uri:full"))
                        .cloned()
                        .unwrap_or(Value::Ref(0));
                    return Ok(full);
                }
                "equals" => {
                    let a = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("android.net.Uri:full"))
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let b = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let b = if b.is_empty() {
                        args.get(1)
                            .and_then(|v| self.uri_full(v.as_ref()))
                            .unwrap_or_default()
                    } else {
                        b
                    };
                    return Ok(Value::Int(i32::from(a == b && !a.is_empty())));
                }
                "hashCode" => {
                    let full = self.uri_full(recv).unwrap_or_default();
                    let mut h: i32 = 0;
                    for c in full.encode_utf16() {
                        h = h.wrapping_mul(31).wrapping_add(c as i32);
                    }
                    return Ok(Value::Int(h));
                }
                _ => {}
            }
        }
        // Handler.post records the Runnable for an explicit page simulation
        // instead of running it inline (see posted_runnables).
        if cdot == "android.os.Handler" && name == "getLooper" {
            return Ok(self.service("Landroid/os/Looper;"));
        }
        if cdot == "android.os.Handler" && (name == "post" || name == "postDelayed") {
            if let Some(r) = args.get(1).map(|v| v.as_ref()) {
                if r != 0 {
                    let delay_ms = if name == "postDelayed" {
                        args.get(2).map(|v| v.as_long()).unwrap_or(0)
                    } else {
                        0
                    };
                    let due = self.frame_index
                        + ((delay_ms / 16).max(0) as u64).max(if delay_ms > 0 { 1 } else { 0 });
                    self.posted_runnables.push_back((r, due));
                }
            }
            return Ok(Value::Int(1));
        }

        // ---- WebView shell -------------------------------------------------
        // The WebView holds the app's whole UI, but its pixels come from a
        // browser engine this runtime does not have. What it can do -- and
        // now does -- is record the app's own setup verbatim (URL, settings
        // incl. the exact user-agent the app built, JS interfaces, injected
        // scripts, the installed WebViewClient) into WebViewState, so
        // browser.rs can replay it into a real Linux Chromium and produce
        // actual pixels. Getters answer from that recorded state.
        if cdot == "android.webkit.WebView" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            match name.as_str() {
                "<init>" => {
                    if recv != 0 {
                        self.webviews.entry(recv).or_default();
                    }
                    return Ok(Value::Void);
                }
                "setWebContentsDebuggingEnabled" => return Ok(Value::Void),
                "getSettings" => {
                    let existing = self
                        .webviews
                        .get(&recv)
                        .map(|s| s.settings_ref)
                        .unwrap_or(0);
                    if existing != 0 {
                        return Ok(Value::Ref(existing));
                    }
                    // One stable settings object per WebView: a fresh holder
                    // per call silently dropped every setter the app made.
                    let s = self.new_holder("Landroid/webkit/WebSettings;");
                    self.settings_owner.insert(s, recv);
                    self.webviews.entry(recv).or_default().settings_ref = s;
                    return Ok(Value::Ref(s));
                }
                "loadUrl" | "postUrl" => {
                    let u = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .map(str::to_string);
                    if recv != 0 {
                        let st = self.webviews.entry(recv).or_default();
                        if let Some(u) = &u {
                            st.url = Some(u.clone());
                            st.history.push(u.clone());
                        }
                        self.last_webview = recv;
                    }
                    return Ok(Value::Void);
                }
                "loadDataWithBaseURL" => {
                    let base = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .map(str::to_string);
                    let data = args
                        .get(2)
                        .and_then(|v| self.string_text(v))
                        .map(str::to_string);
                    if recv != 0 {
                        let st = self.webviews.entry(recv).or_default();
                        st.html = data;
                        st.html_base_url = base.clone();
                        if let Some(b) = &base {
                            if !b.is_empty() {
                                st.url = Some(b.clone());
                                st.history.push(b.clone());
                            }
                        }
                        self.last_webview = recv;
                    }
                    return Ok(Value::Void);
                }
                "loadData" => {
                    let data = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .map(str::to_string);
                    if recv != 0 {
                        let st = self.webviews.entry(recv).or_default();
                        st.html = data;
                        self.last_webview = recv;
                    }
                    return Ok(Value::Void);
                }
                "evaluateJavascript" => {
                    if let Some(script) = args.get(1).and_then(|v| self.string_text(v)) {
                        let script = script.to_string();
                        if recv != 0 {
                            self.webviews
                                .entry(recv)
                                .or_default()
                                .evaluated_scripts
                                .push(script);
                        }
                        self.last_webview = if recv != 0 { recv } else { self.last_webview };
                    }
                    // Android is async: the callback later receives the JSON
                    // result. Answering "null" immediately keeps apps that
                    // read it off their null path.
                    if let Some(cb) = args.get(2).map(|v| v.as_ref()) {
                        if cb != 0 {
                            let null = self.new_string("null");
                            self.call_on_receive_value(cb, null);
                        }
                    }
                    return Ok(Value::Void);
                }
                "addJavascriptInterface" => {
                    let iname = args
                        .get(2)
                        .and_then(|v| self.string_text(v))
                        .map(str::to_string);
                    // Keep the bridge object itself: a live session calls
                    // its methods when the page calls window.<name>.<method>.
                    let bridge_obj = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                    if let Some(iname) = iname {
                        if recv != 0 {
                            let st = self.webviews.entry(recv).or_default();
                            if !st.js_interfaces.contains(&iname) {
                                st.js_interfaces.push(iname.clone());
                            }
                            if bridge_obj != 0 {
                                st.js_interface_objects.insert(iname, bridge_obj);
                            }
                        }
                    }
                    return Ok(Value::Void);
                }
                "setWebViewClient" => {
                    if recv != 0 {
                        self.webviews.entry(recv).or_default().client =
                            args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                    }
                    return Ok(Value::Void);
                }
                "setWebChromeClient" => {
                    if recv != 0 {
                        self.webviews.entry(recv).or_default().chrome_client =
                            args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                    }
                    return Ok(Value::Void);
                }
                "setBackgroundColor" => {
                    if recv != 0 {
                        self.webviews.entry(recv).or_default().background_color =
                            Some(args.get(1).map(|v| v.as_int()).unwrap_or(0));
                    }
                    return Ok(Value::Void);
                }
                "getUrl" => {
                    let u = self.webviews.get(&recv).and_then(|s| s.url.clone());
                    return Ok(match u {
                        Some(u) => {
                            let s = self.new_string(&u);
                            Value::Ref(s)
                        }
                        None => Value::Ref(0),
                    });
                }
                "getTitle" => {
                    let s = self.new_string("");
                    return Ok(Value::Ref(s));
                }
                "canGoBack" => {
                    let n = self.webviews.get(&recv).map(|s| s.history.len()).unwrap_or(0);
                    return Ok(Value::Int(i32::from(n > 1)));
                }
                "canGoForward" => return Ok(Value::Int(0)),
                "goBack" => {
                    if let Some(st) = self.webviews.get_mut(&recv) {
                        st.history.pop();
                        st.url = st.history.last().cloned();
                    }
                    return Ok(Value::Void);
                }
                "clearHistory" => {
                    if let Some(st) = self.webviews.get_mut(&recv) {
                        st.history.clear();
                    }
                    return Ok(Value::Void);
                }
                "reload" | "goForward" | "stopLoading" | "onResume" | "onPause"
                | "destroy" | "clearCache" | "clearFormData" | "pauseTimers"
                | "resumeTimers" | "setRendererPriorityPolicy" => {
                    return Ok(Value::Void)
                }
                _ => {}
            }
        }
        if cdot == "android.webkit.WebSettings" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let owner = self.settings_owner.get(&recv).copied().unwrap_or(recv);
            match name.as_str() {
                "getUserAgentString" => {
                    let ua = self
                        .webviews
                        .get(&owner)
                        .and_then(|s| s.user_agent.clone())
                        .unwrap_or_else(|| {
                            "Mozilla/5.0 (Linux; Android 14; apknative) \
                             AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Mobile Safari/537.36"
                                .to_string()
                        });
                    let s = self.new_string(&ua);
                    return Ok(Value::Ref(s));
                }
                "setUserAgentString" => {
                    let ua = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .map(str::to_string);
                    self.webviews.entry(owner).or_default().user_agent = ua;
                    return Ok(Value::Void);
                }
                "setJavaScriptEnabled" => {
                    self.webviews.entry(owner).or_default().java_script_enabled =
                        args.get(1).map(|v| v.as_int()).unwrap_or(0) != 0;
                    return Ok(Value::Void);
                }
                "getJavaScriptEnabled" => {
                    let b = self
                        .webviews
                        .get(&owner)
                        .map(|s| s.java_script_enabled)
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(b)));
                }
                "setDomStorageEnabled" => {
                    self.webviews.entry(owner).or_default().dom_storage_enabled =
                        args.get(1).map(|v| v.as_int()).unwrap_or(0) != 0;
                    return Ok(Value::Void);
                }
                "getDomStorageEnabled" => {
                    let b = self
                        .webviews
                        .get(&owner)
                        .map(|s| s.dom_storage_enabled)
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(b)));
                }
                _ if name.starts_with("set") => {
                    let rendered = match args.get(1) {
                        Some(v) => self.describe(v),
                        None => String::new(),
                    };
                    self.webviews
                        .entry(owner)
                        .or_default()
                        .settings_fields
                        .insert(name.to_string(), rendered);
                    return Ok(Value::Void);
                }
                _ if name.starts_with("get") => {
                    // SupportZoom defaults true on Android; other boolean
                    // getters default false. Either way: a modelled answer
                    // beats falling through to a type-confused default.
                    let v = if name.contains("SupportZoom") { 1 } else { 0 };
                    return Ok(Value::Int(v));
                }
                _ => {}
            }
        }
        // java.lang.reflect.Proxy: a dynamic proxy's methods are answered by
        // its InvocationHandler, which for the Chromium boundary interfaces
        // is exactly the builtin() boundary handling below. So the proxy
        // object is typed as the requested interface (first array element)
        // and the handler is remembered on it -- invoke-interface on it then
        // resolves (or falls through) as that interface. Without this,
        // androidx.webkit's provider factory is a null receiver and its
        // getSupportedFeatures() answer is a null array, so every WebKit
        // feature check in every app reports "unsupported".
        if cdot == "java.lang.reflect.Proxy" && name == "newProxyInstance" {
            // Static: args are (ClassLoader, Class[], InvocationHandler).
            let handler = args.get(2).cloned().unwrap_or(Value::Ref(0));
            let ifaces = args
                .get(1)
                .and_then(|v| self.heap.get(v.as_ref() as usize))
                .and_then(|o| o.elems.clone())
                .unwrap_or_default();
            let desc = ifaces.first().and_then(|c| {
                let co = self.heap.get(c.as_ref() as usize)?;
                let t = co.represents?;
                Some(self.dexes[co.dex].type_name(t).to_string())
            });
            let p = match &desc {
                Some(d) => self.new_holder(d),
                None => self.new_holder("Ljava/lang/Object;"),
            };
            if let Some(o) = self.heap.get_mut(p as usize) {
                o.fields.insert("proxy:handler".into(), handler);
            }
            return Ok(Value::Ref(p));
        }
        // The Chromium support-library boundary behind androidx.webkit.
        // Apps call it when WebViewFeature reports support; capture the
        // document-start script / web-message listener instead of dying in
        // Proxy construction, and hand back a harmless holder.
        if cdot.contains("support_lib_boundary") {
            if name == "getSupportedFeatures" {
                // The provider feature list androidx.webkit caches in a
                // static set and tests every feature's provider-method name
                // against. Our boundary is backed by a real Chromium (see
                // browser.rs), so the features we capture and replay --
                // web-message listeners and document-start scripts, plus the
                // metadata Chromium publishes in the same list -- are
                // genuinely supported here.
                let feats = webview_supported_features(self.force_legacy_js_bridge);
                let t = self.type_index_for("Ljava/lang/String;");
                let a = self.new_array(t, feats.len());
                let mut elems = Vec::with_capacity(feats.len());
                for f in feats {
                    let s = self.new_string(f);
                    elems.push(Value::Ref(s));
                }
                self.heap[a as usize].elems = Some(elems);
                return Ok(Value::Ref(a));
            }
            if name == "getStatics" {
                let h = self.new_holder(
                    "Lorg/chromium/support_lib_boundary/StaticsBoundaryInterface;",
                );
                return Ok(Value::Ref(h));
            }
            match name.as_str() {
                "addDocumentStartJavaScript" => {
                    if let Some(script) = args.get(1).and_then(|v| self.string_text(v)) {
                        let script = script.to_string();
                        if !self.document_start_scripts.contains(&script) {
                            self.document_start_scripts.push(script);
                        }
                    }
                    let h = self.new_holder("Ljava/lang/reflect/InvocationHandler;");
                    return Ok(Value::Ref(h));
                }
                "addWebMessageListener" => {
                    if let Some(n) = args.get(1).and_then(|v| self.string_text(v)) {
                        let n = n.to_string();
                        if !self.web_message_listeners.contains(&n) {
                            self.web_message_listeners.push(n.clone());
                        }
                        // Remember the handler (arg 3: name, origins, handler)
                        // under the primary WebView capture, for live dispatch.
                        let handler = args.get(3).map(|v| v.as_ref()).unwrap_or(0);
                        let owner = if self.boundary_webview != 0 {
                            self.boundary_webview
                        } else {
                            self.last_webview
                        };
                        if handler != 0 && owner != 0 {
                            let w = owner;
                            self.webviews
                                .entry(w)
                                .or_default()
                                .web_message_handlers
                                .insert(n, handler);
                        }
                    }
                    return Ok(Value::Void);
                }
                "createWebView" => {
                    // Instance call on the boundary: args[1] is the WebView.
                    if let Some(w) = args.get(1).map(|v| v.as_ref()) {
                        if w != 0 {
                            self.boundary_webview = w;
                        }
                    }
                    let h = self
                        .new_holder("Lorg/chromium/support_lib_boundary/WebViewProviderBoundaryInterface;");
                    return Ok(Value::Ref(h));
                }
                _ => {}
            }
        }
        if cdot == "android.webkit.CookieManager" && name == "getInstance" {
            // Stable per process: a fresh holder per call loses every cookie
            // decision the app made through the previous one.
            let c = self.service("Landroid/webkit/CookieManager;");
            return Ok(c);
        }
        // ---- generic app surface (any-APK robustness) ---------------------
        // SharedPreferences: one in-memory store per name, process-wide. The
        // Editor is the same object — writes apply immediately, which is
        // observationally identical for commit()/apply() readers.
        if cdot == "android.content.SharedPreferences"
            || cdot == "android.content.SharedPreferences$Editor"
        {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let key_of = |a: Option<&Value>| -> String {
                a.and_then(|v| self.string_text(v))
                    .unwrap_or("")
                    .to_string()
            };
            match name.as_str() {
                "getString" => {
                    let k = format!("prefs:{}", key_of(args.get(1)));
                    let v = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get(&k))
                        .cloned()
                        .or_else(|| args.get(2).cloned());
                    return Ok(v.unwrap_or(Value::Ref(0)));
                }
                "getInt" | "getLong" | "getFloat" | "getBoolean" => {
                    let k = format!("prefs:{}", key_of(args.get(1)));
                    let stored = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get(&k))
                        .cloned();
                    let fb = args.get(2).cloned().unwrap_or(Value::Void);
                    let v = stored.unwrap_or(fb);
                    return Ok(match name.as_str() {
                        "getLong" => Value::Long(v.as_long()),
                        "getFloat" => Value::Float(v.as_f32()),
                        "getBoolean" => Value::Int(i32::from(v.as_int() != 0)),
                        _ => Value::Int(v.as_int()),
                    });
                }
                "contains" => {
                    let k = format!("prefs:{}", key_of(args.get(1)));
                    let hit = self
                        .heap
                        .get(recv as usize)
                        .map(|o| o.fields.contains_key(&k))
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(hit)));
                }
                "getAll" => {
                    let pairs: Vec<(String, Value)> = self
                        .heap
                        .get(recv as usize)
                        .map(|o| {
                            o.fields
                                .iter()
                                .filter_map(|(k, v)| {
                                    k.strip_prefix("prefs:").map(|s| (s.to_string(), v.clone()))
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    let map = self.new_holder("Ljava/util/HashMap;");
                    let mut elems = Vec::with_capacity(pairs.len() * 2);
                    for (k, v) in pairs {
                        let kr = self.new_string(&k);
                        elems.push(Value::Ref(kr));
                        elems.push(v);
                    }
                    self.heap[map as usize].elems = Some(elems);
                    return Ok(Value::Ref(map));
                }
                "putString" | "putInt" | "putLong" | "putFloat" | "putBoolean"
                | "putStringSet" => {
                    let k = format!("prefs:{}", key_of(args.get(1)));
                    let val = args.get(2).cloned().unwrap_or(Value::Ref(0));
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        if val.as_ref() == 0 && matches!(val, Value::Ref(0)) {
                            o.fields.remove(&k);
                        } else {
                            o.fields.insert(k, val);
                        }
                    }
                    return Ok(Value::Ref(recv));
                }
                "remove" => {
                    let k = format!("prefs:{}", key_of(args.get(1)));
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        o.fields.remove(&k);
                    }
                    return Ok(Value::Ref(recv));
                }
                "clear" => {
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        o.fields.retain(|k, _| !k.starts_with("prefs:"));
                    }
                    return Ok(Value::Ref(recv));
                }
                "commit" => return Ok(Value::Int(1)),
                "apply" => return Ok(Value::Void),
                _ => {}
            }
        }
        // Intent + activity navigation: extras modelled on the object,
        // startActivity reported and dropped (no activity manager here).
        if cdot == "android.app.Activity" && name == "getIntent" {
            return Ok(self.service("Landroid/content/Intent;"));
        }
        if (cdot == "android.app.Activity" || cdot == "android.content.Context")
            && (name == "startActivity" || name == "startActivityForResult")
        {
            let mut target = String::new();
            if let Some(intent) = args.get(1).map(|v| v.as_ref()) {
                if intent != 0 {
                    if let Some(o) = self.heap.get(intent as usize) {
                        for key in ["intent:component", "intent:action", "intent:data"] {
                            if let Some(v) = o.fields.get(key) {
                                target = self.describe(v);
                                break;
                            }
                        }
                    }
                }
            }
            println!(
                "apknative: {name}({target}) — no activity manager in this runtime; continuing"
            );
            return Ok(Value::Void);
        }
        if cdot == "android.content.Intent" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let key_of = |a: Option<&Value>| -> String {
                a.and_then(|v| self.string_text(v))
                    .unwrap_or("")
                    .to_string()
            };
            match name.as_str() {
                "putExtra" => {
                    let k = format!("intent-extra:{}", key_of(args.get(1)));
                    if let (Some(o), Some(v)) =
                        (self.heap.get_mut(recv as usize), args.get(2).cloned())
                    {
                        o.fields.insert(k, v);
                    }
                    return Ok(Value::Ref(recv));
                }
                "getStringExtra" => {
                    let k = format!("intent-extra:{}", key_of(args.get(1)));
                    let v = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get(&k))
                        .cloned()
                        .unwrap_or(Value::Ref(0));
                    return Ok(v);
                }
                "getIntExtra" | "getLongExtra" | "getFloatExtra" | "getDoubleExtra"
                | "getBooleanExtra" => {
                    let k = format!("intent-extra:{}", key_of(args.get(1)));
                    let stored = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get(&k))
                        .cloned();
                    let fb = args.get(2).cloned().unwrap_or(Value::Void);
                    let v = stored.unwrap_or(fb);
                    return Ok(match name.as_str() {
                        "getLongExtra" => Value::Long(v.as_long()),
                        "getFloatExtra" => Value::Float(v.as_f32()),
                        "getDoubleExtra" => Value::Double(v.as_f64()),
                        "getBooleanExtra" => Value::Int(i32::from(v.as_int() != 0)),
                        _ => Value::Int(v.as_int()),
                    });
                }
                "hasExtra" => {
                    let k = format!("intent-extra:{}", key_of(args.get(1)));
                    let hit = self
                        .heap
                        .get(recv as usize)
                        .map(|o| o.fields.contains_key(&k))
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(hit)));
                }
                "getAction" => {
                    let v = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("intent:action"))
                        .cloned()
                        .unwrap_or(Value::Ref(0));
                    return Ok(v);
                }
                "setAction" => {
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        if let Some(v) = args.get(1).cloned() {
                            o.fields.insert("intent:action".into(), v);
                        }
                    }
                    return Ok(Value::Ref(recv));
                }
                "setData" | "setDataAndType" => {
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        if let Some(v) = args.get(1).cloned() {
                            o.fields.insert("intent:data".into(), v);
                        }
                    }
                    return Ok(Value::Ref(recv));
                }
                "getData" => {
                    let v = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("intent:data"))
                        .cloned()
                        .unwrap_or(Value::Ref(0));
                    return Ok(v);
                }
                "getDataString" => {
                    let v = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("intent:data"))
                        .cloned()
                        .unwrap_or(Value::Ref(0));
                    return Ok(v);
                }
                "setClassName" | "setComponent" | "setClass" => {
                    let comp = args
                        .iter()
                        .rev()
                        .find_map(|v| self.string_text(v).map(str::to_string));
                    if let Some(c) = comp {
                        let r = self.new_string(&c);
                        if let Some(o) = self.heap.get_mut(recv as usize) {
                            o.fields.insert("intent:component".into(), Value::Ref(r));
                        }
                    }
                    return Ok(Value::Ref(recv));
                }
                "addFlags" | "setFlags" => return Ok(Value::Ref(recv)),
                _ => {}
            }
        }
        // Toast: surface the text on stdout instead of a window.
        if cdot == "android.widget.Toast" {
            match name.as_str() {
                "makeText" => {
                    let text = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .map(str::to_string)
                        .unwrap_or_default();
                    let h = self.new_holder("Landroid/widget/Toast;");
                    let s = self.new_string(&text);
                    self.heap[h as usize]
                        .fields
                        .insert("toast:text".into(), Value::Ref(s));
                    return Ok(Value::Ref(h));
                }
                "show" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let text = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("toast:text"))
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    println!("toast: {text}");
                    return Ok(Value::Void);
                }
                "setText" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        if let Some(v) = args.get(1).cloned() {
                            o.fields.insert("toast:text".into(), v);
                        }
                    }
                    return Ok(Value::Void);
                }
                _ => {}
            }
        }
        if cdot == "android.content.res.TypedArray" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let len = self
                .heap
                .get(recv as usize)
                .and_then(|o| o.fields.get("ta:len"))
                .map(|v| v.as_int())
                .unwrap_or(0);
            let idx = args.get(1).map(|v| v.as_int()).unwrap_or(0);
            let present = idx >= 0 && idx < len;
            match name.as_str() {
                "hasValue" => return Ok(Value::Int(i32::from(present))),
                "getIndexCount" => return Ok(Value::Int(len)),
                "getIndex" => {
                    return Ok(Value::Int(if present { idx } else { -1 }))
                }
                // Values live in resources.arsc, which we don't parse yet;
                // answering with the caller's own default keeps theme
                // feature combos (windowActionBar && !windowNoTitle)
                // consistent instead of all-true (which AppCompat rejects).
                "getBoolean" => {
                    let fb = args.get(2).map(|v| v.as_int()).unwrap_or(0);
                    return Ok(Value::Int(fb));
                }
                "getInt" | "getInteger" | "getColor" | "getResourceId"
                | "getDimensionPixelSize" | "getDimensionPixelOffset" => {
                    let fb = args.get(2).cloned().unwrap_or(Value::Int(0));
                    return Ok(if present && name == "getColor" {
                        Value::Int(-16_777_216)
                    } else if present {
                        Value::Int(0)
                    } else {
                        fb
                    });
                }
                "getFloat" | "getDimension" => {
                    let fb = args.get(2).cloned().unwrap_or(Value::Float(0.0));
                    return Ok(if present { Value::Float(0.0) } else { fb });
                }
                "getString" | "getText" => {
                    let st = self.new_string("");
                    return Ok(Value::Ref(st));
                }
                "getDrawable" => {
                    let h = self.new_holder("Landroid/graphics/drawable/Drawable;");
                    return Ok(Value::Ref(h));
                }
                "getColorStateList" => {
                    let h = self.new_holder("Landroid/content/res/ColorStateList;");
                    return Ok(Value::Ref(h));
                }
                "recycle" => return Ok(Value::Void),
                _ => {}
            }
        }
        // Resources: modelled empty/zero answers keep formatting code alive
        // (an empty string is wrong-but-harmless; a null crashed apps).
        if cdot == "android.content.res.Resources" {
            match name.as_str() {
                "getString" | "getText" | "getQuantityString" | "getResourceName"
                | "getResourceEntryName" | "getResourceTypeName" => {
                    let s = self.new_string("");
                    return Ok(Value::Ref(s));
                }
                "getStringArray" => {
                    let t = self.type_index_for("Ljava/lang/String;");
                    let a = self.new_array(t, 0);
                    return Ok(Value::Ref(a));
                }
                "getIntArray" => {
                    let t = self.type_index_for("[I");
                    let a = self.new_array(t, 0);
                    return Ok(Value::Ref(a));
                }
                "obtainStyledAttributes" => {
                    let len = self.styleable_len(&args);
                    let h = self.new_typed_array(len);
                    return Ok(Value::Ref(h));
                }
                "getColor" => return Ok(Value::Int(-16_777_216)),
                "getColorStateList" => {
                    let h = self.new_holder("Landroid/content/res/ColorStateList;");
                    return Ok(Value::Ref(h));
                }
                "getDrawable" => {
                    let h = self.new_holder("Landroid/graphics/drawable/Drawable;");
                    return Ok(Value::Ref(h));
                }
                "getBoolean" => return Ok(Value::Int(0)),
                "getInteger" => return Ok(Value::Int(0)),
                "getDimension" => return Ok(Value::Float(0.0)),
                "getDimensionPixelSize" | "getDimensionPixelOffset" => {
                    return Ok(Value::Int(0))
                }
                _ => {}
            }
        }
        // PackageManager: enough for the ubiquitous package/version probes.
        if cdot == "android.content.pm.PackageManager" {
            let recv_pkg = args
                .get(1)
                .and_then(|v| self.string_text(v))
                .map(str::to_string);
            match name.as_str() {
                "getPackageInfo" | "getApplicationInfo" => {
                    let desc = if name == "getPackageInfo" {
                        "Landroid/content/pm/PackageInfo;"
                    } else {
                        "Landroid/content/pm/ApplicationInfo;"
                    };
                    let h = self.new_holder(desc);
                    let pkg = recv_pkg
                        .clone()
                        .unwrap_or_else(|| self.package_name.clone());
                    let ps = self.new_string(&pkg);
                    let vs = self.new_string("1.0");
                    let base = desc.replace('/', ".").trim_start_matches('L').trim_end_matches(';').to_string();
                    if let Some(o) = self.heap.get_mut(h as usize) {
                        o.fields.insert(format!("{base}:packageName"), Value::Ref(ps));
                        o.fields.insert(format!("{base}:versionName"), Value::Ref(vs));
                        o.fields.insert(format!("{base}:versionCode"), Value::Int(1));
                        o.fields.insert(format!("{base}:longVersionCode"), Value::Long(1));
                    }
                    return Ok(Value::Ref(h));
                }
                "getInstalledPackages" | "getInstalledApplications"
                | "queryIntentActivities" | "queryIntentServices" => {
                    let h = self.new_holder("Ljava/util/ArrayList;");
                    self.heap[h as usize].elems = Some(Vec::new());
                    return Ok(Value::Ref(h));
                }
                "getLaunchIntentForPackage" => {
                    return Ok(self.service("Landroid/content/Intent;"));
                }
                "checkPermission" => return Ok(Value::Int(0)),
                "resolveActivity" => return Ok(Value::Ref(0)),
                _ => {
                    let _ = recv_pkg;
                }
            }
        }
        if (cdot == "android.app.Activity" || cdot == "android.content.Context")
            && name == "getPackageManager"
        {
            return Ok(self.service("Landroid/content/pm/PackageManager;"));
        }

        if cdot == "java.util.concurrent.Executors" && name.starts_with("new") {
            let h = self.new_holder("Ljava/util/concurrent/ExecutorService;");
            return Ok(Value::Ref(h));
        }
        if (name == "execute" || name == "submit")
            && (class.contains("Executor") || cdot.contains("Executor"))
        {
            if let Some(r) = args.get(1).map(|v| v.as_ref()) {
                if r != 0 {
                    self.spawned_runnables.push_back(r);
                }
            }
            if name == "submit" {
                let f = self.new_holder("Ljava/util/concurrent/Future;");
                return Ok(Value::Ref(f));
            }
            return Ok(Value::Void);
        }
        // ---- games: MotionEvent / Bitmap / nio buffers / GL surface ----
        if cdot == "android.view.MotionEvent" {
            return Ok(self.motion_event_op(&name, &args));
        }
        if cdot == "android.graphics.Bitmap" {
            match name.as_str() {
                "createBitmap" => {
                    let ints: Vec<i32> = args
                        .iter()
                        .filter_map(|v| match v {
                            Value::Int(i) => Some(*i),
                            _ => None,
                        })
                        .collect();
                    let (w, h) = if ints.len() >= 2 {
                        (ints[0].max(0), ints[1].max(0))
                    } else {
                        (64, 64)
                    };
                    let holder = self.new_holder("Landroid/graphics/Bitmap;");
                    if let Some(o) = self.heap.get_mut(holder as usize) {
                        o.fields.insert("bmp:w".into(), Value::Int(w));
                        o.fields.insert("bmp:h".into(), Value::Int(h));
                    }
                    return Ok(Value::Ref(holder));
                }
                "getWidth" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let v = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("bmp:w"))
                        .cloned()
                        .unwrap_or(Value::Int(0));
                    return Ok(v);
                }
                "getHeight" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let v = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.fields.get("bmp:h"))
                        .cloned()
                        .unwrap_or(Value::Int(0));
                    return Ok(v);
                }
                "recycle" => return Ok(Value::Void),
                "getPixel" => return Ok(Value::Int(-16_777_216)),
                _ => {}
            }
        }
        if matches!(
            class.as_str(),
            "java/nio/FloatBuffer"
                | "java/nio/ByteBuffer"
                | "java/nio/IntBuffer"
                | "java/nio/ShortBuffer"
                | "java/nio/CharBuffer"
                | "java/nio/DoubleBuffer"
                | "java/nio/LongBuffer"
        ) {
            let desc = format!("L{class};");
            match name.as_str() {
                "wrap" => {
                    let src = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let elems = self
                        .obj(src)
                        .and_then(|o| o.elems.clone())
                        .unwrap_or_default();
                    let h = self.new_holder(&desc);
                    self.heap[h as usize].elems = Some(elems);
                    return Ok(Value::Ref(h));
                }
                "allocate" => {
                    let cap = args.first().map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
                    let h = self.new_holder(&desc);
                    self.heap[h as usize].elems =
                        Some(vec![Value::Float(0.0); cap]);
                    return Ok(Value::Ref(h));
                }
                "put" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let vals: Vec<Value> = match args.get(1) {
                        Some(Value::Ref(r)) => self
                            .obj(*r)
                            .and_then(|o| o.elems.clone())
                            .unwrap_or_default(),
                        Some(v) => vec![v.clone()],
                        None => vec![],
                    };
                    if let Some(o) = self.heap.get_mut(recv as usize) {
                        let elems = o.elems.get_or_insert_with(Vec::new);
                        elems.extend(vals);
                    }
                    return Ok(Value::Ref(recv));
                }
                "get" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    if let Some(Value::Ref(arr)) = args.get(1) {
                        let data = self
                            .obj(recv)
                            .and_then(|o| o.elems.clone())
                            .unwrap_or_default();
                        if let Some(o) = self.heap.get_mut(*arr as usize) {
                            if let Some(elems) = o.elems.as_mut() {
                                for (i, v) in data.iter().enumerate().take(elems.len()) {
                                    elems[i] = v.clone();
                                }
                            }
                        }
                        return Ok(Value::Ref(recv));
                    }
                    let v = self
                        .obj(recv)
                        .and_then(|o| o.elems.as_ref())
                        .and_then(|e| e.first().cloned())
                        .unwrap_or(Value::Float(0.0));
                    return Ok(v);
                }
                "remaining" | "capacity" | "limit" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let n = self
                        .obj(recv)
                        .and_then(|o| o.elems.as_ref())
                        .map(|e| e.len() as i32)
                        .unwrap_or(0);
                    return Ok(Value::Int(n));
                }
                "position" => return Ok(Value::Int(0)),
                "flip" | "rewind" | "clear" | "compact" => {
                    return Ok(args.first().cloned().unwrap_or(Value::Ref(0)))
                }
                "hasRemaining" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let n = self
                        .obj(recv)
                        .and_then(|o| o.elems.as_ref())
                        .map(|e| !e.is_empty())
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(n)));
                }
                _ => {}
            }
        }
        if cdot == "android.opengl.GLSurfaceView" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            match name.as_str() {
                "setRenderer" => {
                    if let Some(r) = args.get(1).cloned() {
                        if let Some(o) = self.heap.get_mut(recv as usize) {
                            o.fields.insert("gl:renderer".into(), r);
                        }
                    }
                    return Ok(Value::Void);
                }
                "queueEvent" => {
                    if let Some(r) = args.get(1).map(|v| v.as_ref()) {
                        if r != 0 {
                            self.spawned_runnables.push_back(r);
                        }
                    }
                    return Ok(Value::Void);
                }
                "setEGLContextClientVersion" | "setEGLConfigChooser"
                | "setRenderMode" | "requestRender" | "onResume" | "onPause" => {
                    return Ok(Value::Void)
                }
                _ => {}
            }
        }
        if cdot.starts_with("android.opengl.") {
            match name.as_str() {
                "glClearColor" => {
                    let ch = |i: usize| {
                        (args.get(i).map(|v| v.as_f32()).unwrap_or(0.0).clamp(0.0, 1.0) * 255.0)
                            as u32
                    };
                    self.gl_clear_color = (ch(1) << 24) | (ch(2) << 16) | (ch(3) << 8) | ch(4);
                    return Ok(Value::Void);
                }
                "glClear" => {
                    let mask = args.get(1).map(|v| v.as_int()).unwrap_or(0);
                    if mask & 0x4000 != 0 {
                        self.draw_ops.push(DrawOp::Color(self.gl_clear_color));
                    }
                    return Ok(Value::Void);
                }
                "glPointSize" => {
                    self.gl_point_size = args.get(1).map(|v| v.as_f32()).unwrap_or(2.0);
                    return Ok(Value::Void);
                }
                "glViewport" => return Ok(Value::Void),
                "glGenBuffers" | "glGenTextures" | "glGenFramebuffers"
                | "glGenVertexArrays" => {
                    let n = args.first().map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
                    if let Some(Value::Ref(arr)) = args.get(1) {
                        let base = self.gl_next_handle;
                        self.gl_next_handle += n as i32;
                        if let Some(o) = self.heap.get_mut(*arr as usize) {
                            if let Some(elems) = o.elems.as_mut() {
                                for (i, e) in elems.iter_mut().enumerate().take(n) {
                                    *e = Value::Int(base + i as i32);
                                }
                            }
                        }
                    }
                    return Ok(Value::Void);
                }
                "glBindBuffer" => {
                    // (target, buffer)
                    if args.get(1).map(|v| v.as_int()).unwrap_or(0) == 0x8892 {
                        self.gl_bound_buffer = args.get(2).map(|v| v.as_int()).unwrap_or(0);
                    }
                    return Ok(Value::Void);
                }
                "glBufferData" => {
                    // (target, size|data, usage) or (target, FloatBuffer, usage)
                    let data: Vec<f32> = match args.get(2) {
                        Some(Value::Ref(r)) => self
                            .obj(*r)
                            .and_then(|o| o.elems.clone())
                            .unwrap_or_default()
                            .iter()
                            .map(|v| v.as_f32())
                            .collect(),
                        _ => Vec::new(),
                    };
                    if self.gl_bound_buffer != 0 {
                        self.gl_buffers.insert(self.gl_bound_buffer, data);
                    }
                    return Ok(Value::Void);
                }
                "glBufferSubData" => return Ok(Value::Void),
                "glVertexAttribPointer" => {
                    // (index, size, type, normalized, stride, buffer|offset)
                    let index = args.first().map(|v| v.as_int()).unwrap_or(0);
                    let size = args.get(1).map(|v| v.as_int()).unwrap_or(4).max(0) as usize;
                    let stride = args.get(4).map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
                    let (buf_handle, offset) = match args.get(5) {
                        Some(Value::Ref(r)) if *r != 0 => {
                            let data: Vec<f32> = self
                                .obj(*r)
                                .and_then(|o| o.elems.clone())
                                .unwrap_or_default()
                                .iter()
                                .map(|v| v.as_f32())
                                .collect();
                            self.gl_buffers.insert(*r as i32, data);
                            (*r as i32, 0usize)
                        }
                        Some(v) => (self.gl_bound_buffer, v.as_int().max(0) as usize),
                        None => (self.gl_bound_buffer, 0),
                    };
                    self.gl_attribs.insert(index, (buf_handle, size, stride, offset));
                    return Ok(Value::Void);
                }
                "glEnableVertexAttribArray" | "glDisableVertexAttribArray"
                | "glEnable" | "glDisable" | "glDepthFunc" | "glBlendFunc"
                | "glActiveTexture" | "glBindTexture" | "glTexImage2D"
                | "glTexParameteri" | "glTexParameterf" | "glUseProgram"
                | "glDeleteBuffers" | "glDeleteTextures" | "glFinish"
                | "glFlush" | "glHint" => {
                    return Ok(Value::Void)
                }
                "glUniform4f" => {
                    let loc = args.first().map(|v| v.as_int()).unwrap_or(0);
                    self.gl_uniforms.insert(
                        loc,
                        (
                            args.get(1).map(|v| v.as_f32()).unwrap_or(0.0),
                            args.get(2).map(|v| v.as_f32()).unwrap_or(0.0),
                            args.get(3).map(|v| v.as_f32()).unwrap_or(0.0),
                            args.get(4).map(|v| v.as_f32()).unwrap_or(1.0),
                        ),
                    );
                    return Ok(Value::Void);
                }
                "glUniform1f" | "glUniform2f" | "glUniform3f" | "glUniform4fv"
                | "glUniformMatrix4fv" | "glUniformMatrix3fv" | "glUniform1i"
                | "glUniform2i" | "glUniform3i" | "glUniform4i" => {
                    return Ok(Value::Void)
                }
                "glCreateShader" | "glCreateProgram" => {
                    let h = self.gl_next_handle;
                    self.gl_next_handle += 1;
                    return Ok(Value::Int(h));
                }
                "glShaderSource" | "glCompileShader" | "glLinkProgram"
                | "glAttachShader" | "glDetachShader" | "glValidateProgram" => {
                    return Ok(Value::Void)
                }
                "glGetShaderiv" | "glGetProgramiv" => {
                    if let Some(Value::Ref(arr)) = args.get(2) {
                        if let Some(o) = self.heap.get_mut(*arr as usize) {
                            if let Some(elems) = o.elems.as_mut() {
                                if let Some(first) = elems.first_mut() {
                                    *first = Value::Int(1);
                                }
                            }
                        }
                    }
                    return Ok(Value::Void);
                }
                "glGetUniformLocation" => {
                    let n = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("");
                    let h: i32 = n.bytes().map(|b| b as i32).sum::<i32>() % 997 + 1;
                    return Ok(Value::Int(h));
                }
                "glGetAttribLocation" => {
                    let n = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("");
                    let h: i32 = n.bytes().map(|b| b as i32).sum::<i32>() % 997 + 1001;
                    return Ok(Value::Int(h));
                }
                "glGetError" => return Ok(Value::Int(0)),
                "glDrawArrays" | "glDrawElements" => {
                    let mode = args.first().map(|v| v.as_int()).unwrap_or(4);
                    let count = if name == "glDrawArrays" {
                        args.get(3).map(|v| v.as_int()).unwrap_or(0)
                    } else {
                        args.get(1).map(|v| v.as_int()).unwrap_or(0)
                    };
                    let (buf_handle, size, stride, offset) = self
                        .gl_attribs
                        .get(&0)
                        .copied()
                        .unwrap_or((self.gl_bound_buffer, 2, 0, 0));
                    let data = self.gl_buffers.get(&buf_handle).cloned().unwrap_or_default();
                    let stride_elems = if stride > 0 { stride / 4 } else { size };
                    let color = self
                        .gl_uniforms
                        .values()
                        .last()
                        .map(|(r, g, b, a)| {
                            let ch = |x: f32| (x.clamp(0.0, 1.0) * 255.0) as u32;
                            (ch(*a) << 24) | (ch(*r) << 16) | (ch(*g) << 8) | ch(*b)
                        })
                        .unwrap_or(0xFFFF_FFFF);
                    let mut pts: Vec<(f32, f32)> = Vec::new();
                    for i in 0..count.max(0) as usize {
                        let base = offset / 4 + i * stride_elems;
                        if base + 1 < data.len() {
                            pts.push((data[base], data[base + 1]));
                        }
                    }
                    if mode == 0 {
                        for (x, y) in pts {
                            self.draw_ops.push(DrawOp::Circle {
                                cx: x, cy: y, r: self.gl_point_size / 2.0,
                                color, style: 0, stroke_width: 1.0,
                            });
                        }
                    } else if !pts.is_empty() {
                        self.draw_ops.push(DrawOp::Path { pts, color, style: 0, stroke_width: 1.0 });
                    }
                    return Ok(Value::Void);
                }
                _ => {}
            }
        }

        // org.json: a modelled JSON tree per heap object (see JsonValue).
        // Apps parse bridge messages with it — Wynk's postMessage handler
        // branches on has("inset") / has("media") / has("open") — so a
        // constructor that stored nothing sent every live message nowhere.
        if cdot == "org.json.JSONObject" || cdot == "org.json.JSONArray" {
            let is_obj = cdot == "org.json.JSONObject";
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            match name.as_str() {
                "<init>" => {
                    let parsed = match args.get(1).and_then(|v| self.string_text(v)) {
                        Some(text) => match parse_json(text) {
                            Ok(v) => v,
                            Err(e) => {
                                return Err(self.throw_java(
                                    "Lorg/json/JSONException;",
                                    &format!("{e} in {text}"),
                                ))
                            }
                        },
                        None => {
                            if is_obj {
                                JsonValue::Obj(Vec::new())
                            } else {
                                JsonValue::Arr(Vec::new())
                            }
                        }
                    };
                    if recv != 0 {
                        self.json_values.insert(recv, parsed);
                    }
                    return Ok(Value::Void);
                }
                "toString" => {
                    let text = self
                        .json_of(recv)
                        .map(|v| v.to_compact())
                        .unwrap_or_else(|| if is_obj { "{}".into() } else { "[]".into() });
                    let s = self.new_string(&text);
                    return Ok(Value::Ref(s));
                }
                "length" => {
                    let n = match self.json_of(recv) {
                        Some(JsonValue::Obj(p)) => p.len(),
                        Some(JsonValue::Arr(a)) => a.len(),
                        _ => 0,
                    };
                    return Ok(Value::Int(n as i32));
                }
                "has" => {
                    let key = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let hit = self
                        .json_of(recv)
                        .and_then(|v| v.get(&key).cloned())
                        .is_some();
                    return Ok(Value::Int(i32::from(hit)));
                }
                "isNull" => {
                    let key = args
                        .get(1)
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("")
                        .to_string();
                    let is_null = match self.json_of(recv).and_then(|v| v.get(&key).cloned()) {
                        Some(JsonValue::Null) | None => true,
                        _ => false,
                    };
                    return Ok(Value::Int(i32::from(is_null)));
                }
                "optString" | "getString" => {
                    let (value, fallback): (Option<JsonValue>, String) =
                        if is_obj {
                            let key = args
                                .get(1)
                                .and_then(|v| self.string_text(v))
                                .unwrap_or("")
                                .to_string();
                            let fb = args
                                .get(2)
                                .and_then(|v| self.string_text(v))
                                .unwrap_or("")
                                .to_string();
                            (
                                self.json_of(recv).and_then(|v| v.get(&key).cloned()),
                                fb,
                            )
                        } else {
                            let idx = args.get(1).map(|v| v.as_int()).unwrap_or(-1);
                            let fb = args
                                .get(2)
                                .and_then(|v| self.string_text(v))
                                .unwrap_or("")
                                .to_string();
                            (
                                self.json_of(recv).and_then(|v| match v {
                                    JsonValue::Arr(a) => {
                                        a.get(idx.max(0) as usize).cloned()
                                    }
                                    _ => None,
                                }),
                                fb,
                            )
                        };
                    return Ok(match value {
                        Some(JsonValue::Null) | None => {
                            if name == "getString" && matches!(value, None) {
                                return Err(self.throw_java(
                                    "Lorg/json/JSONException;",
                                    "No value for key",
                                ));
                            }
                            let s = self.new_string(&fallback);
                            Value::Ref(s)
                        }
                        Some(v) => {
                            let s = self.new_string(&v.as_display());
                            Value::Ref(s)
                        }
                    });
                }
                "optJSONObject" | "getJSONObject" | "optJSONArray" | "getJSONArray" => {
                    let want_obj = name.contains("JSONObject");
                    let value: Option<JsonValue> = if is_obj {
                        let key = args
                            .get(1)
                            .and_then(|v| self.string_text(v))
                            .unwrap_or("")
                            .to_string();
                        self.json_of(recv).and_then(|v| v.get(&key).cloned())
                    } else {
                        let idx = args.get(1).map(|v| v.as_int()).unwrap_or(-1);
                        self.json_of(recv).and_then(|v| match v {
                            JsonValue::Arr(a) => a.get(idx.max(0) as usize).cloned(),
                            _ => None,
                        })
                    };
                    let matched = match (&value, want_obj) {
                        (Some(JsonValue::Obj(_)), true) => true,
                        (Some(JsonValue::Arr(_)), false) => true,
                        _ => false,
                    };
                    if !matched {
                        if name.starts_with("get") {
                            return Err(self.throw_java(
                                "Lorg/json/JSONException;",
                                "not the requested JSON type",
                            ));
                        }
                        return Ok(Value::Ref(0));
                    }
                    let desc = if want_obj {
                        "Lorg/json/JSONObject;"
                    } else {
                        "Lorg/json/JSONArray;"
                    };
                    let holder = self.new_holder(desc);
                    if let Some(v) = value {
                        self.json_values.insert(holder, v);
                    }
                    return Ok(Value::Ref(holder));
                }
                "optInt" | "getInt" | "optLong" | "getLong" | "optBoolean" | "getBoolean"
                | "optDouble" | "getDouble" => {
                    let is_long = name.ends_with("Long");
                    let is_bool = name.ends_with("Boolean");
                    let is_double = name.ends_with("Double");
                    let value: Option<JsonValue> = if is_obj {
                        let key = args
                            .get(1)
                            .and_then(|v| self.string_text(v))
                            .unwrap_or("")
                            .to_string();
                        self.json_of(recv).and_then(|v| v.get(&key).cloned())
                    } else {
                        let idx = args.get(1).map(|v| v.as_int()).unwrap_or(-1);
                        self.json_of(recv).and_then(|v| match v {
                            JsonValue::Arr(a) => a.get(idx.max(0) as usize).cloned(),
                            _ => None,
                        })
                    };
                    let num: f64 = match &value {
                        Some(JsonValue::Num(n)) => n.parse().unwrap_or(0.0),
                        Some(JsonValue::Str(s)) => s.parse().unwrap_or(0.0),
                        Some(JsonValue::Bool(b)) => f64::from(*b),
                        _ => args.get(2).map(|v| v.as_f64()).unwrap_or(0.0),
                    };
                    if is_bool {
                        return Ok(Value::Int(i32::from(num != 0.0)));
                    }
                    if is_double {
                        return Ok(Value::Double(num));
                    }
                    if is_long {
                        return Ok(Value::Long(num as i64));
                    }
                    return Ok(Value::Int(num as i32));
                }
                "opt" | "get" => {
                    let value: Option<JsonValue> = if is_obj {
                        let key = args
                            .get(1)
                            .and_then(|v| self.string_text(v))
                            .unwrap_or("")
                            .to_string();
                        self.json_of(recv).and_then(|v| v.get(&key).cloned())
                    } else {
                        let idx = args.get(1).map(|v| v.as_int()).unwrap_or(-1);
                        self.json_of(recv).and_then(|v| match v {
                            JsonValue::Arr(a) => a.get(idx.max(0) as usize).cloned(),
                            _ => None,
                        })
                    };
                    return Ok(match value {
                        Some(v) => self.json_to_value(&v),
                        None => Value::Ref(0),
                    });
                }
                "put" => {
                    if is_obj {
                        if let Some(key) = args
                            .get(1)
                            .and_then(|v| self.string_text(v))
                            .map(str::to_string)
                        {
                            let val = args
                                .get(2)
                                .cloned()
                                .unwrap_or(Value::Ref(0));
                            let jv = self.value_to_json(&val, &sig);
                            let entry = self
                                .json_values
                                .entry(recv)
                                .or_insert_with(|| JsonValue::Obj(Vec::new()));
                            if let JsonValue::Obj(pairs) = entry {
                                if let Some(slot) =
                                    pairs.iter_mut().find(|(k, _)| *k == key)
                                {
                                    slot.1 = jv;
                                } else {
                                    pairs.push((key, jv));
                                }
                            }
                        }
                        return Ok(Value::Ref(recv));
                    }
                    // JSONArray.put(value) / put(index, value)
                    let (idx, val) = if args.len() >= 3 {
                        (
                            Some(args[1].as_int().max(0) as usize),
                            args[2].clone(),
                        )
                    } else {
                        (None, args.get(1).cloned().unwrap_or(Value::Ref(0)))
                    };
                    let jv = self.value_to_json(&val, &sig);
                    let entry = self
                        .json_values
                        .entry(recv)
                        .or_insert_with(|| JsonValue::Arr(Vec::new()));
                    if let JsonValue::Arr(items) = entry {
                        match idx {
                            Some(i) if i < items.len() => items[i] = jv,
                            Some(i) => {
                                while items.len() < i {
                                    items.push(JsonValue::Null);
                                }
                                items.push(jv);
                            }
                            None => items.push(jv),
                        }
                    }
                    return Ok(Value::Int(1));
                }
                "remove" => {
                    if is_obj {
                        if let Some(key) = args
                            .get(1)
                            .and_then(|v| self.string_text(v))
                            .map(str::to_string)
                        {
                            if let Some(JsonValue::Obj(pairs)) =
                                self.json_values.get_mut(&recv)
                            {
                                pairs.retain(|(k, _)| *k != key);
                            }
                        }
                    }
                    return Ok(Value::Ref(0));
                }
                _ => {}
            }
        }
        if cdot == "org.json.JSONObject" && name == "quote" {
            // org.json is framework surface on Android, not app code. The
            // app embeds the result in a script, so escaping must be exact.
            let s = args.first().and_then(|v| self.string_text(v)).unwrap_or("");
            let mut out = String::with_capacity(s.len() + 2);
            out.push('"');
            for c in s.chars() {
                match c {
                    '"' => out.push_str("\\\""),
                    '\\' => out.push_str("\\\\"),
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
                    c => out.push(c),
                }
            }
            out.push('"');
            let r = self.new_string(&out);
            return Ok(Value::Ref(r));
        }
        if cdot == "android.graphics.Color" && name == "parseColor" {
            let s = args
                .first()
                .and_then(|v| self.string_text(v))
                .unwrap_or("#000000")
                .trim_start_matches('#')
                .to_string();
            let v = u32::from_str_radix(&s, 16).unwrap_or(0);
            // #RGB, #RRGGBB and #AARRGGBB, as Android accepts them.
            let argb = match s.len() {
                3 => {
                    let (r, g, b) = (
                        (v >> 8) & 0xf,
                        (v >> 4) & 0xf,
                        v & 0xf,
                    );
                    0xff00_0000 | (r << 20) | (r << 16) | (g << 12) | (g << 8) | (b << 4) | b
                }
                6 => 0xff00_0000 | v,
                _ => v,
            };
            return Ok(Value::Int(argb as i32));
        }

        // java.util collection constructors are handled by the collections
        // block below (copy constructors must copy). This blanket arm used
        // to shadow it, leaving every `new HashSet<>(collection)` empty.
        if name == "<init>" && !class.starts_with("java/util/") {
            // Enum(String, int): remember name+ordinal in the same slots
            // the dedicated Enum block below reads. Without this every
            // ordinal() was 0 and $SwitchMap arrays stayed all-zero.
            if class == "java/lang/Enum" {
                if let Some(recv) = args.first().map(|v| v.as_ref()) {
                    if self.obj(recv).is_some() {
                        let ord = args.get(2).map(|v| v.as_int()).unwrap_or(0);
                        let name_ref =
                            args.get(1).cloned().unwrap_or(Value::Ref(0));
                        let heap_idx = recv as usize;
                        self.heap[heap_idx].value = Some(Value::Int(ord));
                        self.heap[heap_idx].elems =
                            Some(vec![name_ref, Value::Int(ord)]);
                    }
                }
                return Ok(Value::Void);
            }
            if class == "java/lang/Thread" {
                if let Some(recv) = args.first().map(|v| v.as_ref()) {
                    if self.obj(recv).is_some() {
                        if let Some(t) = args.get(1).filter(|v| v.as_ref() != 0).cloned() {
                            self.heap[recv as usize]
                                .fields
                                .insert("thread:target".into(), t);
                        }
                    }
                }
                return Ok(Value::Void);
            }
            if (class == "android/graphics/Rect" || class == "android/graphics/RectF")
                && args.len() >= 5
            {
                if let Some(recv) = args.first().map(|v| v.as_ref()) {
                    if self.obj(recv).is_some() {
                        for (i, part) in ["left", "top", "right", "bottom"].iter().enumerate() {
                            if let Some(v) = args.get(1 + i).cloned() {
                                for key in [
                                    format!("rect:{part}"),
                                    format!("{}.{}", cdot, part),
                                    format!("L{};:{part}", class.replace('/', "/")),
                                ] {
                                    self.heap[recv as usize]
                                        .fields
                                        .insert(key, v.clone());
                                }
                            }
                        }
                    }
                }
                return Ok(Value::Void);
            }
            // java.lang.ref.Reference<T>(T): remember the referent so
            // get() can return it — LifecycleRegistry holds its owner in a
            // WeakReference and treats a null get() as "Garbage collected".
            if class.starts_with("java/lang/ref/") {
                if let Some(recv) = args.first().map(|v| v.as_ref()) {
                    if self.obj(recv).is_some() {
                        let referent = args.get(1).cloned().unwrap_or(Value::Ref(0));
                        self.heap[recv as usize]
                            .fields
                            .insert("ref:referent".into(), referent);
                    }
                }
                return Ok(Value::Void);
            }
            // A throwable's message is the only part of an uncaught exception
            // that says what actually went wrong. Keep it so exception_text
            // can report it instead of just the class name.
            if (cdot.contains("Exception") || cdot.contains("Error") || cdot.contains("Throwable"))
                && sig.contains("Ljava/lang/String;")
            {
                if let Some(Value::Ref(m)) = args.get(1) {
                    if self.heap.get(*m as usize).map(|o| o.string.is_some()).unwrap_or(false) {
                        if let Some(recv) = args.first().map(|v| v.as_ref()) {
                            if let Some(o) = self.heap.get_mut(recv as usize) {
                                o.fields.insert("detailMessage".into(), Value::Ref(*m));
                            }
                        }
                    }
                }
            }
            return Ok(Value::Void);
        }
        if name == "<clinit>" {
            return Ok(Value::Void);
        }

        // System.out / System.err
        if class == "java/io/PrintStream" && (name == "println" || name == "print") {
            let text = args
                .get(1)
                .map(|v| self.describe(v))
                .unwrap_or_else(|| "null".into());
            if name == "println" {
                println!("{text}");
            } else {
                print!("{text}");
            }
            return Ok(Value::Void);
        }

        // String methods. CharSequence reaches here too: it declares `length()`
        // and a CharSequence is backed by the same string data.
        if class == "java/lang/String" || class == "java/lang/CharSequence" {
            let me = self
                .string_text(args.first().unwrap_or(&Value::Void))
                .map(|s| s.to_string());
            match name.as_str() {
                "getClass" => {
                    let t = self
                        .obj(args.first().map(|v| v.as_ref()).unwrap_or(0))
                        .map(|o| o.class_idx)
                        .unwrap_or(NO_INDEX);
                    let c = self.new_class_object(t);
                    return Ok(Value::Ref(c));
                }
                "substring" => {
                    let s = me.unwrap_or_default();
                    let ch: Vec<char> = s.chars().collect();
                    let a = args.get(1).map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
                    let b = args
                        .get(2)
                        .map(|v| v.as_int())
                        .unwrap_or(ch.len() as i32)
                        .max(0) as usize;
                    let a = a.min(ch.len());
                    let b = b.min(ch.len()).max(a);
                    let out: String = ch[a..b].iter().collect();
                    let r = self.new_string(&out);
                    return Ok(Value::Ref(r));
                }
                _ => {}
            }
            match name.as_str() {
                "length" => return Ok(Value::Int(me.unwrap_or_default().chars().count() as i32)),
                "isEmpty" => {
                    return Ok(Value::Int(
                        if me.unwrap_or_default().is_empty() { 1 } else { 0 },
                    ))
                }
                "toString" | "intern" | "trim" | "toLowerCase" | "toUpperCase" => {
                    let s = me.unwrap_or_default();
                    let out = match name.as_str() {
                        "trim" => s.trim().to_string(),
                        "toLowerCase" => s.to_lowercase(),
                        "toUpperCase" => s.to_uppercase(),
                        _ => s.clone(),
                    };
                    if out == s {
                        return Ok(args[0].clone());
                    }
                    let r = self.new_string(&out);
                    return Ok(Value::Ref(r));
                }
                "concat" => {
                    let mut s = me.unwrap_or_default();
                    let t = self
                        .string_text(args.get(1).unwrap_or(&Value::Void))
                        .unwrap_or("")
                        .to_string();
                    s.push_str(&t);
                    let r = self.new_string(&s);
                    return Ok(Value::Ref(r));
                }
                "charAt" => {
                    let i = args.get(1).map(|v| v.as_int()).unwrap_or(0) as usize;
                    let s = me.unwrap_or_default();
                    let ch = s.chars().nth(i).unwrap_or('\0');
                    return Ok(Value::Int(ch as i32));
                }
                "equals" => {
                    let a = me.unwrap_or_default();
                    // String.equals(null) is false. Degrading a null argument
                    // to "" made it true whenever the receiver was absent too,
                    // which is how a scan past an array's end never stops.
                    let eq = match self.string_text(args.get(1).unwrap_or(&Value::Void)) {
                        Some(b) => a == b,
                        None => false,
                    };
                    return Ok(Value::Int(if eq { 1 } else { 0 }));
                }
                "valueOf" => {
                    // Static: the value is the first argument, there is no
                    // receiver. char and boolean have their own spellings --
                    // a char is its glyph, a boolean is true/false, not 1/0.
                    let s = match args.first() {
                        Some(Value::Int(i)) if sig.starts_with("(C)") => {
                            char::from_u32(*i as u32).map(|c| c.to_string()).unwrap_or_default()
                        }
                        Some(Value::Int(i)) if sig.starts_with("(Z)") => {
                            if *i != 0 { "true".into() } else { "false".into() }
                        }
                        Some(v) => self.describe(v),
                        None => String::new(),
                    };
                    let r = self.new_string(&s);
                    return Ok(Value::Ref(r));
                }
                "equalsIgnoreCase" => {
                    let a = me.unwrap_or_default().to_lowercase();
                    let b = self
                        .string_text(args.get(1).unwrap_or(&Value::Void))
                        .unwrap_or("")
                        .to_lowercase();
                    return Ok(Value::Int(if a == b { 1 } else { 0 }));
                }
                "contains" => {
                    let a = me.unwrap_or_default();
                    let b = self
                        .string_text(args.get(1).unwrap_or(&Value::Void))
                        .unwrap_or("");
                    return Ok(Value::Int(if a.contains(b) { 1 } else { 0 }));
                }
                "startsWith" => {
                    let a = me.unwrap_or_default();
                    let b = self
                        .string_text(args.get(1).unwrap_or(&Value::Void))
                        .unwrap_or("");
                    return Ok(Value::Int(if a.starts_with(b) { 1 } else { 0 }));
                }
                "endsWith" => {
                    let a = me.unwrap_or_default();
                    let b = self
                        .string_text(args.get(1).unwrap_or(&Value::Void))
                        .unwrap_or("");
                    return Ok(Value::Int(if a.ends_with(b) { 1 } else { 0 }));
                }
                "indexOf" | "lastIndexOf" => {
                    // The fromIndex overloads matter: Kotlin's replace()
                    // loop is `indexOf(target, lastIndex)` advancing
                    // lastIndex each round. Ignoring fromIndex found the
                    // same match forever and the loop never terminated.
                    let a: Vec<char> = me.unwrap_or_default().chars().collect();
                    let from_raw = if args.len() >= 3 {
                        args[2].as_int()
                    } else if name == "lastIndexOf" {
                        a.len() as i32
                    } else {
                        0
                    };
                    let found: i32 = if sig.contains("(I") || sig.starts_with("indexOf(I")
                        || sig.starts_with("lastIndexOf(I")
                    {
                        // (int codePoint[, int from]) forms.
                        let ch = char::from_u32(args[1].as_int() as u32);
                        let from = from_raw.max(0) as usize;
                        let mut hit: Option<usize> = None;
                        if let Some(ch) = ch {
                            if name == "indexOf" {
                                hit = (from..a.len()).find(|&i| a[i] == ch);
                            } else {
                                let hi = (from.max(0) as usize).min(a.len().saturating_sub(1));
                                hit = (0..=hi.min(a.len().saturating_sub(1)))
                                    .rev()
                                    .find(|&i| a[i] == ch);
                            }
                        }
                        hit.map(|i| i as i32).unwrap_or(-1)
                    } else {
                        let b: Vec<char> = self
                            .string_text(args.get(1).unwrap_or(&Value::Void))
                            .unwrap_or("")
                            .chars()
                            .collect();
                        if b.is_empty() {
                            if name == "indexOf" {
                                (from_raw.max(0) as usize).min(a.len()) as i32
                            } else {
                                (from_raw.max(0) as usize).min(a.len()) as i32
                            }
                        } else if a.len() < b.len() {
                            -1
                        } else if name == "indexOf" {
                            let from = (from_raw.max(0) as usize).min(a.len());
                            let mut hit = -1i32;
                            let mut i = from;
                            while i + b.len() <= a.len() {
                                if a[i..i + b.len()] == b[..] {
                                    hit = i as i32;
                                    break;
                                }
                                i += 1;
                            }
                            hit
                        } else {
                            let from = (from_raw.max(0) as usize).min(a.len() - b.len());
                            let mut hit = -1i32;
                            let mut i = from as i32;
                            while i >= 0 {
                                if a[i as usize..i as usize + b.len()] == b[..] {
                                    hit = i;
                                    break;
                                }
                                i -= 1;
                            }
                            hit
                        }
                    };
                    return Ok(Value::Int(found));
                }
                "hashCode" => {
                    let s = me.unwrap_or_default();
                    let mut h: i32 = 0;
                    for c in s.encode_utf16() {
                        h = h.wrapping_mul(31).wrapping_add(c as i32);
                    }
                    return Ok(Value::Int(h));
                }
                _ => {}
            }
        }

        // Boxing. A boxed value has to carry its own rendering: Java's string
        // concatenation reaches Boolean.valueOf -> toString, and returning the
        // bare int made `false` print as `0` and `true` as `1`.
        if class == "java/lang/Boolean" {
            match name.as_str() {
                "valueOf" => {
                    let b = args.first().map(|v| v.as_int()).unwrap_or(0) != 0;
                    let idx = self.new_holder("Ljava/lang/Boolean;");
                    self.heap[idx as usize].value = Some(Value::Int(i32::from(b)));
                    self.heap[idx as usize].string =
                        Some(if b { "true".into() } else { "false".into() });
                    return Ok(Value::Ref(idx));
                }
                "booleanValue" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let idx = self.ensure_cell(recv, &class);
                    let v = self.heap[idx as usize].value.clone().unwrap_or(Value::Int(0));
                    return Ok(Value::Int(i32::from(v.as_int() != 0)));
                }
                "parseBoolean" => {
                    let t = self
                        .string_text(args.first().unwrap_or(&Value::Void))
                        .unwrap_or("")
                        .trim()
                        .to_ascii_lowercase();
                    return Ok(Value::Int(i32::from(t == "true")));
                }
                "toString" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let idx = self.ensure_cell(recv, &class);
                    let v = self.heap[idx as usize].value.clone().unwrap_or(Value::Int(0));
                    let r = self.new_string(if v.as_int() != 0 { "true" } else { "false" });
                    return Ok(Value::Ref(r));
                }
                _ => {}
            }
        }

        // Intrinsics.areEqual is Kotlin's null-safe == and the most-called
        // thing in the missing list. Identity for references, bitwise
        // otherwise, so 0 == 0.0 stays false.
        if cdot.ends_with("kotlin.jvm.internal.Intrinsics") && name == "areEqual" {
            let a = args.first().cloned().unwrap_or(Value::Ref(0));
            let b = args.get(1).cloned().unwrap_or(Value::Ref(0));
            let eq = match (&a, &b) {
                (Value::Ref(x), Value::Ref(y)) => x == y,
                (Value::Ref(x), _) | (_, Value::Ref(x)) => *x == 0,
                _ => a.as_long() == b.as_long(),
            };
            return Ok(Value::Int(i32::from(eq)));
        }

        // One thread, always the same one. Compose keys snapshots and slot
        // tables off it, and a stable identity is all they need.
        if cdot == "java.lang.Thread" && name == "currentThread" {
            return Ok(Value::Ref(self.main_thread()));
        }
        if cdot == "java.lang.Thread" && name == "getStackTrace" {
            return Ok(self.stack_trace());
        }
        // java.util.Random / ThreadLocalRandom: one LCG per instance, kept
        // in a fields slot. ThreadLocalRandom.current() must be a stable
        // singleton — Kotlin's Random adapter null-checks it on every use
        // ("current(...) must not be null"), which killed apps that merely
        // generated an ActivityResult request key.
        if cdot == "java.util.concurrent.ThreadLocalRandom" && name == "current" {
            return Ok(self.service("Ljava/util/concurrent/ThreadLocalRandom;"));
        }
        if cdot == "java.util.Random" || cdot == "java.util.concurrent.ThreadLocalRandom" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let mut next_u64 = |rt: &mut Runtime| -> u64 {
                let st = rt
                    .heap
                    .get(recv as usize)
                    .and_then(|o| o.fields.get("random:state"))
                    .map(|v| v.as_long() as u64)
                    .unwrap_or(0x2545_F491_4F6C_DD1D ^ (recv as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15));
                let next = st
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                if let Some(o) = rt.heap.get_mut(recv as usize) {
                    o.fields
                        .insert("random:state".into(), Value::Long(next as i64));
                }
                next >> 11
            };
            match name.as_str() {
                "nextInt" => {
                    let bound = args.get(1).map(|v| v.as_int()).unwrap_or(0);
                    let r = next_u64(self);
                    if args.len() >= 2 {
                        if bound <= 0 {
                            return Err(self.throw_java(
                                "Ljava/lang/IllegalArgumentException;",
                                &format!("bound must be positive: {bound}"),
                            ));
                        }
                        return Ok(Value::Int((r % bound as u64) as i32));
                    }
                    return Ok(Value::Int((r >> 21) as i32));
                }
                "nextLong" => {
                    let hi = next_u64(self);
                    let lo = next_u64(self);
                    return Ok(Value::Long(((hi << 21) | (lo >> 42)) as i64));
                }
                "nextDouble" => {
                    let r = next_u64(self);
                    return Ok(Value::Double((r >> 11) as f64 / (1u64 << 53) as f64));
                }
                "nextFloat" => {
                    let r = next_u64(self);
                    return Ok(Value::Float(((r >> 40) as f32) / ((1u64 << 24) as f32)));
                }
                "nextBoolean" => {
                    let r = next_u64(self);
                    return Ok(Value::Int(i32::from(r & 1 == 1)));
                }
                "nextBytes" => {
                    if let Some(arr) = args.get(1).map(|v| v.as_ref()) {
                        let len = self
                            .heap
                            .get(arr as usize)
                            .and_then(|o| o.elems.as_ref())
                            .map(|e| e.len())
                            .unwrap_or(0);
                        for i in 0..len {
                            let b = (next_u64(self) & 0xff) as i32;
                            let byte = if b > 127 { b - 256 } else { b };
                            if let Some(e) =
                                self.heap.get_mut(arr as usize).and_then(|o| o.elems.as_mut())
                            {
                                if i < e.len() {
                                    e[i] = Value::Int(byte);
                                }
                            }
                        }
                    }
                    return Ok(Value::Void);
                }
                _ => {}
            }
        }
        // A Charset is a named codec. Nothing here transcodes text, so the
        // name is the whole object -- but it has to be non-null: callers pass
        // it straight into constructors that reject null.
        if cdot == "java.nio.charset.Charset" {
            match name.as_str() {
                "forName" | "defaultCharset" => {
                    let n = args
                        .first()
                        .and_then(|v| self.string_text(v))
                        .unwrap_or("UTF-8")
                        .to_string();
                    let s = self.new_string(&n);
                    let r = self.new_holder("Ljava/nio/charset/Charset;");
                    self.heap[r as usize]
                        .fields
                        .insert("java.nio.charset.Charset:name".into(), Value::Ref(s));
                    return Ok(Value::Ref(r));
                }
                "name" | "toString" => {
                    let r = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    return Ok(self
                        .heap
                        .get(r as usize)
                        .and_then(|o| o.fields.get("java.nio.charset.Charset:name"))
                        .cloned()
                        .unwrap_or(Value::Ref(0)));
                }
                "isSupported" => return Ok(Value::Int(1)),
                _ => {}
            }
        }
        if cdot == "java.lang.StackTraceElement" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let field = match name.as_str() {
                "getClassName" => "className",
                "getMethodName" => "methodName",
                _ => "",
            };
            if !field.is_empty() {
                let key = format!("java.lang.StackTraceElement:{field}");
                return Ok(self
                    .heap
                    .get(recv as usize)
                    .and_then(|o| o.fields.get(&key))
                    .cloned()
                    .unwrap_or(Value::Ref(0)));
            }
            if name == "getLineNumber" {
                return Ok(Value::Int(-2));
            }
            if name == "getFileName" {
                return Ok(Value::Ref(0));
            }
        }
        if cdot == "java.lang.Thread" && (name == "getId" || name == "hashCode") {
            return Ok(if name == "getId" {
                Value::Long(1)
            } else {
                Value::Int(1)
            });
        }

        // Unboxing: a boxed number read back out is the number.
        if matches!(cdot.as_str(), "java.lang.Integer" | "java.lang.Long" | "java.lang.Float"
                | "java.lang.Double" | "java.lang.Number" | "java.lang.Byte"
                | "java.lang.Short" | "java.lang.Character")
            && matches!(name.as_str(),
                "intValue" | "longValue" | "floatValue" | "doubleValue")
        {
            let raw = args.first().cloned().unwrap_or(Value::Int(0));
            let v = if raw.as_ref() != 0 {
                self.cell_value(raw.as_ref())
            } else {
                raw
            };
            return Ok(match name.as_str() {
                "longValue" => Value::Long(v.as_long()),
                "floatValue" => Value::Float(v.as_f32()),
                "doubleValue" => Value::Double(v.as_f64()),
                _ => Value::Int(v.as_int()),
            });
        }
        if cdot == "java.lang.Float" && name == "valueOf" {
            let f = args.first().map(|v| v.as_f32()).unwrap_or(0.0);
            return Ok(Value::Ref(self.new_cell("Ljava/lang/Float;", Value::Float(f))));
        }
        if cdot == "java.lang.Float" && (name == "hashCode" || name == "isNaN") {
            let f = if sig.contains("(F)") {
                args.first().map(|v| v.as_f32()).unwrap_or(0.0)
            } else {
                let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                self.cell_value(recv).as_f32()
            };
            return Ok(if name == "hashCode" {
                Value::Int(f.to_bits() as i32)
            } else {
                Value::Int(i32::from(f.is_nan()))
            });
        }
        if cdot == "java.lang.Double" && name == "valueOf" {
            let d = args.first().map(|v| v.as_f64()).unwrap_or(0.0);
            return Ok(Value::Ref(self.new_cell("Ljava/lang/Double;", Value::Double(d))));
        }
        if cdot == "java.lang.Float" && name == "floatToRawIntBits" {
            return Ok(Value::Int(
                args.first().map(|v| v.as_f32()).unwrap_or(0.0).to_bits() as i32,
            ));
        }
        if cdot == "java.lang.Float" && name == "compare" {
            let a = args.first().map(|v| v.as_f32()).unwrap_or(0.0);
            let b = args.get(1).map(|v| v.as_f32()).unwrap_or(0.0);
            return Ok(Value::Int(if a < b { -1 } else if a > b { 1 } else { 0 }));
        }
        // A context plus another context is a context, and nothing here
        // schedules anything, so the left-hand one is the whole answer.
        if cdot.ends_with("kotlin.coroutines.CoroutineContext") && name == "plus" {
            return Ok(args.first().cloned().unwrap_or(Value::Ref(0)));
        }
        // Wrapping a map changes nothing: there is one thread to be safe from.
        // A read-only view of a collection is the collection itself as far as
        // reading goes -- and returning the same object keeps identity, which
        // callers compare. Returning null instead made every consumer treat
        // a populated set as empty.
        if cdot == "java.util.Collections"
            && matches!(
                name.as_str(),
                "unmodifiableSet"
                    | "unmodifiableList"
                    | "unmodifiableCollection"
                    | "unmodifiableMap"
                    | "unmodifiableSortedSet"
            )
        {
            return Ok(args.first().cloned().unwrap_or(Value::Ref(0)));
        }
        if cdot == "java.util.Collections" && name == "synchronizedMap" {
            return Ok(args.first().cloned().unwrap_or(Value::Ref(0)));
        }
        // Folding a modifier chain with no operation leaves it as it was.
        if cdot == "androidx.compose.ui.Modifier" && name == "foldIn" {
            return Ok(args.get(1).cloned().unwrap_or(Value::Ref(0)));
        }

        if class == "java/lang/Integer" || class == "java/lang/Long" {
            // The bit-twiddling statics. ScatterMap's probe step is one of
            // these: the slot index advances by the number of trailing zero
            // bits in a metadata word, and a result of zero there leaves the
            // index where it was, so the probe never moves and the lookup
            // spins forever. They were missing entirely.
            match name.as_str() {
                "numberOfTrailingZeros" => {
                    let v = args.first().map(|v| v.as_long()).unwrap_or(0);
                    let n = if class == "java/lang/Long" {
                        (v as u64).trailing_zeros()
                    } else {
                        (v as u32).trailing_zeros()
                    };
                    return Ok(Value::Int(n as i32));
                }
                "numberOfLeadingZeros" => {
                    let v = args.first().map(|v| v.as_long()).unwrap_or(0);
                    let n = if class == "java/lang/Long" {
                        (v as u64).leading_zeros()
                    } else {
                        (v as u32).leading_zeros()
                    };
                    return Ok(Value::Int(n as i32));
                }
                "bitCount" => {
                    let v = args.first().map(|v| v.as_long()).unwrap_or(0);
                    let n = if class == "java/lang/Long" {
                        (v as u64).count_ones()
                    } else {
                        (v as u32).count_ones()
                    };
                    return Ok(Value::Int(n as i32));
                }
                "lowestOneBit" => {
                    // isolate_lowest_one is what this is called in std, and it
                    // is still unstable, so spell it out.
                    #[allow(clippy::manual_isolate_lowest_one)]
                    {
                        let v = args.first().map(|v| v.as_long()).unwrap_or(0);
                        return Ok(Value::Long(v & v.wrapping_neg()));
                    }
                }
                "highestOneBit" => {
                    let v = args.first().map(|v| v.as_long()).unwrap_or(0);
                    let b: i64 = if class == "java/lang/Long" {
                        let n = (63 - (v as u64).leading_zeros() as i64).clamp(0, 63);
                        1i64 << n
                    } else {
                        let n = (31 - (v as u32).leading_zeros() as i32).clamp(0, 31);
                        (1i32 << n) as i64
                    };
                    return Ok(Value::Long(b));
                }
                "rotateLeft" | "rotateRight" => {
                    let v = args.first().map(|v| v.as_long()).unwrap_or(0);
                    let d = args.get(1).map(|v| v.as_int()).unwrap_or(0) as u32;
                    let wide = class == "java/lang/Long";
                    let r = if wide {
                        let x = v as u64;
                        let n = d % 64;
                        let r = if name == "rotateLeft" {
                            x.rotate_left(n)
                        } else {
                            x.rotate_right(n)
                        };
                        r as i64
                    } else {
                        let x = v as u32;
                        let n = d % 32;
                        let r = if name == "rotateLeft" {
                            x.rotate_left(n)
                        } else {
                            x.rotate_right(n)
                        };
                        r as i64
                    };
                    return Ok(Value::Long(r));
                }
                _ => {}
            }
            match name.as_str() {
                "parseInt" | "parseLong" => {
                    let s = self
                        .string_text(args.first().unwrap_or(&Value::Void))
                        .unwrap_or("")
                        .trim()
                        .to_string();
                    return Ok(Value::Int(s.parse::<i64>().unwrap_or(0) as i32));
                }
                "valueOf" => {
                    let v = args.first().cloned().unwrap_or(Value::Int(0));
                    return Ok(v);
                }
                "toString" => {
                    let v = args.first().cloned().unwrap_or(Value::Int(0));
                    let s = v.as_int().to_string();
                    let r = self.new_string(&s);
                    return Ok(Value::Ref(r));
                }
                _ => {}
            }
        }

        if class == "java/lang/StringBuilder" {
            let idx = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let cur = self.heap[idx as usize]
                .string
                .clone()
                .unwrap_or_default();
            match name.as_str() {
                "toString" => {
                    let r = self.new_string(&cur);
                    return Ok(Value::Ref(r));
                }
                "length" => return Ok(Value::Int(cur.chars().count() as i32)),
                _ => {
                    let more = if sig.starts_with("append(Z)") {
                        match args.get(1) {
                            Some(v) => (v.as_int() != 0).to_string(),
                            None => "null".into(),
                        }
                    } else {
                        args.get(1)
                            .map(|v| self.describe(v))
                            .unwrap_or_else(|| "null".into())
                    };
                    let mut s = cur;
                    s.push_str(&more);
                    self.heap[idx as usize].string = Some(s);
                    return Ok(args[0].clone());
                }
            }
        }

        if class == "java/lang/Object" {
            match name.as_str() {
                "hashCode" => return Ok(Value::Int(0)),
                "getClass" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let (odex, t) = self
                        .obj(recv)
                        .map(|o| (o.dex, o.class_idx))
                        .unwrap_or((self.cur, NO_INDEX));
                    // The Class object must live in the receiver's DEX:
                    // `represents` is an index into that file.
                    let saved = self.cur;
                    self.cur = odex;
                    let c = self.new_class_object(t);
                    self.cur = saved;
                    return Ok(Value::Ref(c));
                }
                "toString" => {
                    let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    // A String (or StringBuilder, whose content lives in the
                    // same slot) stringifies to its content, not its class
                    // name — returning "java/lang/String" here garbled every
                    // exception message built through Object.toString().
                    if self
                        .obj(recv)
                        .map(|o| o.string.is_some())
                        .unwrap_or(false)
                    {
                        return Ok(args[0].clone());
                    }
                    let t = self
                        .obj(recv)
                        .map(|o| self.dexes[o.dex].class_name(o.class_idx).to_string())
                        .unwrap_or_default();
                    let r = self.new_string(&t);
                    return Ok(Value::Ref(r));
                }
                _ => {}
            }
        }

        // java.util collections. Backed by `elems`; maps store key/value
        // pairs consecutively so iteration order is insertion order.
        if class.starts_with("java/util/") {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let a1 = args.get(1).cloned().unwrap_or(Value::Void);
            let is_set = class.contains("/Set") || class.contains("HashSet");
            let is_map = class.contains("/Map") || class.contains("HashMap");

            if name == "<init>" {
                let idx = self.ensure_holder(recv, &class);
                // Copy constructors (HashSet(Collection), ArrayList(Collection),
                // LinkedHashMap(Map), ...): the source payload is the whole
                // point -- androidx.webkit builds its supported-feature set
                // exactly this way (`new HashSet<>(Arrays.asList(factory
                // .getSupportedFeatures()))`), and ignoring the argument
                // left it permanently empty.
                if let Some(src) = args.get(1).map(|v| v.as_ref()) {
                    if src != 0 && src as usize != idx as usize {
                        if let Some(elems) =
                            self.obj(src).and_then(|o| o.elems.clone())
                        {
                            if let Some(e) = self.heap[idx as usize].elems.as_mut() {
                                e.clear();
                                e.extend(elems);
                            }
                        }
                    }
                }
                return Ok(Value::Void);
            }

            match (name.as_str(), is_map) {
                ("add", false) => {
                    let idx = self.ensure_holder(recv, &class);
                    // Sets reject duplicates. Equality is Java's: strings
                    // by content, not heap identity.
                    let exists = is_set
                        && self.heap[idx as usize]
                            .elems
                            .as_ref()
                            .map(|e| e.iter().any(|x| self.value_eq(x, &a1)))
                            .unwrap_or(false);
                    if exists {
                        return Ok(Value::Int(0));
                    }
                    if let Some(e) = self.heap[idx as usize].elems.as_mut() {
                        e.push(a1);
                    }
                    return Ok(Value::Int(1));
                }
                ("get", true) => {
                    let idx = self.ensure_holder(recv, &class);
                    if let Some(e) = self.heap[idx as usize].elems.as_ref() {
                        let mut i = 0;
                        while i + 1 < e.len() {
                            if self.value_eq(&e[i], &a1) {
                                return Ok(e[i + 1].clone());
                            }
                            i += 2;
                        }
                    }
                    return Ok(Value::Ref(0));
                }
                ("put", true) => {
                    let idx = self.ensure_holder(recv, &class);
                    let a2 = args.get(2).cloned().unwrap_or(Value::Void);
                    let existing_pos = self.heap[idx as usize]
                        .elems
                        .as_ref()
                        .map(|e| {
                            let mut i = 0;
                            while i + 1 < e.len() {
                                if self.value_eq(&e[i], &a1) {
                                    return Some(i + 1);
                                }
                                i += 2;
                            }
                            None
                        })
                        .unwrap_or(None);
                    if let Some(pos) = existing_pos {
                        if let Some(e) = self.heap[idx as usize].elems.as_mut() {
                            let old = std::mem::replace(&mut e[pos], a2);
                            return Ok(old);
                        }
                    }
                    if let Some(e) = self.heap[idx as usize].elems.as_mut() {
                        e.push(a1);
                        e.push(a2);
                    }
                    return Ok(Value::Ref(0));
                }
                ("contains", _) | ("containsKey", _) | ("containsValue", _) => {
                    let idx = self.ensure_holder(recv, &class);
                    let hit = self.heap[idx as usize]
                        .elems
                        .as_ref()
                        .map(|e| e.iter().any(|x| self.value_eq(x, &a1)))
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(hit)));
                }
                ("remove", _) => {
                    let idx = self.ensure_holder(recv, &class);
                    let pos = self.heap[idx as usize]
                        .elems
                        .as_ref()
                        .and_then(|e| e.iter().position(|x| self.value_eq(x, &a1)));
                    let mut removed = Value::Ref(0);
                    if let Some(p) = pos {
                        if let Some(e) = self.heap[idx as usize].elems.as_mut() {
                            if p < e.len() {
                                removed = e.remove(p);
                            }
                        }
                    }
                    return Ok(removed);
                }
                ("getOrDefault", true) => {
                    let idx = self.ensure_holder(recv, &class);
                    if let Some(e) = self.heap[idx as usize].elems.as_ref() {
                        let mut i = 0;
                        while i + 1 < e.len() {
                            if self.value_eq(&e[i], &a1) {
                                return Ok(e[i + 1].clone());
                            }
                            i += 2;
                        }
                    }
                    return Ok(args.get(2).cloned().unwrap_or(Value::Void));
                }
                ("keySet", true) | ("values", true) => {
                    let idx = self.new_holder("Ljava/util/HashSet;");
                    let pairs: Vec<Value> = self.heap[recv as usize]
                        .elems
                        .clone()
                        .unwrap_or_default();
                    let step = 2;
                    let skip = usize::from(name == "values");
                    let mut out = Vec::new();
                    let mut i = skip;
                    while i < pairs.len() {
                        out.push(pairs[i].clone());
                        i += step;
                    }
                    self.heap[idx as usize].elems = Some(out);
                    return Ok(Value::Ref(idx));
                }
                ("entrySet", true) => {
                    return Ok(Value::Ref(0));
                }
                ("putAll", true) => {
                    // Copy every pair from another map into this one.
                    let src = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                    let pairs = self.obj(src).and_then(|o| o.elems.clone()).unwrap_or_default();
                    let idx = self.ensure_holder(recv, &class);
                    let current = self.heap[idx as usize]
                        .elems
                        .clone()
                        .unwrap_or_default();
                    let mut to_add: Vec<Value> = Vec::new();
                    let mut i = 0;
                    while i + 1 < pairs.len() {
                        let known = current
                            .iter()
                            .chain(to_add.iter())
                            .any(|x| self.value_eq(x, &pairs[i]));
                        if !known {
                            to_add.push(pairs[i].clone());
                            to_add.push(pairs[i + 1].clone());
                        }
                        i += 2;
                    }
                    if let Some(e) = self.heap[idx as usize].elems.as_mut() {
                        e.extend(to_add);
                    }
                    return Ok(Value::Void);
                }
                ("iterator", _) => {
                    // Snapshot the elements; `value` then holds the cursor.
                    let items = self.obj(recv).and_then(|o| o.elems.clone()).unwrap_or_default();
                    let it = self.new_cell("Ljava/util/ArrayList$Itr;", Value::Int(0));
                    self.heap[it as usize].elems = Some(items);
                    return Ok(Value::Ref(it));
                }
                ("hasNext", _) if class.contains("Iterator") || class.contains("Itr") => {
                    let idx = self.ensure_cell(recv, &class);
                    let cur = self.heap[idx as usize].value.clone().unwrap_or(Value::Int(0)).as_int();
                    let n = self.heap[idx as usize].elems.as_ref().map(|e| e.len()).unwrap_or(0);
                    return Ok(Value::Int(i32::from((cur as usize) < n)));
                }
                ("next", _) if class.contains("Iterator") || class.contains("Itr") => {
                    let idx = self.ensure_cell(recv, &class);
                    let cur = self.heap[idx as usize].value.clone().unwrap_or(Value::Int(0)).as_int();
                    let got = self.heap[idx as usize]
                        .elems
                        .as_ref()
                        .and_then(|e| e.get(cur as usize).cloned());
                    self.heap[idx as usize].value = Some(Value::Int(cur + 1));
                    return Ok(got.unwrap_or(Value::Ref(0)));
                }
                ("isEmpty", _) => {
                    let idx = self.ensure_holder(recv, &class);
                    let n = self.heap[idx as usize].elems.as_ref().map(|e| e.len()).unwrap_or(0);
                    return Ok(Value::Int(i32::from(n == 0)));
                }
                ("clear", _) => {
                    let idx = self.ensure_holder(recv, &class);
                    if let Some(e) = self.heap[idx as usize].elems.as_mut() {
                        e.clear();
                    }
                    return Ok(Value::Void);
                }
                _ => {}
            }

            // Size differs: maps count entries, sequences count elements.
            if name == "size" {
                let idx = self.ensure_holder(recv, &class);
                let n = self.heap[idx as usize].elems.as_ref().map(|e| e.len()).unwrap_or(0);
                return Ok(Value::Int(if is_map { (n / 2) as i32 } else { n as i32 }));
            }
            // Index access (List / arrays wrapped as sequences).
            if name == "get" && !is_map {
                let idx = self.ensure_holder(recv, &class);
                let i = a1.as_int().max(0) as usize;
                return Ok(self.heap[idx as usize]
                    .elems
                    .as_ref()
                    .and_then(|e| e.get(i).cloned())
                    .unwrap_or(Value::Ref(0)));
            }
        }

        // Boxed primitives and atomics keep their payload in `value`.
        // AtomicReference is a one-slot cell that other threads compare
        // against, and Kotlin's lock acquisition is a compare-and-set retry
        // loop. Returning false here -- which is what happened when the real
        // DEX bytecode ran and hit an Unsafe call we do not have -- means a
        // lock can never be taken, and the app spins in the retry loop
        // forever instead of failing.
        // State.getValue(). Every MutableState keeps its value in a field
        // called `value`; reading it directly is both simpler and more correct
        // than reimplementing the snapshot machinery.
        // android.view.View and its relatives. There is no window and nothing
        // to draw, but these are called by AppCompat and EdgeToEdge on every
        // Activity's way up, and returning null there sends startup down
        // failure paths that have nothing to do with what we are testing.
        // The objects are inert and consistent: one Window per Activity, one
        // decor View under it, and a child list that behaves like a list.
        if class == "android/view/Window" {
            match name.as_str() {
                "getDecorView" => {
                    let r = args.first().map(|v| v.as_ref()).unwrap_or(0);
                    let idx = self.ensure_holder(r, &class);
                    if let Some(e) = self.heap[idx as usize].elems.as_ref() {
                        if let Some(first) = e.first() {
                            return Ok(first.clone());
                        }
                    }
                    let v = self.new_holder("Landroid/view/View;");
                    self.heap[idx as usize].elems = Some(vec![Value::Ref(v)]);
                    return Ok(Value::Ref(v));
                }
                "addFlags" | "clearFlags" | "setStatusBarColor" | "setNavigationBarColor"
                | "setStatusBarColorLongLived" | "setDecorFitsSystemWindows"
                | "setNavigationBarContrastEnforced" => return Ok(Value::Void),
                "getAttributes" => {
                    return Ok(self.service("Landroid/view/WindowManager$LayoutParams;"));
                }
                "getCallback" => {
                    // The Activity is its own Window.Callback on Android.
                    // Returning Void here made AppCompat throw
                    // "Window callback may not be null" during onCreate.
                    if self.activity != 0 {
                        return Ok(Value::Ref(self.activity));
                    }
                    return Ok(self.service("Landroid/view/Window$Callback;"));
                }
                "setCallback" => return Ok(Value::Void),
                "getContext" => return Ok(self.application()),
                _ => return Ok(Value::Void),
            }
        }

        if class == "android/view/ViewGroup" || class == "android/view/View" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let idx = self.ensure_holder(recv, &class);
            if name == "addView" {
                // addView(View) and addView(View, LayoutParams)
                let child = args.get(1).cloned().unwrap_or(Value::Ref(0));
                self.heap[idx as usize]
                    .elems
                    .get_or_insert_with(Vec::new)
                    .push(child);
                return Ok(Value::Void);
            }
            if name == "removeView" {
                let child = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                if let Some(e) = self.heap[idx as usize].elems.as_mut() {
                    e.retain(|v| v.as_ref() != child);
                }
                return Ok(Value::Void);
            }
            return match name.as_str() {
                "getChildCount" => Ok(Value::Int(
                    self.heap[idx as usize].elems.as_ref().map(|e| e.len()).unwrap_or(0) as i32,
                )),
                "getChildAt" => Ok(self.heap[idx as usize]
                    .elems
                    .as_ref()
                    .and_then(|e| e.get(args.get(1).map(|v| v.as_int()).unwrap_or(0) as usize))
                    .cloned()
                    .unwrap_or(Value::Ref(0))),
                "getContext" => Ok(self.application()),
                "getResources" => Ok(self.service("Landroid/content/res/Resources;")),
                "getId" => Ok(Value::Int(0)),
                _ => Ok(Value::Void),
            };
        }

        if class.ends_with("State") && name == "getValue" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            if let Some(o) = self.heap.get(recv as usize) {
                if o.dex < self.dexes.len() {
                    let key = format!(
                        "{}:value",
                        self.dexes[o.dex].type_name(o.class_idx)
                    );
                    if let Some(v) = self.heap[recv as usize].fields.get(&key).cloned() {
                        return Ok(v);
                    }
                }
            }
            return Ok(args.first().map(|v| v.as_ref()).map(Value::Ref).unwrap_or(Value::Ref(0)));
        }

        if class.contains("AtomicReference") {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let idx = self.ensure_cell(recv, &class);
            if self.heap[idx as usize].value.is_none() {
                self.heap[idx as usize].value = Some(Value::Ref(0));
            }
            let cur = self.heap[idx as usize].value.clone().unwrap_or(Value::Ref(0));
            match name.as_str() {
                "get" => return Ok(cur),
                "set" | "lazySet" => {
                    self.heap[idx as usize].value = args.get(1).cloned();
                    return Ok(Value::Void);
                }
                "getAndSet" => {
                    self.heap[idx as usize].value = args.get(1).cloned();
                    return Ok(cur);
                }
                "compareAndSet" | "weakCompareAndSet" => {
                    let want = args.get(1).cloned().unwrap_or(Value::Ref(0));
                    if cur == want {
                        self.heap[idx as usize].value = args.get(2).cloned();
                        return Ok(Value::Int(1));
                    }
                    return Ok(Value::Int(0));
                }
                "toString" => {
                    let r = self.new_string(&self.describe(&cur));
                    return Ok(Value::Ref(r));
                }
                _ => {}
            }
        }

        if class.contains("AtomicInteger") || class.contains("/Integer;") {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            match name.as_str() {
                "get" | "getAndIncrement" | "incrementAndGet" | "getAndAdd" | "addAndGet"
                | "getAndSet" | "getAndDecrement" | "decrementAndGet" => {
                    let idx = self.ensure_cell(recv, &class);
                    let cur = self.heap[idx as usize]
                        .value
                        .clone()
                        .unwrap_or(Value::Int(0))
                        .as_int();
                    let next = match name.as_str() {
                        "get" => cur,
                        "getAndIncrement" => {
                            self.heap[idx as usize].value = Some(Value::Int(cur + 1));
                            cur
                        }
                        "incrementAndGet" => {
                            cur + 1
                        }
                        "getAndDecrement" => {
                            self.heap[idx as usize].value = Some(Value::Int(cur - 1));
                            cur
                        }
                        "decrementAndGet" => cur - 1,
                        "getAndAdd" => {
                            let d = args.get(1).map(|v| v.as_int()).unwrap_or(0);
                            self.heap[idx as usize].value = Some(Value::Int(cur + d));
                            cur
                        }
                        "addAndGet" => {
                            let d = args.get(1).map(|v| v.as_int()).unwrap_or(0);
                            cur + d
                        }
                        _ => {
                            let v = args.get(1).cloned().unwrap_or(Value::Int(0));
                            self.heap[idx as usize].value = Some(v.clone());
                            v.as_int()
                        }
                    };
                    return Ok(Value::Int(next));
                }
                "set" | "lazySet" => {
                    let idx = self.ensure_cell(recv, &class);
                    let v = args.get(1).cloned().unwrap_or(Value::Int(0));
                    self.heap[idx as usize].value = Some(v.clone());
                    return Ok(Value::Void);
                }
                "intValue" => {
                    let idx = self.ensure_cell(recv, &class);
                    return Ok(self.heap[idx as usize]
                        .value
                        .clone()
                        .unwrap_or(Value::Int(0)));
                }
                _ => {}
            }
        }

        if name == "compareTo"
            && (class == "java/lang/Enum"
                || self.is_instance_named(
                    args.first().map(|v| v.as_ref()).unwrap_or(0),
                    "Ljava/lang/Enum;",
                ))
        {
            let ord_of = |rt: &Runtime, r: u32| -> i32 {
                rt.obj(r)
                    .and_then(|o| {
                        o.value
                            .clone()
                            .or_else(|| o.elems.as_ref().and_then(|e| e.get(1).cloned()))
                    })
                    .map(|v| v.as_int())
                    .unwrap_or(0)
            };
            let a = ord_of(self, args.first().map(|v| v.as_ref()).unwrap_or(0));
            let b = ord_of(self, args.get(1).map(|v| v.as_ref()).unwrap_or(0));
            return Ok(Value::Int(a.cmp(&b) as i32));
        }

        // android.app.Activity accessors. An Activity launched this way has a
        // single, empty context, so these hand back inert placeholders rather
        // than null, which would trip the caller's own null checks.
        if class == "android/app/Activity" {
            match name.as_str() {
                "getApplication" => {
                    let a = self.new_holder("Landroid/app/Application;");
                    return Ok(Value::Ref(a));
                }
                "getIntent" => {
                    let i = self.new_holder("Landroid/content/Intent;");
                    return Ok(Value::Ref(i));
                }
                "getPackageName" => {
                    return Ok(Value::Ref(self.new_string("org.fdroid")));
                }
                // ComponentActivity's constructor null-checks the result of
                // this before storing it, so returning null aborts startup
                // with a NullPointerException rather than anything useful.
                // The name is per-class so two Activities do not share one.
                "getLifecycle" | "getViewModelStore" | "getSavedStateRegistryOwner"
                | "getOnBackPressedDispatcher" => {
                    return Ok(self.service(&format!("L{class};$member;")));
                }
                _ => {}
            }
        }

        // AndroidX lifecycle. An Activity must have a Lifecycle before it can
        // register anything; the state machine itself is irrelevant here.
        if class == "androidx/lifecycle/LifecycleOwner" && name == "getLifecycle" {
            let l = self.new_holder("Landroidx/lifecycle/Lifecycle;");
            return Ok(Value::Ref(l));
        }
        if class == "androidx/lifecycle/LifecycleOwner"
            && (name == "addLifecycleObserver" || name == "removeLifecycleObserver")
        {
            return Ok(Value::Void);
        }
        if class == "androidx/lifecycle/Lifecycle" {
            match name.as_str() {
                "getCurrentState" => {
                    let st = self.new_holder("Landroidx/lifecycle/Lifecycle$State;");
                    return Ok(Value::Ref(st));
                }
                "addObserver" | "removeObserver" | "handleLifecycleEvent" => {
                    return Ok(Value::Void);
                }
                _ => {}
            }
        }
        // Lifecycle states are ordered, but the only question an app asks at
        // startup is "am I past CREATED?", which is always true once we let an
        // Activity run at all. Match on the method name and a State-ish class
        // so a resolution difference can't silently answer false.
        if name == "isAtLeast" && class.ends_with("State") {
            return Ok(Value::Int(1));
        }
        if name == "getCurrentState" && class.ends_with("Lifecycle") {
            let st = self.new_holder("Landroidx/lifecycle/Lifecycle$State;");
            return Ok(Value::Ref(st));
        }
        if name == "getLifecycle" && class.ends_with("LifecycleOwner") {
            let l = self.new_holder("Landroidx/lifecycle/Lifecycle;");
            return Ok(Value::Ref(l));
        }

        // Logging is pure I/O with no effect on control flow, so the whole
        // SLF4J surface is a no-op.
        if class == "org/slf4j/Logger" {
            return Ok(Value::Void);
        }
        if class == "org/slf4j/LoggerFactory" && name == "getLogger" {
            let t = self.type_index_for("Lorg/slf4j/Logger;");
            let l = self.alloc(t);
            return Ok(Value::Ref(l));
        }

        // java.lang.Class — `represents` holds the described type.
        if class == "java/lang/Class" {
            let represented = self
                .obj(args.first().map(|v| v.as_ref()).unwrap_or(0))
                .and_then(|o| o.represents);
            match name.as_str() {
                "getName" => {
                    // The represented type index lives in the Class object's
                    // own DEX, which is not necessarily the running one.
                    let n = args
                        .first()
                        .and_then(|v| self.obj(v.as_ref()))
                        .and_then(|o| o.represents.map(|t| (o.dex, t)))
                        .map(|(d, t)| self.dexes[d].class_name(t).replace('/', "."))
                        .unwrap_or_default();
                    let r = self.new_string(&n);
                    return Ok(Value::Ref(r));
                }
                "getSimpleName" => {
                    let n = represented
                        .map(|t| {
                            let full = self.d().class_name(t).replace('/', ".");
                            full.rsplit('.').next().unwrap_or("").to_string()
                        })
                        .unwrap_or_default();
                    let r = self.new_string(&n);
                    return Ok(Value::Ref(r));
                }
                "getCanonicalName" => {
                    // Null for anonymous/local classes — ViewModelProvider
                    // throws "Local and anonymous classes can not be
                    // ViewModels" on exactly that null, so this must answer
                    // for ordinary named classes.
                    let full = args
                        .first()
                        .and_then(|v| self.obj(v.as_ref()))
                        .and_then(|o| o.represents.map(|t| (o.dex, t)))
                        .map(|(d, t)| self.dexes[d].class_name(t).replace('/', "."))
                        .unwrap_or_default();
                    let is_anon = full
                        .rsplit('$')
                        .next()
                        .map(|seg| seg.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false))
                        .unwrap_or(false);
                    if is_anon || full.is_empty() {
                        return Ok(Value::Ref(0));
                    }
                    let canon = full.replace('$', ".");
                    let r = self.new_string(&canon);
                    return Ok(Value::Ref(r));
                }
                "isAnonymousClass" => {
                    let full = args
                        .first()
                        .and_then(|v| self.obj(v.as_ref()))
                        .and_then(|o| o.represents.map(|t| (o.dex, t)))
                        .map(|(d, t)| self.dexes[d].class_name(t).to_string())
                        .unwrap_or_default();
                    let anon = full
                        .rsplit('$')
                        .next()
                        .map(|seg| seg.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false))
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(anon)));
                }
                "isLocalClass" | "isMemberClass" | "isPrimitive" => {
                    let full = args
                        .first()
                        .and_then(|v| self.obj(v.as_ref()))
                        .and_then(|o| o.represents.map(|t| (o.dex, t)))
                        .map(|(d, t)| self.dexes[d].type_name(t).to_string())
                        .unwrap_or_default();
                    let v = match name.as_str() {
                        "isPrimitive" => full.len() == 1,
                        "isLocalClass" => full.rsplit('$').next().map(|seg| {
                            seg.chars().next().map(|c| c.is_ascii_digit()).unwrap_or(false)
                                && seg.chars().any(|c| c.is_ascii_alphabetic())
                        }).unwrap_or(false),
                        _ => full.contains('$'),
                    };
                    return Ok(Value::Int(i32::from(v)));
                }
                "isArray" => {
                    let t = args
                        .first()
                        .and_then(|v| self.obj(v.as_ref()))
                        .and_then(|o| o.represents.map(|x| (o.dex, x)))
                        .map(|(d, t)| self.dexes[d].type_name(t).starts_with('['))
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(t)));
                }
                "isInterface" | "isEnum" => {
                    let v = represented
                        .and_then(|t| {
                            let (d, _) = args
                                .first()
                                .and_then(|v| self.obj(v.as_ref()))
                                .map(|o| (o.dex, o.class_idx))
                                .unwrap_or((self.cur, t));
                            self.dexes[d].class_def(t).map(|cd| (d, cd))
                        })
                        .map(|(d, cd)| {
                            if name == "isInterface" {
                                cd.access_flags & 0x0200 != 0
                            } else {
                                cd.superclass_idx != NO_INDEX
                                    && self.dexes[d].type_name(cd.superclass_idx)
                                        == "Ljava/lang/Enum;"
                            }
                        })
                        .unwrap_or(false);
                    return Ok(Value::Int(i32::from(v)));
                }
                "getSuperclass" => {
                    let sup = represented.and_then(|t| {
                        let (d, _) = args
                            .first()
                            .and_then(|v| self.obj(v.as_ref()))
                            .map(|o| (o.dex, o.class_idx))
                            .unwrap_or((self.cur, t));
                        self.dexes[d]
                            .class_def(t)
                            .filter(|cd| cd.superclass_idx != NO_INDEX)
                            .map(|cd| (d, cd.superclass_idx))
                    });
                    return Ok(match sup {
                        Some((d, t)) => {
                            let saved = self.cur;
                            self.cur = d;
                            let c = self.new_class_object(t);
                            self.cur = saved;
                            Value::Ref(c)
                        }
                        None => Value::Ref(0),
                    });
                }
                "getInterfaces" => {
                    let t = self.type_index_for("Ljava/lang/Class;");
                    let a = self.new_array(t, 0);
                    return Ok(Value::Ref(a));
                }
                "getComponentType" => {
                    let desc = args
                        .first()
                        .and_then(|v| self.obj(v.as_ref()))
                        .and_then(|o| o.represents.map(|t| (o.dex, t)))
                        .map(|(d, t)| self.dexes[d].type_name(t).to_string())
                        .unwrap_or_default();
                    if let Some(comp) = desc.strip_prefix('[') {
                        let (dex, t) = self
                            .resolve_class_any(comp)
                            .unwrap_or_else(|| (self.cur, self.type_index_for(comp)));
                        let saved = self.cur;
                        self.cur = dex;
                        let c = self.new_class_object(t);
                        self.cur = saved;
                        return Ok(Value::Ref(c));
                    }
                    return Ok(Value::Ref(0));
                }
                "getClassLoader" => {
                    return Ok(self.service("Ljava/lang/ClassLoader;"));
                }
                "getModifiers" => {
                    let m = represented
                        .and_then(|t| {
                            let (d, _) = args
                                .first()
                                .and_then(|v| self.obj(v.as_ref()))
                                .map(|o| (o.dex, o.class_idx))
                                .unwrap_or((self.cur, t));
                            self.dexes[d].class_def(t).map(|cd| cd.access_flags)
                        })
                        .unwrap_or(0);
                    return Ok(Value::Int(m as i32));
                }
                _ => {}
            }
        }

        if cdot == "java.lang.Package" && name == "getName" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let pkg = self
                .heap
                .get(recv as usize)
                .and_then(|o| o.string.clone())
                .unwrap_or_default();
            let r = self.new_string(&pkg);
            return Ok(Value::Ref(r));
        }

        if (class == "java/lang/String" || class == "java/lang/StringBuilder")
            && name == "format"
        {
            let fmt = self
                .string_text(args.get(1).unwrap_or(&Value::Void))
                .unwrap_or("")
                .to_string();
            let mut out = String::new();
            let mut chars = fmt.chars().peekable();
            let mut argi = 0usize;
            while let Some(c) = chars.next() {
                if c != '%' {
                    out.push(c);
                    continue;
                }
                match chars.next() {
                    Some('%') => out.push('%'),
                    Some(spec) => {
                        let mut width = String::new();
                        let mut s = spec;
                        if s.is_ascii_digit() {
                            width.push(s);
                            s = chars.next().unwrap_or('s');
                        }
                        let v = args.get(2 + argi).cloned().unwrap_or(Value::Void);
                        argi += 1;
                        out.push_str(&self.format_one(s, width.parse::<usize>().unwrap_or(0), &v));
                    }
                    None => out.push('%'),
                }
            }
            let r = self.new_string(&out);
            return Ok(Value::Ref(r));
        }

        // ---- shims answered from the missing-shim frontier -----------------
        //
        // Each branch carries a missing-shim signature that reached here in a
        // real run; the answer mirrors what ART would have done for the
        // program state we actually model, not an arbitrary default.

        // java.lang.Math — only the comparison overloads appear.
        if class == "java/lang/Math" && (name == "max" || name == "min") {
            let a = args.first().cloned().unwrap_or(Value::Int(0));
            let b = args.get(1).cloned().unwrap_or(Value::Int(0));
            let max = name == "max";
            return Ok(match &a {
                Value::Long(_) => Value::Long(if max { a.as_long().max(b.as_long()) } else { a.as_long().min(b.as_long()) }),
                Value::Float(_) => Value::Float(if max { a.as_f32().max(b.as_f32()) } else { a.as_f32().min(b.as_f32()) }),
                Value::Double(_) => Value::Double(if max { a.as_f64().max(b.as_f64()) } else { a.as_f64().min(b.as_f64()) }),
                _ => Value::Int(if max { a.as_int().max(b.as_int()) } else { a.as_int().min(b.as_int()) }),
            });
        }

        // Monotonic uptime. A real system clock keeps android.os.Handler
        // postDelayed fences working; zero as a constant would make every
        // pending fence "due now" and reorder real work.
        if class == "android/os/SystemClock" && name == "uptimeMillis" {
            let ups = self.start.elapsed().as_millis().min(i64::MAX as u128) as i64;
            return Ok(Value::Long(ups));
        }

        // TextUtils.isEmpty(Int, String) — the truth of the emptiness.
        if class == "android/text/TextUtils" && name == "isEmpty" {
            let s = self
                .string_text(args.get(1).unwrap_or(&Value::Void))
                .map(|s| s.is_empty())
                .unwrap_or(true);
            return Ok(Value::Int(i32::from(s)));
        }

        if class == "android/app/NotificationManager" && (name == "cancel" || name == "notify") {
            return Ok(Value::Void);
        }

        if class == "android/app/UiModeManager" && name == "getNightMode" {
            return Ok(Value::Int(0));
        }

        if class == "android/os/LocaleList" && name == "toLanguageTags" {
            let r = self.new_string("en-US");
            return Ok(Value::Ref(r));
        }

        if class == "android/content/res/Configuration" && name == "getLocales" {
            return Ok(self.service("Landroid/os/LocaleList;"));
        }

        if class == "java/util/concurrent/locks/Lock"
            && (name == "lock" || name == "lockInterruptibly" || name == "unlock")
        {
            return Ok(Value::Void);
        }

        // kotlinx.coroutines: a dispatcher's .immediate is the same object.
        if class.ends_with("CoroutineDispatcher") && name == "getImmediate" {
            return Ok(args.first().cloned().unwrap_or(Value::Ref(0)));
        }

        // kotlinx.serialization descriptors. Nothing here serialises real
        // values, so a descriptor is a named opaque object and `kind` is
        // CLASS, which is what every `SerialDescriptor` factory yields.
        if cdot.ends_with("serialization.KSerializer") && name == "getDescriptor" {
            return Ok(self.service("Lkotlinx/serialization/descriptors/SerialDescriptor;"));
        }
        if cdot.ends_with("serialization.descriptors.SerialDescriptor") && name == "getKind" {
            return Ok(self.service("Lkotlinx/serialization/descriptors/SerialKind;"));
        }
        if cdot.ends_with("serialization.descriptors.SerialDescriptorsKt")
            && (name == "SerialDescriptor" || name == "buildClassSerialDescriptor")
        {
            return Ok(Value::Ref(self.new_holder(
                "Lkotlinx/serialization/descriptors/SerialDescriptor;",
            )));
        }

        // androidx.window: foldable support never runs without a real display
        // service, so the extension provider is inert and its API level 1.
        if cdot.ends_with("sidecar.SidecarProvider") && name == "getApiVersion" {
            let r = self.new_string("1.0");
            return Ok(Value::Ref(r));
        }
        if cdot.ends_with("WindowExtensionsProvider") && name == "getWindowExtensions" {
            return Ok(self.service("Landroidx/window/extensions/WindowExtensions;"));
        }
        if cdot.ends_with("WindowExtensions") && name == "getVendorApiLevel" {
            return Ok(Value::Int(1));
        }
        if cdot.ends_with("Decorator") && name == "decorate" {
            return Ok(args.get(1).cloned().unwrap_or(Value::Ref(0)));
        }
        if cdot.ends_with("WindowInfoTracker") && name == "windowLayoutInfo" {
            return Ok(Value::Ref(self.new_holder("Lkotlinx/coroutines/flow/Flow;")));
        }

        // Compose runtime bookkeeping. Defaults/providers contribute nothing
        // on a single-composition run, but they must *run*, else the slot
        // table and every following read fall behind the app's expectations.
        if cdot.ends_with("runtime.Composer") && name == "getCurrentCompositionLocalMap" {
            return Ok(self.service("Landroidx/compose/runtime/CompositionLocalMap;"));
        }

        // Serialised Kotlin objects need a kind; CLASS is what every
        // descriptor factory installs here.
        if cdot.ends_with("serialization.descriptors.SerialDescriptor") && name == "elements" {
            return Ok(Value::Ref(self.new_holder("Ljava/lang/Object;")));
        }

        // Compose's bookkeeping around defaults and providers is pure slot
        // discipline: it opens a scope the matching `end*` closes. Skipping
        // the open would leave the following `end*` unmatched and the slot
        // table out of step with the app, so these run as true no-ops —
        // they open and close nothing we track, but their * ,-matched
        // paired call sites stay synchronised.
        if cdot.ends_with("runtime.Composer")
            && matches!(
                name.as_str(),
                "startDefaults" | "endDefaults"
                    | "startProviders" | "endProviders"
                    | "startProvider" | "endProvider"
                    | "startProcedure" | "endProcedure"
            )
        {
            return Ok(Value::Void);
        }
        if cdot.ends_with("runtime.snapshots.Snapshot") && name == "recordModified$runtime" {
            return Ok(Value::Void);
        }
        // A provided value is a wrapper; the only thing a default provider
        // needs back is *something* stable per call.
        if cdot.ends_with("runtime.ProvidableCompositionLocal")
            && name.starts_with("defaultProvidedValue")
        {
            return Ok(Value::Ref(
                self.new_holder("Landroidx/compose/runtime/ProvidedValue;"),
            ));
        }

        // Snapshots: a global snapshot is read-only and has no write observer
        // registered, which the caller null-checks -- null is the real answer.
        if cdot.ends_with("runtime.snapshots.Snapshot") && name == "getReadOnly" {
            return Ok(Value::Int(1));
        }
        if cdot.ends_with("runtime.snapshots.Snapshot") && name == "getWriteObserver$runtime" {
            return Ok(Value::Ref(0));
        }

        // PersistentList.addAll must NOT return the receiver: the whole point
        // of the persistent type is that the old list keeps its contents.
        if cdot.ends_with("external.kotlinx.collections.immutable.PersistentList")
            && name == "addAll"
        {
            let src = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let other = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
            let mut items = self.obj(src).and_then(|o| o.elems.clone()).unwrap_or_default();
            items.extend(self.obj(other).and_then(|o| o.elems.clone()).unwrap_or_default());
            let idx = self.new_holder(
                "Landroidx/compose/runtime/external/kotlinx/collections/immutable/PersistentList;",
            );
            self.heap[idx as usize].elems = Some(items);
            return Ok(Value::Ref(idx));
        }

        // kotlin.Lazy: evaluate Function0 exactly once and remember it.
        if cdot.ends_with("kotlin.LazyKt__LazyJVMKt")
            && (name == "lazy" || name == "lazy$default")
        {
            let f = args.get(1).cloned().unwrap_or(Value::Ref(0));
            let idx = self.new_holder("Lkotlin/Lazy;");
            self.heap[idx as usize].elems = Some(vec![f, Value::Ref(0), Value::Int(0)]);
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("kotlin.Lazy") && name == "getValue" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            if let Some(o) = self.obj(recv) {
                let done = matches!(o.elems.as_ref().and_then(|e| e.get(2)), Some(Value::Int(1)));
                if !done {
                    let f = self
                        .heap
                        .get(recv as usize)
                        .and_then(|o| o.elems.as_ref().and_then(|e| e.first()).cloned())
                        .unwrap_or(Value::Ref(0));
                    let v = self.call_function0(f.as_ref());
                    if let Some(e) = self.heap.get_mut(recv as usize) {
                        if let Some(e) = e.elems.as_mut() {
                            e[1] = v;
                            if e.len() > 2 {
                                e[2] = Value::Int(1);
                            }
                        }
                    }
                }
                return Ok(self
                    .heap
                    .get(recv as usize)
                    .and_then(|o| o.elems.as_ref().and_then(|e| e.get(1)).cloned())
                    .unwrap_or(Value::Ref(0)));
            }
        }

        // kotlin.sequences: generateSequence(f) produces whatever `f` stops
        // returning null for. The iterator caches one peeked-ahead item.
        if cdot.ends_with("kotlin.sequences.SequencesKt__SequencesKt")
            && name.starts_with("generateSequence")
        {
            let f = args.first().cloned().unwrap_or(Value::Ref(0));
            let idx = self.new_holder("Lkotlin/sequences/Sequence;");
            self.heap[idx as usize].elems = Some(vec![f]);
            return Ok(Value::Ref(idx));
        }
        if class.ends_with("kotlin/sequences/Sequence") && name == "iterator" {
            let f = self.obj(args.first().map(|v| v.as_ref()).unwrap_or(0))
                .and_then(|o| o.elems.as_ref().and_then(|e| e.first()).cloned())
                .unwrap_or(Value::Ref(0));
            let it = self.new_cell("Ljava/util/Sequence$Itr;", Value::Int(0));
            self.heap[it as usize].elems = Some(vec![f, Value::Ref(0), Value::Int(0)]);
            return Ok(Value::Ref(it));
        }
        if class.contains("Sequence$Itr") {
            // Layout: e[0]=the Function0, e[1]=peeked value (Ref(0)=none),
            // e[2]=done flag as Int(0)/Int(1).
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let o = self.obj(recv).cloned();
            if let Some(o) = o {
                let done = matches!(o.elems.as_ref().and_then(|e| e.get(2)), Some(Value::Int(1)));
                if name == "hasNext" {
                    if done {
                        return Ok(Value::Int(0));
                    }
                    let peeked = !o
                        .elems
                        .as_ref()
                        .and_then(|e| e.get(1))
                        .map(|v| matches!(v, Value::Ref(0)))
                        .unwrap_or(true);
                    if peeked {
                        return Ok(Value::Int(1));
                    }
                    // Nothing peeked ahead: ask the producer itself.
                    let f = o
                        .elems
                        .as_ref()
                        .and_then(|e| e.first())
                        .cloned()
                        .unwrap_or(Value::Ref(0));
                    let v = self.call_function0(f.as_ref());
                    if let Some(e) = self.heap.get_mut(recv as usize).and_then(|h| h.elems.as_mut()) {
                        if matches!(v, Value::Ref(0)) {
                            e[2] = Value::Int(1);
                            return Ok(Value::Int(0));
                        }
                        e[1] = v;
                    }
                    return Ok(Value::Int(1));
                }
                if name == "next" {
                    let cached = o.elems.as_ref().and_then(|e| e.get(1)).cloned();
                    if let Some(e) = self.heap.get_mut(recv as usize).and_then(|h| h.elems.as_mut()) {
                        e[1] = Value::Ref(0);
                    }
                    return Ok(cached.unwrap_or(Value::Ref(0)));
                }
            }
        }

        // java.util.Arrays on Object[] holders.
        if cdot == "java.util.Arrays" && name == "copyOf" {
            let src = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let n = args.get(1).map(|v| v.as_int()).unwrap_or(0).max(0) as usize;
            let mut items = self.obj(src).and_then(|o| o.elems.clone()).unwrap_or_default();
            items.extend(
                std::iter::repeat_n(Value::Ref(0), n.saturating_sub(items.len()).min(1024)),
            );
            items.truncate(n);
            // Keep the source array's own type so aget on the copy behaves
            // exactly like aget on the original.
            let (dex_id, t) = self
                .obj(src)
                .map(|o| {
                    let (dex, ci) = (o.dex, o.class_idx);
                    if dex < self.dexes.len() && ci != NO_INDEX {
                        (dex, ci)
                    } else {
                        (self.cur, self.type_index_for("Ljava/lang/Object;"))
                    }
                })
                .unwrap_or((self.cur, self.type_index_for("Ljava/lang/Object;")));
            let saved = self.cur;
            self.cur = dex_id;
            let idx = self.alloc(t);
            self.cur = saved;
            self.heap[idx as usize].elems = Some(items);
            return Ok(Value::Ref(idx));
        }
        if cdot == "java.util.Arrays" && name == "equals" {
            let a = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let b = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
            let same = match (self.obj(a), self.obj(b)) {
                (Some(x), Some(y)) => {
                    let x = x.elems.clone().unwrap_or_default();
                    let y = y.elems.clone().unwrap_or_default();
                    x.len() == y.len() && x.iter().zip(&y).all(|(p, q)| p == q)
                }
                (None, None) => args.first() == args.get(1),
                _ => false,
            };
            return Ok(Value::Int(i32::from(same)));
        }

        // An ArrayDeque-style iterator works on any holder; java/util/* above
        // already answers collection instances, so reaching here means the
        // receiver was Iterable-typed on a stub object. Collection, Set and
        // List all declare iterator() themselves, so the call site names them
        // just as often as Iterable.
        if (cdot == "java.lang.Iterable"
            || cdot == "java.util.Collection"
            || cdot == "java.util.Set"
            || cdot == "java.util.List")
            && name == "iterator"
        {
            let items: Vec<Value> = self
                .obj(args.first().map(|v| v.as_ref()).unwrap_or(0))
                .and_then(|o| o.elems.clone())
                .unwrap_or_default();
            let it = self.new_cell("Ljava/util/ArrayList$Itr;", Value::Int(0));
            self.heap[it as usize].elems = Some(items);
            return Ok(Value::Ref(it));
        }
        if cdot.ends_with("kotlin.collections.CollectionsKt__IterablesKt")
            && name == "collectionSizeOrDefault"
        {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let n = self
                .obj(recv)
                .and_then(|o| o.elems.as_ref().map(|e| e.len()))
                .unwrap_or(0);
            return Ok(Value::Int(if n > 0 {
                n as i32
            } else {
                args.get(1).map(|v| v.as_int()).unwrap_or(0)
            }));
        }
        if cdot.ends_with("kotlin.collections.CollectionsKt__CollectionsKt")
            && matches!(name.as_str(), "emptyList" | "emptyIterable" | "emptyIterator")
        {
            let idx = self.new_holder("Ljava/util/ArrayList;");
            self.heap[idx as usize].elems = Some(Vec::new());
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("kotlin.collections.CollectionsKt__CollectionsKt")
            && (name == "arrayListOf" || name.starts_with("listOf("))
        {
            let src = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let items = self.obj(src).and_then(|o| o.elems.clone()).unwrap_or_default();
            let idx = self.new_holder("Ljava/util/ArrayList;");
            self.heap[idx as usize].elems = Some(items);
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("kotlin.collections.CollectionsJVMKt")
            && name.starts_with("listOf")
        {
            let idx = self.new_holder("Ljava/util/ArrayList;");
            self.heap[idx as usize].elems = Some(vec![args.first().cloned().unwrap_or(Value::Ref(0))]);
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("kotlin.collections.MapsKt__MapsKt") && name == "emptyMap" {
            let idx = self.new_holder("Ljava/util/HashMap;");
            self.heap[idx as usize].elems = Some(Vec::new());
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("kotlin.collections.MapsKt__MapsJVMKt")
            && matches!(name.as_str(), "mapOf" | "mapOf$" | "mutableMapOf" | "hashMapOf")
        {
            // Kotlin statics carry the varargs Object[] of Pairs after the
            // receiver; flatten each Pair's [key, value] into the map holder.
            let mut pairs: Vec<Value> = Vec::new();
            for v in args {
                let e = self.obj(v.as_ref()).and_then(|o| o.elems.clone());
                for pair in e.unwrap_or_default() {
                    if let Some(mut kv) = self.obj(pair.as_ref()).and_then(|o| o.elems.clone()) {
                        kv.truncate(2);
                        pairs.extend(kv);
                    }
                }
            }
            let idx = self.new_holder("Ljava/util/HashMap;");
            self.heap[idx as usize].elems = Some(pairs);
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("kotlin.collections.MapsKt__MapsJVMKt") && name == "mapCapacity" {
            return Ok(args.first().cloned().unwrap_or(Value::Int(0)));
        }
        if cdot.ends_with("kotlin.TuplesKt") && name == "to" {
            let idx = self.new_holder("Lkotlin/Pair;");
            self.heap[idx as usize].elems = Some(vec![
                args.first().cloned().unwrap_or(Value::Ref(0)),
                args.get(1).cloned().unwrap_or(Value::Ref(0)),
            ]);
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("kotlin.ranges.RangesKt___RangesKt")
            && matches!(name.as_str(), "coerceAtLeast" | "coerceAtMost")
        {
            let a = args.first().cloned().unwrap_or(Value::Int(0));
            let b = args.get(1).cloned().unwrap_or(Value::Int(0));
            let max = name == "coerceAtLeast";
            return Ok(match &a {
                Value::Long(_) => Value::Long(if max { a.as_long().max(b.as_long()) } else { a.as_long().min(b.as_long()) }),
                Value::Float(_) => Value::Float(if max { a.as_f32().max(b.as_f32()) } else { a.as_f32().min(b.as_f32()) }),
                Value::Double(_) => Value::Double(if max { a.as_f64().max(b.as_f64()) } else { a.as_f64().min(b.as_f64()) }),
                _ => Value::Int(if max { a.as_int().max(b.as_int()) } else { a.as_int().min(b.as_int()) }),
            });
        }
        if cdot.ends_with("kotlin.text.CharsKt__CharJVMKt") && name == "checkRadix" {
            return Ok(args.first().cloned().unwrap_or(Value::Int(10)));
        }

        // kotlin.ULong stores its payload as the J. Either direction is
        // identity; equality compares the wrapped longs.
        if cdot.ends_with("kotlin.ULong") {
            match (name.as_str(), args.len()) {
                ("equals-impl0", _) => {
                    let a = args.first().map(|v| v.as_long()).unwrap_or(0);
                    let b = args.get(1).map(|v| v.as_long()).unwrap_or(0);
                    return Ok(Value::Int(i32::from(a == b)));
                }
                ("constructor-impl", _) => {
                    return Ok(args.first().cloned().unwrap_or(Value::Long(0)));
                }
                _ => {}
            }
        }
        if cdot.ends_with("java.lang.Long") && name == "hashCode" {
            let l = args.first().map(|v| v.as_long()).unwrap_or(0);
            return Ok(Value::Int(((l ^ (l >> 32)) & 0xFFFF_FFFF) as i32));
        }

        // Enum bookkeeping. <init>(String, ordinal) is the super-constructor
        // call every generated enum makes; remembering ordinal here is the
        // only moment the value is observable.
        if class == "java/lang/Enum" && name == "<init>" {
            // Instance args are [this, name, ordinal]; reading the ordinal
            // from args[1] stored the name reference's heap id as the ordinal.
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            if self.obj(recv).is_some() {
                let ord = args.get(2).map(|v| v.as_int()).unwrap_or(0);
                let name_ref = args.get(1).cloned().unwrap_or(Value::Ref(0));
                let heap_idx = recv as usize;
                self.heap[heap_idx].value = Some(Value::Int(ord));
                self.heap[heap_idx].elems = Some(vec![name_ref, Value::Int(ord)]);
            }
            return Ok(Value::Void);
        }
        // Enums are usually called through the subclass ref
        // (E$Color.ordinal()), so gate on the receiver being an Enum
        // instance rather than on the method-ref class.
        if name == "ordinal"
            && (class == "java/lang/Enum"
                || self.is_instance_named(
                    args.first().map(|v| v.as_ref()).unwrap_or(0),
                    "Ljava/lang/Enum;",
                ))
        {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let ord = self
                .obj(recv)
                .and_then(|o| {
                    o.value
                        .clone()
                        .or_else(|| o.elems.as_ref().and_then(|e| e.get(1).cloned()))
                })
                .map(|v| v.as_int())
                .unwrap_or_else(|| {
                    self.note_missing("java.lang.Enum", "ordinal-during-clinit()I");
                    0
                })
                ;
            return Ok(Value::Int(ord));
        }
        if (name == "name" || name == "toString")
            && (class == "java/lang/Enum"
                || self.is_instance_named(
                    args.first().map(|v| v.as_ref()).unwrap_or(0),
                    "Ljava/lang/Enum;",
                ))
        {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let n = self
                .obj(recv)
                .and_then(|o| o.elems.as_ref().and_then(|e| e.first().cloned()))
                .unwrap_or(Value::Ref(0));
            return Ok(n);
        }
        if (cdot == "java.lang.ref.Reference"
            || cdot == "java.lang.ref.WeakReference"
            || cdot == "java.lang.ref.SoftReference"
            || cdot == "java.lang.ref.PhantomReference")
            && (name == "get" || name == "clear")
        {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            if name == "clear" {
                if let Some(o) = self.heap.get_mut(recv as usize) {
                    o.fields.insert("ref:referent".into(), Value::Ref(0));
                }
                return Ok(Value::Void);
            }
            let v = self
                .heap
                .get(recv as usize)
                .and_then(|o| o.fields.get("ref:referent"))
                .cloned()
                .unwrap_or(Value::Ref(0));
            return Ok(v);
        }
        if cdot.ends_with("jvm.internal.Reflection") && name == "getOrCreateKotlinClass" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let represented = self.obj(recv).and_then(|o| o.represents);
            let idx = self.new_holder("Lkotlin/reflect/KClass;");
            if let Some(t) = represented {
                self.heap[idx as usize].represents = Some(t);
            }
            return Ok(Value::Ref(idx));
        }

        // ---- frontier reached after cross-DEX resolution -------------------
        if cdot == "android.content.res.Resources" && name == "getConfiguration" {
            return Ok(self.service("Landroid/content/res/Configuration;"));
        }
        if cdot == "android.app.Activity" && name == "getWindow" {
            return Ok(self.service("Landroid/view/Window;"));
        }
        if cdot == "android.app.Activity" && name == "getLastNonConfigurationInstance" {
            return Ok(Value::Ref(0));
        }
        if cdot == "android.content.Intent" && name == "getExtras" {
            return Ok(Value::Ref(0));
        }
        if cdot == "android.content.IntentFilter" && name == "addAction" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let act = args.get(1).cloned().unwrap_or(Value::Ref(0));
            if let Some(o) = self.heap.get_mut(recv as usize) {
                o.elems.get_or_insert_with(Vec::new).push(act);
            }
            return Ok(Value::Void);
        }
        if cdot == "android.content.IntentFilter" && name == "countActions" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let n = self
                .obj(recv)
                .and_then(|o| o.elems.as_ref().map(|e| e.len()))
                .unwrap_or(0);
            return Ok(Value::Int(n as i32));
        }
        if cdot == "java.lang.String" && name == "split" {
            let text = self
                .string_text(args.first().unwrap_or(&Value::Void))
                .unwrap_or("")
                .to_string();
            let pat = args
                .get(1)
                .and_then(|v| self.string_text(v))
                .unwrap_or("")
                .to_string();
            let limit = args.get(2).map(|v| v.as_int()).unwrap_or(0);
            let mut parts: Vec<String> = if pat.is_empty() {
                text.chars().map(|c| c.to_string()).collect()
            } else if limit > 0 {
                text.splitn(limit as usize, &pat).map(|s| s.to_string()).collect()
            } else {
                text.split(&pat).map(|s| s.to_string()).collect()
            };
            if limit == 0 {
                while parts.last().map(|s| s.is_empty()).unwrap_or(false) {
                    parts.pop();
                }
            }
            let arr = self.new_array(self.type_index_for("Ljava/lang/String;"), parts.len());
            let refs: Vec<Value> = parts.iter().map(|p| Value::Ref(self.new_string(p))).collect();
            if let Some(o) = self.heap.get_mut(arr as usize) {
                o.elems = Some(refs);
            }
            return Ok(Value::Ref(arr));
        }
        if cdot == "java.lang.Character" && (name == "isWhitespace" || name == "isSpaceChar") {
            let c = char::from_u32(args.first().map(|v| v.as_int()).unwrap_or(0) as u32)
                .unwrap_or('\0');
            return Ok(Value::Int(i32::from(c.is_whitespace())));
        }
        if cdot == "java.lang.Object" && name == "equals" {
            let eq = args.first() == args.get(1);
            return Ok(Value::Int(i32::from(eq)));
        }
        if cdot == "java.util.Arrays" && name == "fill" {
            let arr = args.first().map(|v| v.as_ref()).unwrap_or(0);
            // (array, val) | (array, from, to, val); long val is one Value here.
            let (from, to, val) = if args.len() >= 4 {
                (
                    args[1].as_int().max(0) as usize,
                    args[2].as_int().max(0) as usize,
                    args[3].clone(),
                )
            } else {
                (0, usize::MAX, args.get(1).cloned().unwrap_or(Value::Int(0)))
            };
            if let Some(o) = self.heap.get_mut(arr as usize) {
                if let Some(e) = o.elems.as_mut() {
                    let end = to.min(e.len());
                    for slot in e.iter_mut().skip(from.min(end)).take(end.saturating_sub(from)) {
                        *slot = val.clone();
                    }
                }
            }
            return Ok(Value::Void);
        }
        if name == "toArray" && args.len() >= 2 {
            // Collection.toArray(Object[]): copy into the caller's array.
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let dst = args[1].as_ref();
            let items = self
                .obj(recv)
                .and_then(|o| o.elems.clone())
                .unwrap_or_default();
            if self.obj(dst).is_some() {
                if let Some(e) = self.heap.get_mut(dst as usize).and_then(|o| o.elems.as_mut()) {
                    for (slot, v) in e.iter_mut().zip(items.iter()) {
                        *slot = v.clone();
                    }
                }
            }
            return Ok(args[1].clone());
        }
        if cdot == "java.lang.Class" && name == "getClassLoader" {
            return Ok(self.service("Ljava/lang/ClassLoader;"));
        }
        if cdot == "java.util.ServiceLoader" && name == "load" {
            let idx = self.new_holder("Ljava/util/ServiceLoader;");
            self.heap[idx as usize].elems = Some(Vec::new());
            return Ok(Value::Ref(idx));
        }
        if cdot == "java.lang.ClassLoader" && name == "getSystemResources" {
            let idx = self.new_holder("Ljava/util/Vector;");
            self.heap[idx as usize].elems = Some(Vec::new());
            return Ok(Value::Ref(idx));
        }
        if cdot == "java.util.Enumeration" && name == "hasMoreElements" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let has = self
                .obj(recv)
                .and_then(|o| o.elems.as_ref().map(|e| !e.is_empty()))
                .unwrap_or(false);
            return Ok(Value::Int(i32::from(has)));
        }
        if cdot == "java.lang.System" && name == "getSecurityManager" {
            return Ok(Value::Ref(0));
        }
        if cdot == "java.lang.System" && name == "getProperty" {
            let key = args
                .first()
                .and_then(|v| self.string_text(v))
                .unwrap_or("");
            let val: Option<&str> = match key {
                "os.name" => Some("Linux"),
                "os.arch" => Some("x86_64"),
                "os.version" => Some("6.0"),
                "line.separator" => Some("\n"),
                "file.separator" => Some("/"),
                "path.separator" => Some(":"),
                "java.version" => Some("21"),
                "user.dir" => Some("/home"),
                _ => None,
            };
            return Ok(match val {
                Some(v) => Value::Ref(self.new_string(v)),
                None => Value::Ref(0),
            });
        }
        if cdot.ends_with("LinkedBlockingQueue") && name == "drainTo" {
            return Ok(Value::Int(0));
        }
        if cdot.ends_with("slf4j.ILoggerFactory") && name == "getLogger" {
            return Ok(self.service("Lorg/slf4j/Logger;"));
        }
        if cdot.ends_with("slf4j.spi.SLF4JServiceProvider") && name == "getLoggerFactory" {
            return Ok(self.service("Lorg/slf4j/ILoggerFactory;"));
        }
        if cdot.contains("flow.FlowKt") && (name == "callbackFlow" || name == "flowOn") {
            if name == "flowOn" {
                return Ok(args.first().cloned().unwrap_or(Value::Ref(0)));
            }
            let idx = self.new_holder("Lkotlinx/coroutines/flow/Flow;");
            self.heap[idx as usize].elems = Some(vec![args
                .first()
                .cloned()
                .unwrap_or(Value::Ref(0))]);
            return Ok(Value::Ref(idx));
        }

        if cdot.ends_with("colorspace.ColorSpace") && name == "getMinValue" {
            return Ok(Value::Float(0.0));
        }
        if cdot.ends_with("colorspace.ColorSpace") && name == "getMaxValue" {
            return Ok(Value::Float(1.0));
        }
        if cdot.ends_with("unit.Density") && name == "getDensity" {
            return Ok(Value::Float(1.0));
        }
        if cdot.ends_with("ui.Modifier") && name == "all" {
            return Ok(Value::Int(1));
        }
        if cdot == "java.util.Collections" && name == "singletonMap" {
            let idx = self.new_holder("Ljava/util/HashMap;");
            self.heap[idx as usize].elems = Some(vec![
                args.first().cloned().unwrap_or(Value::Ref(0)),
                args.get(1).cloned().unwrap_or(Value::Ref(0)),
            ]);
            return Ok(Value::Ref(idx));
        }
        if cdot == "java.util.Collections" && name == "singletonList" {
            let idx = self.new_holder("Ljava/util/ArrayList;");
            self.heap[idx as usize].elems =
                Some(vec![args.first().cloned().unwrap_or(Value::Ref(0))]);
            return Ok(Value::Ref(idx));
        }
        if cdot == "java.util.Collections" && name == "singleton" {
            let idx = self.new_holder("Ljava/util/HashSet;");
            self.heap[idx as usize].elems =
                Some(vec![args.first().cloned().unwrap_or(Value::Ref(0))]);
            return Ok(Value::Ref(idx));
        }
        if cdot == "java.util.Collections" && name == "emptySet" {
            let idx = self.new_holder("Ljava/util/HashSet;");
            self.heap[idx as usize].elems = Some(Vec::new());
            return Ok(Value::Ref(idx));
        }
        if cdot == "java.util.Arrays" && name == "asList" {
            let src = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let items = self.obj(src).and_then(|o| o.elems.clone()).unwrap_or_default();
            let idx = self.new_holder("Ljava/util/ArrayList;");
            self.heap[idx as usize].elems = Some(items);
            return Ok(Value::Ref(idx));
        }
        if cdot == "android.graphics.Color" && name == "argb" {
            let a = args.first().map(|v| v.as_int()).unwrap_or(0);
            let r = args.get(1).map(|v| v.as_int()).unwrap_or(0);
            let g = args.get(2).map(|v| v.as_int()).unwrap_or(0);
            let b = args.get(3).map(|v| v.as_int()).unwrap_or(0);
            return Ok(Value::Int((a << 24) | (r << 16) | (g << 8) | b));
        }
        if name == "clone" && (cdot == "java.lang.Object" || cdot.starts_with('[')) {
            // Array clone() is referenced through the array type
            // ([Ljava/lang/Object;.clone), not java.lang.Object — missing
            // that made every Enum.values() return null. Shallow-copy.
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let Some(src) = self.obj(recv).cloned() else {
                return Ok(Value::Ref(0));
            };
            let saved = self.cur;
            self.cur = src.dex;
            let copy = self.alloc(src.class_idx);
            self.cur = saved;
            if let Some(o) = self.heap.get_mut(copy as usize) {
                o.fields = src.fields.clone();
                o.string = src.string.clone();
                o.elems = src.elems.clone();
                o.represents = src.represents;
                o.value = src.value.clone();
            }
            if let Some(j) = self.json_values.get(&recv).cloned() {
                self.json_values.insert(copy, j);
            }
            return Ok(Value::Ref(copy));
        }
        if cdot == "java.lang.Class" && name == "newInstance" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let (dex, t) = self
                .obj(recv)
                .map(|o| (o.dex, o.represents.unwrap_or(o.class_idx)))
                .unwrap_or((self.cur, NO_INDEX));
            if t == NO_INDEX {
                return Ok(Value::Ref(0));
            }
            let saved = self.cur;
            self.cur = dex;
            let idx = self.alloc(t);
            if let Some((d, enc, m)) = self.lookup(dex, t, "<init>", None) {
                if enc.code_off != 0 {
                    let _ = self.exec_resolved(d, enc, m, vec![Value::Ref(idx)], 1);
                }
            }
            self.cur = saved;
            return Ok(Value::Ref(idx));
        }
        if cdot == "java.lang.Class"
            && matches!(name.as_str(), "isInterface" | "isLocalClass" | "isAnonymousClass")
        {
            return Ok(Value::Int(0));
        }
        if cdot == "java.lang.Class" && name == "isArray" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let is_arr = self.obj(recv).map(|o| {
                o.represents
                    .map(|t| {
                        self.dexes
                            .get(o.dex)
                            .map(|d| d.type_name(t).starts_with('['))
                            .unwrap_or(false)
                    })
                    .unwrap_or(false)
            });
            return Ok(Value::Int(i32::from(is_arr.unwrap_or(false))));
        }
        if cdot == "java.lang.ClassLoader" && name == "getResources" {
            let idx = self.new_holder("Ljava/util/Vector;");
            self.heap[idx as usize].elems = Some(Vec::new());
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("SaveableStateRegistry") && name == "consumeRestored" {
            return Ok(Value::Ref(0));
        }
        if cdot == "android.os.Looper" && name == "getMainLooper" {
            return Ok(self.service("Landroid/os/Looper;"));
        }
        if cdot == "android.os.Looper" && name == "getThread" {
            // The main looper's thread IS the current thread in this
            // runtime (one thread, ever). Handing back a different
            // singleton here made LifecycleRegistry's main-thread check
            // fail on every call ("must be called on the main thread").
            return Ok(Value::Ref(self.main_thread()));
        }
        if cdot == "android.os.Looper" && name == "myLooper" {
            return Ok(self.service("Landroid/os/Looper;"));
        }
        if cdot == "java.util.Locale" && name == "forLanguageTag" {
            let tag = args
                .first()
                .and_then(|v| self.string_text(v))
                .unwrap_or("en")
                .to_string();
            let idx = self.new_holder("Ljava/util/Locale;");
            self.heap[idx as usize].string = Some(tag);
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("content.Context") && name == "registerReceiver" {
            return Ok(Value::Ref(0));
        }
        if cdot == "kotlin.jvm.functions.Function2" && name == "invoke" {
            // Receiver is a lambda object args[0]; run its own invoke(a, b).
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            if let Some(o) = self.obj(recv).map(|o| (o.dex, o.class_idx)) {
                for sig in [
                    "(Ljava/lang/Object;Ljava/lang/Object;)Ljava/lang/Object;",
                    "(Ljava/lang/Object;Ljava/lang/Object;)V",
                ] {
                    if let Some((d, enc, m)) = self.lookup(o.0, o.1, "invoke", Some(sig)) {
                        let mut call: Vec<Value> = vec![Value::Ref(recv)];
                        call.extend(args.iter().skip(1).cloned());
                        return Ok(self.exec_resolved(d, enc, m, call, 1).unwrap_or(Value::Ref(0)));
                    }
                }
            }
            return Ok(Value::Ref(0));
        }

        if cdot == "java.lang.ClassLoader" && name == "loadClass" {
            let name_arg = args.last().and_then(|v| self.string_text(v)).unwrap_or("").to_string();
            let desc = if name_arg.starts_with('[') {
                name_arg.clone()
            } else {
                format!("L{};", name_arg.replace('.', "/"))
            };
            let (dex, t) = self
                .resolve_class_any(&desc)
                .unwrap_or_else(|| (self.cur, self.type_index_for(&desc)));
            let saved = self.cur;
            self.cur = dex;
            let r = self.new_class_object(t);
            self.cur = saved;
            return Ok(Value::Ref(r));
        }
        // java.lang.reflect.Field / Class.forName — the reflective
        // field-access path DI frameworks, serializers and mod menus use.
        // A Field holder carries its declaring class descriptor, name and
        // type descriptor; get/set translate to the same `class:name`
        // slots iput/iget use, so reflective and direct access agree.
        if cdot == "java.lang.Class" && name == "forName" {
            let n = args
                .first()
                .and_then(|v| self.string_text(v))
                .unwrap_or("")
                .to_string();
            let desc = if n.starts_with('[') {
                n.clone()
            } else if n.is_empty() {
                "Ljava/lang/Object;".to_string()
            } else {
                format!("L{};", n.replace('.', "/"))
            };
            let (dex, t) = self
                .resolve_class_any(&desc)
                .unwrap_or_else(|| (self.cur, self.type_index_for(&desc)));
            let saved = self.cur;
            self.cur = dex;
            let r = self.new_class_object(t);
            self.cur = saved;
            return Ok(Value::Ref(r));
        }
        if cdot == "java.lang.Class"
            && (name == "getDeclaredField" || name == "getField")
        {
            let owner_ref = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let (odex, otype) = self
                .obj(owner_ref)
                .and_then(|o| o.represents.map(|t| (o.dex, t)))
                .unwrap_or((self.cur, NO_INDEX));
            let fname = args
                .get(1)
                .and_then(|v| self.string_text(v))
                .unwrap_or("")
                .to_string();
            let mut found: Option<(String, String)> = None;
            let mut cur_type = otype;
            let mut cur_dex = odex;
            for _ in 0..64 {
                if cur_type == NO_INDEX {
                    break;
                }
                let dex = &self.dexes[cur_dex];
                let owner_desc = dex.type_name(cur_type).to_string();
                if let Some(f) = dex.fields.iter().find(|f| {
                    f.class as TypeIdx == cur_type && dex.string(f.name) == fname
                }) {
                    found = Some((
                        owner_desc,
                        dex.type_name(f.typ as TypeIdx).to_string(),
                    ));
                    break;
                }
                if name == "getDeclaredField" {
                    break;
                }
                match dex.class_def(cur_type) {
                    Some(cd) if cd.superclass_idx != NO_INDEX => {
                        let sup = dex.type_name(cd.superclass_idx).to_string();
                        if dex.class_def(cd.superclass_idx).is_some() {
                            cur_type = cd.superclass_idx;
                        } else {
                            match self.resolve_class_any(&sup) {
                                Some((d, t)) => {
                                    cur_dex = d;
                                    cur_type = t;
                                }
                                None => break,
                            }
                        }
                    }
                    _ => break,
                }
            }
            let Some((owner_desc, type_desc)) = found else {
                return Err(self.throw_java("Ljava/lang/NoSuchFieldException;", &fname));
            };
            let h = self.new_holder("Ljava/lang/reflect/Field;");
            let ns = self.new_string(&fname);
            let os = self.new_string(&owner_desc);
            let ts = self.new_string(&type_desc);
            if let Some(o) = self.heap.get_mut(h as usize) {
                o.fields.insert("reflect:name".into(), Value::Ref(ns));
                o.fields.insert("reflect:ownerDesc".into(), Value::Ref(os));
                o.fields.insert("reflect:typeDesc".into(), Value::Ref(ts));
                o.fields.insert("reflect:owner".into(), Value::Ref(owner_ref));
            }
            return Ok(Value::Ref(h));
        }
        if cdot == "java.lang.Class"
            && (name == "getDeclaredFields" || name == "getFields")
        {
            let owner_ref = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let (odex, otype) = self
                .obj(owner_ref)
                .and_then(|o| o.represents.map(|t| (o.dex, t)))
                .unwrap_or((self.cur, NO_INDEX));
            let mut holders: Vec<Value> = Vec::new();
            let mut cur_type = otype;
            let mut cur_dex = odex;
            for _ in 0..64 {
                if cur_type == NO_INDEX {
                    break;
                }
                let dex = &self.dexes[cur_dex];
                let owner_desc = dex.type_name(cur_type).to_string();
                let mine: Vec<(String, String)> = dex
                    .fields
                    .iter()
                    .filter(|f| f.class as TypeIdx == cur_type)
                    .map(|f| {
                        (
                            dex.string(f.name).to_string(),
                            dex.type_name(f.typ as TypeIdx).to_string(),
                        )
                    })
                    .collect();
                // Resolve the superclass hop before allocating holders
                // (the dex borrow must end before &mut self calls).
                let super_target: Option<(usize, TypeIdx)> =
                    match dex.class_def(cur_type) {
                        Some(cd) if cd.superclass_idx != NO_INDEX => {
                            if dex.class_def(cd.superclass_idx).is_some() {
                                Some((cur_dex, cd.superclass_idx))
                            } else {
                                let sup =
                                    dex.type_name(cd.superclass_idx).to_string();
                                self.resolve_class_any(&sup)
                            }
                        }
                        _ => None,
                    };
                for (fname, type_desc) in mine {
                    let h = self.new_holder("Ljava/lang/reflect/Field;");
                    let ns = self.new_string(&fname);
                    let os = self.new_string(&owner_desc);
                    let ts = self.new_string(&type_desc);
                    if let Some(o) = self.heap.get_mut(h as usize) {
                        o.fields.insert("reflect:name".into(), Value::Ref(ns));
                        o.fields.insert("reflect:ownerDesc".into(), Value::Ref(os));
                        o.fields.insert("reflect:typeDesc".into(), Value::Ref(ts));
                        o.fields.insert("reflect:owner".into(), Value::Ref(owner_ref));
                    }
                    holders.push(Value::Ref(h));
                }
                if name == "getDeclaredFields" {
                    break;
                }
                match super_target {
                    Some((d, t)) => {
                        cur_dex = d;
                        cur_type = t;
                    }
                    None => break,
                }
            }
            let t = self.type_index_for("Ljava/lang/reflect/Field;");
            let a = self.new_array(t, holders.len());
            self.heap[a as usize].elems = Some(holders);
            return Ok(Value::Ref(a));
        }
        if cdot == "java.lang.reflect.Field" {
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let get_str = |rt: &Runtime, r: u32, key: &str| -> String {
                rt.heap
                    .get(r as usize)
                    .and_then(|o| o.fields.get(key))
                    .and_then(|v| rt.string_text(v))
                    .unwrap_or("")
                    .to_string()
            };
            let fname = get_str(self, recv, "reflect:name");
            let owner_desc = get_str(self, recv, "reflect:ownerDesc");
            let type_desc = get_str(self, recv, "reflect:typeDesc");
            let field_key = format!("{owner_desc}:{fname}");
            match name.as_str() {
                "getName" => {
                    let s = self.new_string(&fname);
                    return Ok(Value::Ref(s));
                }
                "getType" => {
                    let (dex, t) = self
                        .resolve_class_any(&type_desc)
                        .unwrap_or_else(|| (self.cur, self.type_index_for(&type_desc)));
                    let saved = self.cur;
                    self.cur = dex;
                    let c = self.new_class_object(t);
                    self.cur = saved;
                    return Ok(Value::Ref(c));
                }
                "get" => {
                    let target = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                    if target == 0 {
                        if let Some(v) = self.statics.get(&field_key).cloned() {
                            return Ok(v);
                        }
                    } else if let Some(o) = self.obj(target) {
                        if let Some(v) = o.fields.get(&field_key).cloned() {
                            return Ok(v);
                        }
                    }
                    return Ok(match type_desc.chars().next() {
                        Some('Z') | Some('B') | Some('C') | Some('S') | Some('I') => {
                            Value::Int(0)
                        }
                        Some('J') => Value::Long(0),
                        Some('F') => Value::Float(0.0),
                        Some('D') => Value::Double(0.0),
                        _ => Value::Ref(0),
                    });
                }
                "set" => {
                    let target = args.get(1).map(|v| v.as_ref()).unwrap_or(0);
                    let val = args.get(2).cloned().unwrap_or(Value::Ref(0));
                    if target == 0 {
                        self.statics.insert(field_key, val);
                    } else if let Some(o) = self.heap.get_mut(target as usize) {
                        o.fields.insert(field_key, val);
                    }
                    return Ok(Value::Void);
                }
                "getModifiers" => return Ok(Value::Int(0)),
                _ => {}
            }
        }
        if cdot == "java.lang.Class" && name == "getDeclaredMethod" {
            let idx = self.new_holder("Ljava/lang/reflect/Method;");
            self.heap[idx as usize].elems = Some(vec![
                args.get(1).cloned().unwrap_or(Value::Ref(0)),
                args.get(2).cloned().unwrap_or(Value::Ref(0)),
            ]);
            return Ok(Value::Ref(idx));
        }
        if cdot.ends_with("reflect.Method") && name == "getModifiers" {
            return Ok(Value::Int(1));
        }
        if cdot.ends_with("reflect.Method") && name == "getReturnType" {
            let t = self.type_index_for("Ljava/lang/Object;");
            return Ok(Value::Ref(self.new_class_object(t)));
        }
        if cdot == "java.lang.reflect.Modifier" && name.starts_with("is") {
            let flags = args.first().map(|v| v.as_int()).unwrap_or(0);
            let bit = match name.as_str() {
                "isPublic" => 0x0001,
                "isPrivate" => 0x0002,
                "isProtected" => 0x0004,
                "isStatic" => 0x0008,
                "isFinal" => 0x0010,
                "isSynchronized" => 0x0020,
                "isVolatile" => 0x0040,
                "isTransient" => 0x0080,
                "isNative" => 0x0100,
                "isInterface" => 0x0200,
                "isAbstract" => 0x0400,
                "isStrict" => 0x0800,
                _ => 0,
            };
            return Ok(Value::Int(i32::from(flags & bit != 0)));
        }
        if cdot == "android.util.Log" && name.len() == 1 {
            let msg = args
                .get(1)
                .and_then(|v| self.string_text(v))
                .unwrap_or("");
            return Ok(Value::Int(msg.len() as i32));
        }

        if cdot.ends_with("flow.Flow") && name == "collect" {
            // A flow with a modelled value (StateFlow cell) emits it once;
            // any other flow emits null and then suspends forever, which is
            // what an upstream that never produces looks like to the caller:
            // the COROUTINE_SUSPENDED sentinel, not a completed Unit.
            let recv = args.first().map(|v| v.as_ref()).unwrap_or(0);
            let collector = args.get(1).cloned().unwrap_or(Value::Ref(0));
            let cont = args.get(2).cloned().unwrap_or(Value::Ref(0));
            let mut value = self.cell_value(recv);
            if value.as_ref() == self.stateflow_null() {
                value = Value::Ref(0);
            }
            if collector.as_ref() != 0 {
                if let Some(o) = self.obj(collector.as_ref()).map(|o| (o.dex, o.class_idx)) {
                    if let Some((d, enc, m)) = self.lookup(
                        o.0,
                        o.1,
                        "emit",
                        Some("(Ljava/lang/Object;Lkotlin/coroutines/Continuation;)Ljava/lang/Object;"),
                    ) {
                        let _ = self.exec_resolved(
                            d,
                            enc,
                            m,
                            vec![collector.clone(), value, cont],
                            1,
                        );
                    }
                }
            }
            return Ok(Value::Ref(self.suspended));
        }

        if cdot.ends_with("preference.Preferences") && name == "get" {
            return Ok(Value::Ref(0));
        }

        // Nothing matched: this is Android framework surface we don't model.
        let sig = self.sig_in(&self.d().methods[mid as usize]);
        self.note_missing(&class.replace('/', "."), &sig);

        // Unknown native: return a type-appropriate zero rather than crash.
        if ret.starts_with('V') {
            Ok(Value::Void)
        } else if ret == "Z" || ret == "I" || ret == "S" || ret == "B" || ret == "C" {
            Ok(Value::Int(0))
        } else if ret == "J" {
            Ok(Value::Long(0))
        } else if ret == "F" {
            Ok(Value::Float(0.0))
        } else if ret == "D" {
            Ok(Value::Double(0.0))
        } else {
            Ok(Value::Ref(0))
        }
    }
}