use std::borrow::Cow;
use std::collections::HashMap;
use std::convert::Infallible;
use std::net::IpAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use http::header::{AUTHORIZATION, CONTENT_LENGTH, CONTENT_TYPE, HOST, SERVER};
use http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body as _, Frame, Incoming};
use hyper::service::service_fn;
use hyper::{Request as HyperRequest, Response as HyperResponse};
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto;
use pyaio_faq as pyaio;
use pyo3::exceptions::{PyRuntimeError, PyStopAsyncIteration, PyStopIteration, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyByteArray, PyBytes, PyDict, PyList, PySet, PyString, PyTuple};
use pyo3::IntoPyObjectExt;
use tokio::net::TcpListener;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, oneshot, Notify, Semaphore};

use crate::jwt::{Claims, JwtPolicy};
use crate::request::Request;
use crate::response::Response;
use crate::spec::{ParamKind, ParamSpec, RouteSpec, TypeKind};
use crate::util::json_bytes;

const NOT_FOUND_BODY: &[u8] = b"{\"detail\":\"Not Found\"}";
const METHOD_NOT_ALLOWED_BODY: &[u8] = b"{\"detail\":\"Method Not Allowed\"}";
const UNAUTHORIZED_BODY: &[u8] = b"{\"detail\":\"Unauthorized\"}";
const INTERNAL_ERROR_BODY: &[u8] = b"{\"detail\":\"Internal Server Error\"}";
const PAYLOAD_TOO_LARGE_BODY: &[u8] = b"{\"detail\":\"Request body too large\"}";
const BAD_REQUEST_BODY: &[u8] = b"{\"detail\":\"Bad Request\"}";
const SERVICE_UNAVAILABLE_BODY: &[u8] = b"{\"detail\":\"Service Unavailable\"}";
const GATEWAY_TIMEOUT_BODY: &[u8] = b"{\"detail\":\"Gateway Timeout\"}";

// ---------------------------------------------------------------------------
// Python asyncio bridge
// ---------------------------------------------------------------------------

/// A dedicated Python event loop thread used to drive `async def` handlers.
struct PyLoop {
    bridge: OnceLock<Arc<pyaio::Bridge>>,
    task_result_preserves_cancellation: bool,
    loop_obj: Py<PyAny>,
    schedule: Py<PyAny>,
    ensure_future: Py<PyAny>,
    pending_requests: Py<PySet>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl PyLoop {
    fn start(py: Python<'_>, factory: Option<&Bound<'_, PyAny>>) -> PyResult<Arc<Self>> {
        let asyncio = py.import("asyncio")?;
        let loop_obj = match factory {
            Some(factory) => factory.call0()?,
            None => asyncio.call_method0("new_event_loop")?,
        };
        let schedule = loop_obj.getattr("call_soon_threadsafe")?.unbind();
        let ensure_future = asyncio.getattr("ensure_future")?.unbind();
        let pending_requests = PySet::empty(py)?.unbind();
        let loop_for_thread = loop_obj.clone().unbind();

        let handle = std::thread::Builder::new()
            .name("alphaapi-asyncio".to_string())
            .spawn(move || {
                Python::attach(|py| {
                    let bound = loop_for_thread.bind(py);
                    if let Ok(asyncio) = py.import("asyncio") {
                        let _ = asyncio.call_method1("set_event_loop", (bound,));
                    }
                    if let Err(error) = bound.call_method0("run_forever") {
                        error.print(py);
                    }
                    let _ = bound.call_method0("close");
                });
            })?;

        Ok(Arc::new(Self {
            bridge: OnceLock::new(),
            // Before Python 3.11, Task.result() can replace a view's
            // CancelledError with an empty one. Use the wrapper's direct
            // completion path on those interpreters to preserve the error.
            task_result_preserves_cancellation: py.version_info() >= (3, 11),
            loop_obj: loop_obj.unbind(),
            schedule,
            ensure_future,
            pending_requests,
            thread: Mutex::new(Some(handle)),
        }))
    }

    fn future<'py>(
        &self,
        awaitable: Bound<'py, PyAny>,
        cancel_on_drop: bool,
    ) -> PyResult<pyaio::CallFuture<Py<PyAny>>> {
        let py = awaitable.py();
        let context = py
            .import("contextvars")?
            .call_method0("copy_context")?
            .unbind();
        let ensure_future = self.ensure_future.clone_ref(py);
        let awaitable = awaitable.unbind();
        let future = self.bridge()?.call(
            move |py| {
                // Keep asyncio's awaitable handling and the loop's task factory.
                context.bind(py).call_method1(
                    pyo3::intern!(py, "run"),
                    (ensure_future.bind(py), awaitable.bind(py)),
                )
            },
            |value| Ok(value.unbind()),
        );
        Ok(if cancel_on_drop {
            future
        } else {
            future.detached()
        })
    }

    fn bridge(&self) -> PyResult<&Arc<pyaio::Bridge>> {
        if let Some(bridge) = self.bridge.get() {
            return Ok(bridge);
        }
        Python::attach(|py| {
            let bridge = pyaio::init(py, self.loop_obj.bind(py), Handle::current())?;
            Ok(self.bridge.get_or_init(|| bridge))
        })
    }

    fn dispatch_response(
        self: &Arc<Self>,
        py: Python<'_>,
        route: &RouteDef,
        request: &RequestData,
    ) -> Result<oneshot::Receiver<PyResult<BuiltResponse>>, CallError> {
        let (send, receive) = oneshot::channel();
        let completion = Bound::new(
            py,
            AsyncResponse {
                send: Some(send),
                status: route.spec.status_code,
                event_loop: Arc::downgrade(self),
                runtime: Handle::current(),
            },
        )?;
        let inline = route.spec.completes_async_response;
        let start = completion.getattr(pyo3::intern!(py, "start"))?;
        let argument = inline.then(|| completion.clone().into_any().unbind());
        let awaitable = call_handler(py, route, request, argument)?;
        self.schedule.bind(py).call1((start, awaitable))?;
        Ok(receive)
    }

    fn stop(&self) {
        Python::attach(|py| {
            let bound = self.loop_obj.bind(py);
            if let Ok(stop) = bound.getattr("stop") {
                let _ = bound.call_method1("call_soon_threadsafe", (stop,));
            }
        });
    }

    fn join(&self) {
        if let Some(handle) = self.thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

#[pyclass]
struct AsyncResponse {
    send: Option<oneshot::Sender<PyResult<BuiltResponse>>>,
    status: u16,
    event_loop: Weak<PyLoop>,
    runtime: Handle,
}

#[pymethods]
impl AsyncResponse {
    fn start(slf: &Bound<'_, Self>, awaitable: &Bound<'_, PyAny>) {
        let event_loop = slf.borrow().event_loop.upgrade();
        let Some(event_loop) = event_loop else {
            return;
        };
        let py = slf.py();
        let result = event_loop
            .ensure_future
            .bind(py)
            .call1((awaitable,))
            .and_then(|task| {
                // asyncio only keeps weak references to tasks. Keep the task
                // alive through awaits even if Tokio has stopped receiving.
                let pending = event_loop.pending_requests.bind(py);
                pending.add(&task)?;
                let registered = task.call_method1(pyo3::intern!(py, "add_done_callback"), (slf,));
                if registered.is_err() {
                    let _ = pending.discard(&task);
                }
                registered
            });
        if let Err(error) = result {
            if let Some(send) = slf.borrow_mut().send.take() {
                let _ = send.send(Err(error));
            }
        }
    }

    fn __call__(&mut self, task: &Bound<'_, PyAny>) {
        if let Some(event_loop) = self.event_loop.upgrade() {
            let _ = event_loop.pending_requests.bind(task.py()).discard(task);
        }
        // Application handlers already sent the response from the coroutine.
        // Retrieving the task result also handles cancellation before it ran.
        self.send_result(task.call_method0(pyo3::intern!(task.py(), "result")));
    }

    #[pyo3(signature = (value, error))]
    fn finish(&mut self, value: Bound<'_, PyAny>, error: Option<Bound<'_, PyAny>>) {
        let result = match error {
            Some(error) => Err(PyErr::from_value(error)),
            None => Ok(value),
        };
        self.send_result(result);
    }
}

impl AsyncResponse {
    fn send_result(&mut self, result: PyResult<Bound<'_, PyAny>>) {
        let Some(send) = self.send.take() else {
            return;
        };
        if !send.is_closed() {
            let response = result.map(|value| {
                let py = value.py();
                let event_loop = self.event_loop.upgrade();
                // Streaming responses can spawn a producer on the HTTP runtime.
                let _runtime = self.runtime.enter();
                serialize_result(py, value.unbind(), self.status, event_loop.as_ref())
            });
            let _ = send.send(response);
        }
    }
}

// ---------------------------------------------------------------------------
// Routes and shared server state
// ---------------------------------------------------------------------------

struct RouteDef {
    handler: Py<PyAny>,
    spec: RouteSpec,
    jwt: Option<JwtPolicy>,
}

type RouteMethods = HashMap<Method, usize>;

#[derive(Clone, Copy)]
enum AccessLogFormat {
    Text,
    Uvicorn,
    Json,
}

#[derive(Clone)]
struct ServerConfig {
    allowed_hosts: Vec<String>,
    trusted_proxies: Vec<String>,
    trust_proxy_headers: bool,
    debug: bool,
    access_log_format: AccessLogFormat,
    security_headers: bool,
    hsts_seconds: u64,
    hsts_include_subdomains: bool,
    referrer_policy: String,
    x_frame_options: String,
    request_timeout: Option<Duration>,
    max_concurrent_requests: Option<usize>,
    offload_sync_views: bool,
    http2_enabled: bool,
    http2_max_concurrent_streams: Option<u32>,
    http2_initial_window_size: Option<u32>,
    http2_keep_alive_interval: Option<Duration>,
    http2_keep_alive_timeout: Option<Duration>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            allowed_hosts: vec!["*".to_string()],
            trusted_proxies: Vec::new(),
            trust_proxy_headers: false,
            debug: false,
            access_log_format: AccessLogFormat::Text,
            security_headers: true,
            hsts_seconds: 0,
            hsts_include_subdomains: false,
            referrer_policy: "same-origin".to_string(),
            x_frame_options: "DENY".to_string(),
            request_timeout: None,
            max_concurrent_requests: None,
            offload_sync_views: false,
            http2_enabled: true,
            http2_max_concurrent_streams: None,
            http2_initial_window_size: None,
            http2_keep_alive_interval: None,
            http2_keep_alive_timeout: None,
        }
    }
}

fn config_bool(dict: &Bound<'_, PyDict>, key: &str, default: bool) -> PyResult<bool> {
    match dict.get_item(key)? {
        Some(value) if !value.is_none() => value.extract(),
        _ => Ok(default),
    }
}

fn config_int<T>(dict: &Bound<'_, PyDict>, key: &str) -> PyResult<Option<T>>
where
    T: for<'a, 'py> pyo3::FromPyObject<'a, 'py>,
{
    match dict.get_item(key)? {
        Some(value) if !value.is_none() => Ok(Some(value.extract().map_err(Into::into)?)),
        _ => Ok(None),
    }
}

fn config_string(dict: &Bound<'_, PyDict>, key: &str, default: &str) -> PyResult<String> {
    match dict.get_item(key)? {
        Some(value) if !value.is_none() => value.extract(),
        _ => Ok(default.to_string()),
    }
}

fn config_strings(
    dict: &Bound<'_, PyDict>,
    key: &str,
    default: Vec<String>,
) -> PyResult<Vec<String>> {
    match dict.get_item(key)? {
        Some(value) if !value.is_none() => value.extract(),
        _ => Ok(default),
    }
}

impl ServerConfig {
    fn from_py(dict: Option<&Bound<'_, PyDict>>) -> PyResult<Self> {
        let Some(dict) = dict else {
            return Ok(Self::default());
        };
        let timeout: Option<f64> = config_int(dict, "request_timeout")?;
        let keep_alive_interval: Option<f64> = config_int(dict, "http2_keep_alive_interval")?;
        let keep_alive_timeout: Option<f64> = config_int(dict, "http2_keep_alive_timeout")?;
        let access_log_format = match config_int::<String>(dict, "access_log_format")?.as_deref() {
            Some("text") => AccessLogFormat::Text,
            Some("uvicorn") => AccessLogFormat::Uvicorn,
            Some("json") => AccessLogFormat::Json,
            Some(_) => {
                return Err(pyo3::exceptions::PyValueError::new_err(
                    "ACCESS_LOG_FORMAT must be text, uvicorn or json",
                ));
            }
            None if config_bool(dict, "access_log_json", false)? => AccessLogFormat::Json,
            None => AccessLogFormat::Text,
        };

        Ok(Self {
            allowed_hosts: config_strings(dict, "allowed_hosts", vec!["*".to_string()])?,
            trusted_proxies: config_strings(dict, "trusted_proxies", Vec::new())?,
            trust_proxy_headers: config_bool(dict, "trust_proxy_headers", false)?,
            debug: config_bool(dict, "debug", false)?,
            access_log_format,
            security_headers: config_bool(dict, "security_headers", true)?,
            hsts_seconds: config_int::<u64>(dict, "hsts_seconds")?.unwrap_or(0),
            hsts_include_subdomains: config_bool(dict, "hsts_include_subdomains", false)?,
            referrer_policy: config_string(dict, "referrer_policy", "same-origin")?,
            x_frame_options: config_string(dict, "x_frame_options", "DENY")?,
            request_timeout: timeout
                .filter(|value| *value > 0.0)
                .map(Duration::from_secs_f64),
            max_concurrent_requests: config_int::<usize>(dict, "max_concurrent_requests")?,
            offload_sync_views: config_bool(dict, "offload_sync_views", false)?,
            http2_enabled: config_bool(dict, "http2_enabled", true)?,
            http2_max_concurrent_streams: config_int::<u32>(dict, "http2_max_concurrent_streams")?,
            http2_initial_window_size: config_int::<u32>(dict, "http2_initial_window_size")?,
            http2_keep_alive_interval: keep_alive_interval
                .filter(|value| *value > 0.0)
                .map(Duration::from_secs_f64),
            http2_keep_alive_timeout: keep_alive_timeout
                .filter(|value| *value > 0.0)
                .map(Duration::from_secs_f64),
        })
    }
}

struct ServerState {
    routes: Vec<RouteDef>,
    exact_paths: HashMap<String, RouteMethods>,
    pattern_paths: matchit::Router<RouteMethods>,
    exception_handlers: Vec<(Py<PyAny>, Py<PyAny>)>,
    http_exception_type: Option<Py<PyAny>>,
    max_body_size: usize,
    access_log: bool,
    event_loop: Option<Arc<PyLoop>>,
    config: ServerConfig,
    semaphore: Option<Semaphore>,
    security_headers: Vec<(HeaderName, HeaderValue)>,
}

#[pyclass(module = "alphaapi._core")]
pub struct AppCore {
    routes: Vec<RouteDef>,
    paths: HashMap<String, RouteMethods>,
    exception_handlers: Vec<(Py<PyAny>, Py<PyAny>)>,
    http_exception_type: Option<Py<PyAny>>,
    shutdown: Arc<Notify>,
    running: Arc<AtomicBool>,
    event_loop: Mutex<Option<Arc<PyLoop>>>,
}

#[pymethods]
impl AppCore {
    #[new]
    fn new() -> Self {
        Self {
            routes: Vec::new(),
            paths: HashMap::new(),
            exception_handlers: Vec::new(),
            http_exception_type: None,
            shutdown: Arc::new(Notify::new()),
            running: Arc::new(AtomicBool::new(false)),
            event_loop: Mutex::new(None),
        }
    }

    /// Register a handler for one HTTP method and path.
    #[pyo3(signature = (method, path, handler, spec, *, jwt = None))]
    fn add_route(
        &mut self,
        py: Python<'_>,
        method: &str,
        path: &str,
        handler: Py<PyAny>,
        spec: &Bound<'_, PyDict>,
        jwt: Option<PyRef<'_, JwtPolicy>>,
    ) -> PyResult<()> {
        let method = Method::from_bytes(method.to_ascii_uppercase().as_bytes())
            .map_err(|_| PyValueError::new_err(format!("invalid HTTP method: {method}")))?;
        if self
            .paths
            .get(path)
            .is_some_and(|methods| methods.contains_key(&method))
        {
            return Err(PyValueError::new_err(format!(
                "duplicate route: {method} {path}"
            )));
        }
        let spec = RouteSpec::from_py(py, spec)?;
        self.paths
            .entry(path.to_owned())
            .or_default()
            .insert(method, self.routes.len());
        self.routes.push(RouteDef {
            handler,
            spec,
            jwt: jwt.as_deref().cloned(),
        });
        Ok(())
    }

    fn add_exception_handler(&mut self, exc_type: Py<PyAny>, handler: Py<PyAny>) {
        self.exception_handlers.push((exc_type, handler));
    }

    fn set_http_exception_type(&mut self, exc_type: Py<PyAny>) {
        self.http_exception_type = Some(exc_type);
    }

    fn stop(&self) {
        self.shutdown.notify_one();
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    #[pyo3(signature = (factory = None))]
    fn start_event_loop(&self, py: Python<'_>, factory: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
        let mut slot = self.event_loop.lock().unwrap();
        if slot.is_none() {
            *slot = Some(PyLoop::start(py, factory)?);
        }
        Ok(())
    }

    fn stop_event_loop(&self, py: Python<'_>) {
        let event_loop = self.event_loop.lock().unwrap().take();
        if let Some(event_loop) = event_loop {
            event_loop.stop();
            // The loop thread needs the GIL to finish *after* ``stop`` is
            // scheduled, so releasing it while joining avoids a deadlock.
            py.detach(|| event_loop.join());
        }
    }

    fn run_on_event_loop(
        &self,
        py: Python<'_>,
        awaitable: &Bound<'_, PyAny>,
    ) -> PyResult<Py<PyAny>> {
        let event_loop = self
            .event_loop
            .lock()
            .unwrap()
            .clone()
            .ok_or_else(|| PyRuntimeError::new_err("event loop is not running"))?;
        let asyncio = py.import("asyncio")?;
        let future = asyncio.call_method1(
            "run_coroutine_threadsafe",
            (awaitable, event_loop.loop_obj.bind(py)),
        )?;
        Ok(future.call_method0("result")?.unbind())
    }

    #[pyo3(signature = (host = "127.0.0.1", port = 8000, workers = None, max_body_size = None, access_log = None, config = None))]
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        py: Python<'_>,
        host: &str,
        port: u16,
        workers: Option<usize>,
        max_body_size: Option<usize>,
        access_log: Option<bool>,
        config: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<()> {
        if self
            .running
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(PyRuntimeError::new_err("server is already running"));
        }

        let server_config = match ServerConfig::from_py(config) {
            Ok(config) => config,
            Err(error) => {
                self.running.store(false, Ordering::SeqCst);
                return Err(error);
            }
        };
        let result = self.run_inner(
            py,
            host,
            port,
            workers,
            max_body_size.unwrap_or(16 * 1024 * 1024),
            access_log.unwrap_or(false),
            server_config,
        );
        self.running.store(false, Ordering::SeqCst);
        result
    }
}

impl AppCore {
    #[allow(clippy::too_many_arguments)]
    fn run_inner(
        &self,
        py: Python<'_>,
        host: &str,
        port: u16,
        workers: Option<usize>,
        max_body_size: usize,
        access_log: bool,
        config: ServerConfig,
    ) -> PyResult<()> {
        let mut exact_paths = HashMap::new();
        let mut pattern_paths = matchit::Router::new();
        for (path, methods) in &self.paths {
            // Braces also cover escaped literals, which matchit decodes.
            if path.contains(['{', '}']) {
                pattern_paths
                    .insert(path.clone(), methods.clone())
                    .map_err(|error| {
                        PyValueError::new_err(format!("invalid route path {path:?}: {error}"))
                    })?;
            } else {
                exact_paths.insert(path.clone(), methods.clone());
            }
        }

        // The bridge is also used for streaming responses, async exception
        // handlers, and lifecycle hooks, so start it whenever one was not
        // already supplied by the Python layer.
        let existing_loop = self.event_loop.lock().unwrap().clone();
        let (event_loop, owns_event_loop) = match existing_loop {
            Some(event_loop) => (event_loop, false),
            None => (PyLoop::start(py, None)?, true),
        };

        // Clone Python references while the GIL is held.
        let routes: Vec<RouteDef> = self
            .routes
            .iter()
            .map(|route| RouteDef {
                handler: route.handler.clone_ref(py),
                jwt: route.jwt.clone(),
                spec: RouteSpec {
                    params: route
                        .spec
                        .params
                        .iter()
                        .map(|param| ParamSpec {
                            name: param.name.clone(),
                            kind: param.kind,
                            ty: param.ty,
                            required: param.required,
                            default: param.default.as_ref().map(|value| value.clone_ref(py)),
                            model: param.model.as_ref().map(|value| value.clone_ref(py)),
                            positional: param.positional,
                            alias: param.alias.clone(),
                        })
                        .collect(),
                    is_async: route.spec.is_async,
                    completes_async_response: route.spec.completes_async_response,
                    cancel_on_drop: route.spec.cancel_on_drop,
                    status_code: route.spec.status_code,
                    needs_request: route.spec.needs_request,
                    has_body: route.spec.has_body,
                    has_header_params: route.spec.has_header_params,
                    has_query_params: route.spec.has_query_params,
                    has_path_params: route.spec.has_path_params,
                },
            })
            .collect();

        let exception_handlers = self
            .exception_handlers
            .iter()
            .map(|(exc_type, handler)| (exc_type.clone_ref(py), handler.clone_ref(py)))
            .collect();
        let http_exception_type = self
            .http_exception_type
            .as_ref()
            .map(|value| value.clone_ref(py));

        let state = Arc::new(ServerState {
            routes,
            exact_paths,
            pattern_paths,
            exception_handlers,
            http_exception_type,
            max_body_size,
            access_log,
            event_loop: Some(event_loop.clone()),
            semaphore: config
                .max_concurrent_requests
                .filter(|limit| *limit > 0)
                .map(Semaphore::new),
            security_headers: security_headers(&config),
            config,
        });

        // Python execution is serialized by the GIL, so extra Tokio workers
        // mostly add context switching and lock contention.  Half the cores
        // (minimum one) keeps networking responsive without that overhead;
        // callers can raise `workers=` when sync handlers block on I/O.
        let worker_threads = workers.unwrap_or_else(|| {
            std::thread::available_parallelism()
                .map(|count| count.get().saturating_add(1) / 2)
                .unwrap_or(1)
                .max(1)
        });

        let shutdown = self.shutdown.clone();
        let address = format!("{host}:{port}");
        let run_server = move || run_http(state, shutdown, address, worker_threads);
        let server_result = py.detach(|| {
            if worker_threads > 1 {
                return run_server();
            }
            // Use a native thread so sync views cannot share the calling
            // Python thread's context or leave context variables set on it.
            std::thread::Builder::new()
                .name("alphaapi-http".to_string())
                .spawn(run_server)?
                .join()
                .map_err(|_| std::io::Error::other("HTTP worker panicked"))?
        });

        if owns_event_loop {
            event_loop.stop();
            py.detach(|| event_loop.join());
        }

        server_result.map_err(|error| PyRuntimeError::new_err(error.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
async fn bind_listener(address: &str) -> std::io::Result<(TcpListener, bool)> {
    use std::os::fd::AsRawFd;
    use tokio::net::TcpSocket;

    let mut last_error = std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "could not resolve to any address",
    );
    for address in tokio::net::lookup_host(address).await? {
        let bind = || {
            let socket = if address.is_ipv4() {
                TcpSocket::new_v4()?
            } else {
                TcpSocket::new_v6()?
            };
            socket.set_reuseaddr(true)?;
            socket.bind(address)?;
            let set_tcp_option = |option: libc::c_int| {
                let enabled: libc::c_int = 1;
                // SAFETY: the live TCP socket and the integer option value are
                // valid for the length passed to setsockopt.
                unsafe {
                    libc::setsockopt(
                        socket.as_raw_fd(),
                        libc::IPPROTO_TCP,
                        option,
                        (&raw const enabled).cast(),
                        std::mem::size_of_val(&enabled) as libc::socklen_t,
                    ) == 0
                }
            };
            // Linux inherits TCP_NODELAY on accepted sockets. Deferred accept
            // lets the first request bytes arrive before waking the server.
            let nodelay = set_tcp_option(libc::TCP_NODELAY);
            set_tcp_option(libc::TCP_DEFER_ACCEPT);
            socket.listen(4096).map(|listener| (listener, nodelay))
        };
        match bind() {
            Ok(listener) => return Ok(listener),
            Err(error) => last_error = error,
        }
    }
    Err(last_error)
}

#[cfg(not(target_os = "linux"))]
async fn bind_listener(address: &str) -> std::io::Result<(TcpListener, bool)> {
    TcpListener::bind(address)
        .await
        .map(|listener| (listener, false))
}

fn run_http(
    state: Arc<ServerState>,
    shutdown: Arc<Notify>,
    address: String,
    workers: usize,
) -> std::io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let transport = std::env::var("ALPHAAPI_TRANSPORT").unwrap_or_else(|_| "auto".into());
        match transport.as_str() {
            "auto" | "tokio" => {}
            "uring" if workers == 1 => {}
            "uring" => return Err(std::io::Error::other("io_uring requires one HTTP worker")),
            _ => {
                return Err(std::io::Error::other(
                    "ALPHAAPI_TRANSPORT must be auto, tokio, or uring",
                ))
            }
        }
        if workers == 1 && transport != "tokio" {
            match crate::uring::runtime() {
                Ok(runtime) => return runtime.block_on(serve_uring(state, shutdown, address)),
                Err(_) if transport == "auto" => {}
                Err(error) => return Err(error),
            }
        }
    }

    let mut runtime = if workers <= 1 {
        tokio::runtime::Builder::new_current_thread()
    } else {
        let mut builder = tokio::runtime::Builder::new_multi_thread();
        builder.worker_threads(workers);
        builder
    };
    runtime
        .enable_all()
        .build()?
        .block_on(serve_tokio(state, shutdown, address))
}

fn connection_builder<E>(executor: E, config: &ServerConfig) -> auto::Builder<E> {
    let mut builder = auto::Builder::new(executor);
    builder.http1().keep_alive(true).pipeline_flush(true);
    if !config.http2_enabled {
        return builder.http1_only();
    }
    let mut http2 = builder.http2();
    if let Some(value) = config.http2_max_concurrent_streams {
        http2.max_concurrent_streams(value);
    }
    if let Some(value) = config.http2_initial_window_size {
        http2.initial_stream_window_size(value);
        http2.initial_connection_window_size(value);
    }
    if let Some(value) = config.http2_keep_alive_interval {
        http2.keep_alive_interval(value);
    }
    if let Some(value) = config.http2_keep_alive_timeout {
        http2.keep_alive_timeout(value);
    }
    builder
}

async fn serve_tokio(
    state: Arc<ServerState>,
    shutdown: Arc<Notify>,
    address: String,
) -> std::io::Result<()> {
    let (listener, inherits_nodelay) = bind_listener(&address).await?;
    let builder = Arc::new(connection_builder(TokioExecutor::new(), &state.config));
    println!("AlphaAPI running on http://{address} (Tokio)");
    accept_connections(
        &shutdown,
        || listener.accept(),
        move |stream, client| {
            if !inherits_nodelay {
                let _ = stream.set_nodelay(true);
            }
            let builder = builder.clone();
            let state = state.clone();
            tokio::spawn(async move {
                let service =
                    service_fn(move |request| serve_request(request, state.clone(), client));
                let _ = builder
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        },
    )
    .await
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
struct UringExecutor;

#[cfg(target_os = "linux")]
impl<F: std::future::Future + 'static> hyper::rt::Executor<F> for UringExecutor
where
    F::Output: 'static,
{
    fn execute(&self, future: F) {
        tokio_uring::spawn(future);
    }
}

#[cfg(target_os = "linux")]
async fn serve_uring(
    state: Arc<ServerState>,
    shutdown: Arc<Notify>,
    address: String,
) -> std::io::Result<()> {
    use futures_util::stream::{FuturesUnordered, StreamExt};
    use std::os::fd::AsRawFd;
    use std::rc::Rc;

    let accept_depth = match std::env::var("ALPHAAPI_URING_ACCEPT_DEPTH") {
        Ok(value) => value
            .parse::<usize>()
            .ok()
            .filter(|depth| (1..=1024).contains(depth))
            .ok_or_else(|| {
                std::io::Error::other("ALPHAAPI_URING_ACCEPT_DEPTH must be between 1 and 1024")
            })?,
        Err(std::env::VarError::NotPresent) => 32,
        Err(error) => return Err(std::io::Error::other(error)),
    };
    let (listener, inherits_nodelay) = bind_listener(&address).await?;
    let listener = listener.into_std()?;
    listener.set_nonblocking(false)?;
    let listener = tokio_uring::net::TcpListener::from_std(listener);
    let builder = Rc::new(connection_builder(UringExecutor, &state.config));
    let mut accepts = FuturesUnordered::new();
    for _ in 0..accept_depth {
        accepts.push(listener.accept());
    }
    let interrupt = tokio::signal::ctrl_c();
    let stopped = shutdown.notified();
    tokio::pin!(interrupt, stopped);
    println!("AlphaAPI running on http://{address} (io_uring)");
    let mut retry = None;

    loop {
        let accepted = tokio::select! {
            biased;
            _ = &mut stopped => break,
            _ = &mut interrupt => break,
            _ = async { tokio::time::sleep_until(retry.unwrap()).await }, if retry.is_some() => {
                retry = None;
                while accepts.len() < accept_depth {
                    accepts.push(listener.accept());
                }
                continue;
            }
            Some(accepted) = accepts.next() => accepted,
        };
        match accepted {
            Ok((stream, peer)) => {
                if !inherits_nodelay {
                    let _ = stream.set_nodelay(true);
                }
                let client = peer.ip();
                let builder = builder.clone();
                let state = state.clone();
                tokio_uring::spawn(async move {
                    let service =
                        service_fn(move |request| serve_request(request, state.clone(), client));
                    let io = TokioIo::new(crate::uring::Stream::new(stream));
                    let _ = builder.serve_connection(io, service).await;
                });
            }
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::Interrupted
                        | std::io::ErrorKind::ConnectionAborted
                        | std::io::ErrorKind::ConnectionReset
                        | std::io::ErrorKind::WouldBlock
                ) => {}
            Err(_) => {
                // Drain already submitted accepts during a single retry window.
                retry
                    .get_or_insert_with(|| tokio::time::Instant::now() + Duration::from_millis(10));
            }
        }
        if retry.is_none() {
            accepts.push(listener.accept());
        }
    }

    // Stop listening and collect accept completions before dropping the ring.
    // SAFETY: the listener owns this live socket for the entire call.
    if unsafe { libc::shutdown(listener.as_raw_fd(), libc::SHUT_RD) } == 0 {
        while accepts.next().await.is_some() {}
    }
    Ok(())
}

async fn accept_connections<I, F>(
    shutdown: &Notify,
    accept: impl Fn() -> F,
    spawn: impl Fn(I, IpAddr),
) -> std::io::Result<()>
where
    F: std::future::Future<Output = std::io::Result<(I, std::net::SocketAddr)>>,
{
    let interrupt = tokio::signal::ctrl_c();
    let stopped = shutdown.notified();
    tokio::pin!(interrupt, stopped);

    loop {
        tokio::select! {
            biased;
            _ = &mut stopped => break,
            _ = &mut interrupt => break,
            accepted = accept() => match accepted {
                Ok((stream, peer)) => spawn(stream, peer.ip()),
                Err(error) if matches!(error.kind(), std::io::ErrorKind::ConnectionAborted | std::io::ErrorKind::Interrupted) => {}
                Err(_) => {
                    // A readable listener can repeatedly fail accept when out of descriptors.
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }
        }
    }
    Ok(())
}

async fn serve_request(
    request: HyperRequest<Incoming>,
    state: Arc<ServerState>,
    client: IpAddr,
) -> Result<HyperResponse<ResponseBody>, Infallible> {
    let _permit = if let Some(semaphore) = &state.semaphore {
        match semaphore.try_acquire() {
            Ok(permit) => Some(permit),
            Err(_) => {
                return Ok(BuiltResponse::static_json(
                    StatusCode::SERVICE_UNAVAILABLE,
                    SERVICE_UNAVAILABLE_BODY,
                )
                .into_hyper(false, &state.security_headers))
            }
        }
    } else {
        None
    };

    let future = handle_request(request, &state, client);
    let response = if let Some(timeout) = state.config.request_timeout {
        match tokio::time::timeout(timeout, future).await {
            Ok(response) => response,
            Err(_) => BuiltResponse::static_json(StatusCode::GATEWAY_TIMEOUT, GATEWAY_TIMEOUT_BODY)
                .into_hyper(false, &state.security_headers),
        }
    } else {
        future.await
    };
    Ok(response)
}

struct ChannelBody {
    receiver: mpsc::Receiver<Result<Bytes, std::io::Error>>,
}

impl hyper::body::Body for ChannelBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut().receiver.poll_recv(cx) {
            Poll::Ready(Some(Ok(data))) => Poll::Ready(Some(Ok(Frame::data(data)))),
            Poll::Ready(Some(Err(error))) => Poll::Ready(Some(Err(error))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

enum ResponseBody {
    Full(Full<Bytes>),
    Channel(ChannelBody),
}

impl hyper::body::Body for ResponseBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            ResponseBody::Full(body) => Pin::new(body)
                .poll_frame(cx)
                .map_err(|never| match never {}),
            ResponseBody::Channel(body) => Pin::new(body).poll_frame(cx),
        }
    }

    fn size_hint(&self) -> hyper::body::SizeHint {
        match self {
            ResponseBody::Full(body) => body.size_hint(),
            ResponseBody::Channel(_) => hyper::body::SizeHint::default(),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            ResponseBody::Full(body) => body.is_end_stream(),
            ResponseBody::Channel(_) => false,
        }
    }
}

async fn handle_request(
    request: HyperRequest<Incoming>,
    state: &Arc<ServerState>,
    client: IpAddr,
) -> HyperResponse<ResponseBody> {
    let is_head = request.method() == Method::HEAD;
    let log = state.access_log.then(|| {
        (
            Instant::now(),
            request.method().clone(),
            request.uri().path().to_owned(),
            request.version(),
        )
    });

    let built = route_request(request, state, client).await;
    let status = built.status;
    let response = built.into_hyper(is_head, &state.security_headers);

    if let Some((started, method, path, version)) = log {
        let elapsed = started.elapsed().as_secs_f64() * 1000.0;
        match state.config.access_log_format {
            AccessLogFormat::Text => {
                eprintln!("{} {} {} {:.2}ms", method, path, status.as_u16(), elapsed);
            }
            AccessLogFormat::Uvicorn => {
                let reason = status.canonical_reason().unwrap_or("");
                eprintln!(
                    "INFO:     {client} - \"{method} {path} {version:?}\" {} {reason} {elapsed:.2}ms",
                    status.as_u16()
                );
            }
            AccessLogFormat::Json => {
                eprintln!(
                    "{{\"method\":\"{}\",\"path\":\"{}\",\"status\":{},\"duration_ms\":{:.2}}}",
                    method,
                    escape_log(&path),
                    status.as_u16(),
                    elapsed
                );
            }
        }
    }
    response
}

async fn route_request(
    request: HyperRequest<Incoming>,
    state: &Arc<ServerState>,
    client: IpAddr,
) -> BuiltResponse {
    let (parts, incoming) = request.into_parts();
    let method = parts.method;
    let path = parts.uri.path();
    let query = parts.uri.query().unwrap_or("");

    let host = parts
        .headers
        .get(HOST)
        .and_then(|value| value.to_str().ok());
    if !host_allowed(host, &state.config.allowed_hosts) {
        return BuiltResponse::static_json(StatusCode::BAD_REQUEST, BAD_REQUEST_BODY);
    }
    let client = effective_client(
        client,
        &parts.headers,
        &state.config.trusted_proxies,
        state.config.trust_proxy_headers,
    );

    // Route first, so we know exactly which request data the handler needs.
    let (methods, path_params) = match state.exact_paths.get(path) {
        Some(methods) => (methods, None),
        None => match state.pattern_paths.at(path) {
            Ok(matched) => (matched.value, Some(matched.params)),
            Err(_) => return BuiltResponse::static_json(StatusCode::NOT_FOUND, NOT_FOUND_BODY),
        },
    };

    // Automatic OPTIONS response.
    if method == Method::OPTIONS && !methods.contains_key(&Method::OPTIONS) {
        let allow = allow_header(methods);
        return BuiltResponse::empty(StatusCode::NO_CONTENT, vec![("allow".to_string(), allow)]);
    }

    let route_index = match methods.get(&method) {
        Some(index) => *index,
        None if method == Method::HEAD => match methods.get(&Method::GET) {
            Some(index) => *index,
            None => return method_not_allowed(methods),
        },
        None => return method_not_allowed(methods),
    };

    let route = &state.routes[route_index];
    let jwt_claims = if let Some(policy) = &route.jwt {
        match policy.authenticate(&parts.headers) {
            Some(claims) => Some(claims),
            None => {
                let missing = parts
                    .headers
                    .get(AUTHORIZATION)
                    .and_then(|value| value.to_str().ok())
                    .and_then(|value| value.split_once(' '))
                    .is_none_or(|(scheme, _)| !scheme.eq_ignore_ascii_case("Bearer"));
                let custom_error = if missing {
                    policy.missing_error()
                } else {
                    policy.invalid_error()
                };
                if let Some(message) = custom_error {
                    let body = serde_json::to_vec(&serde_json::json!({"error": message}))
                        .unwrap_or_else(|_| b"{\"error\":\"unauthorized\"}".to_vec());
                    return BuiltResponse::json(
                        StatusCode::UNAUTHORIZED,
                        Bytes::from(body),
                        Vec::new(),
                    )
                    .with_header("www-authenticate", "Bearer".to_owned());
                }
                return BuiltResponse::static_json(StatusCode::UNAUTHORIZED, UNAUTHORIZED_BODY)
                    .with_header("www-authenticate", "Bearer".to_owned());
            }
        }
    } else {
        None
    };
    let spec = &route.spec;
    let has_handlers = !state.exception_handlers.is_empty();
    // A request object is needed if the handler declares one, or if a custom
    // exception handler might need to inspect it.
    let full_request = spec.needs_request || has_handlers;
    let needs_headers = full_request || spec.has_header_params;
    let needs_query = full_request || spec.has_query_params;
    let needs_body = full_request || spec.has_body;

    let params = path_params
        .filter(|_| spec.has_path_params || full_request)
        .map(|params| {
            params
                .iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect()
        })
        .unwrap_or_default();

    // Reject oversized payloads from Content-Length without reading a frame.
    // The same limit applies when discarding a body for a route that does not
    // need it, so a cheap route cannot be used to stream an unbounded upload.
    let content_length = parts
        .headers
        .get(CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if content_length.is_some_and(|length| length > state.max_body_size as u64) {
        return BuiltResponse::static_json(StatusCode::PAYLOAD_TOO_LARGE, PAYLOAD_TOO_LARGE_BODY);
    }

    // Only materialize the pieces the route actually asked for.
    let path_string = full_request.then(|| path.to_string());
    let query_string = full_request.then(|| query.to_string());
    let query_map = needs_query.then(|| parse_query(query));
    let headers = if needs_headers {
        Some(Arc::new(parts.headers))
    } else {
        None
    };

    let body = if !needs_body {
        // Drain in the background so the connection can be reused, but cap the
        // discarded bytes as well as avoiding buffering them.
        if !incoming.is_end_stream() {
            let max_size = state.max_body_size;
            tokio::spawn(drain_body(incoming, max_size));
        }
        Bytes::new()
    } else if incoming.is_end_stream() {
        Bytes::new()
    } else {
        match read_body(incoming, state.max_body_size).await {
            Ok(body) => body,
            Err(BodyError::TooLarge) => {
                return BuiltResponse::static_json(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    PAYLOAD_TOO_LARGE_BODY,
                )
            }
            Err(BodyError::Read) => {
                return BuiltResponse::static_json(StatusCode::BAD_REQUEST, BAD_REQUEST_BODY)
            }
        }
    };

    let request_data = RequestData {
        method,
        path: path_string,
        query_string,
        client: full_request.then(|| client.to_string()),
        headers,
        params,
        query: query_map,
        body,
        jwt_claims: jwt_claims.filter(|_| full_request).map(Arc::new),
    };

    dispatch(state, route_index, request_data).await
}

fn host_name(host: &str) -> String {
    let host = host.trim();
    let name = if let Some(rest) = host.strip_prefix('[') {
        // ``[::1]`` or ``[::1]:8000``.  Never split inside an IPv6 literal.
        match rest.split_once(']') {
            Some((address, _)) => address,
            None => rest,
        }
    } else if host.matches(':').count() == 1 {
        host.rsplit_once(':').map(|(name, _)| name).unwrap_or(host)
    } else {
        // More than one colon means an unbracketed IPv6 address, which cannot
        // carry a port in a Host header.
        host
    };
    name.trim_end_matches('.').to_ascii_lowercase()
}

fn host_allowed(host: Option<&str>, allowed_hosts: &[String]) -> bool {
    if allowed_hosts.iter().any(|pattern| pattern == "*") {
        return true;
    }
    let Some(host) = host else {
        return false;
    };
    let hostname = host_name(host);
    allowed_hosts.iter().any(|pattern| {
        let pattern = pattern.trim_end_matches('.').to_ascii_lowercase();
        if let Some(suffix) = pattern.strip_prefix('.') {
            hostname == suffix || hostname.ends_with(&pattern)
        } else {
            hostname == pattern
        }
    })
}

fn ip_is_trusted(ip: IpAddr, trusted_proxies: &[String]) -> bool {
    trusted_proxies.iter().any(|proxy| {
        proxy == "*"
            || proxy
                .parse::<IpAddr>()
                .map(|value| value == ip)
                .unwrap_or(false)
    })
}

fn effective_client(
    client: IpAddr,
    headers: &HeaderMap,
    trusted_proxies: &[String],
    trust_proxy_headers: bool,
) -> IpAddr {
    if !trust_proxy_headers || !ip_is_trusted(client, trusted_proxies) {
        return client;
    }
    let Some(forwarded) = headers
        .get("x-forwarded-for")
        .and_then(|value| value.to_str().ok())
    else {
        return client;
    };

    // Walk from the nearest hop outwards and return the first address that is
    // not itself a trusted proxy.  Taking the leftmost value blindly lets any
    // upstream that appends (rather than overwrites) spoof the client address.
    let hops: Vec<IpAddr> = forwarded
        .split(',')
        .filter_map(|value| value.trim().parse::<IpAddr>().ok())
        .collect();
    for hop in hops.iter().rev() {
        if !ip_is_trusted(*hop, trusted_proxies) {
            return *hop;
        }
    }
    hops.first().copied().unwrap_or(client)
}

fn security_headers(config: &ServerConfig) -> Vec<(HeaderName, HeaderValue)> {
    if !config.security_headers {
        return Vec::new();
    }
    let mut headers: Vec<_> = [
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", config.x_frame_options.as_str()),
        ("referrer-policy", config.referrer_policy.as_str()),
    ]
    .into_iter()
    .filter_map(|(name, value)| {
        HeaderValue::from_str(value)
            .ok()
            .map(|value| (HeaderName::from_static(name), value))
    })
    .collect();
    if config.hsts_seconds > 0 {
        let mut value = format!("max-age={}", config.hsts_seconds);
        if config.hsts_include_subdomains {
            value.push_str("; includeSubDomains");
        }
        headers.push((
            HeaderName::from_static("strict-transport-security"),
            HeaderValue::from_str(&value).expect("HSTS value uses only ASCII"),
        ));
    }
    headers
}

fn escape_log(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

enum BodyError {
    TooLarge,
    Read,
}

/// Collect a request body with a size limit.
///
/// The common case (one data frame) is returned without copying: the frame's
/// `Bytes` buffer is used directly.  For multiple frames, only the second frame
/// is copied once; the remaining frames are appended to a geometrically growing
/// `BytesMut`, so total work stays linear in the body size.
async fn read_body(mut body: Incoming, max_size: usize) -> Result<Bytes, BodyError> {
    let mut first: Option<Bytes> = None;
    let mut combined: Option<BytesMut> = None;
    let mut total = 0usize;

    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|_| BodyError::Read)?;
        let data = match frame.into_data() {
            Ok(data) => data,
            Err(_) => continue,
        };

        total = total.saturating_add(data.len());
        if total > max_size {
            return Err(BodyError::TooLarge);
        }

        if let Some(buffer) = combined.as_mut() {
            // BytesMut grows geometrically, so extending once per frame is
            // amortized linear in the total body size.
            buffer.extend_from_slice(&data);
        } else {
            match first.take() {
                None => first = Some(data),
                Some(existing) => {
                    // Only the second frame forces a copy. Afterwards the
                    // BytesMut absorbs all remaining frames without
                    // re-copying the data collected so far.
                    let mut merged = BytesMut::with_capacity(total);
                    merged.extend_from_slice(&existing);
                    merged.extend_from_slice(&data);
                    combined = Some(merged);
                }
            }
        }
    }

    Ok(match combined {
        Some(buffer) => buffer.freeze(),
        None => first.unwrap_or_default(),
    })
}

/// Consume and discard a request body without buffering it, stopping once the
/// configured body limit is exceeded.  Dropping the remaining frame stream lets
/// hyper close or reset the connection instead of reading forever.
async fn drain_body(mut body: Incoming, max_size: usize) {
    let mut total = 0usize;
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else {
            break;
        };
        if let Ok(data) = frame.into_data() {
            total = total.saturating_add(data.len());
            if total > max_size {
                break;
            }
        }
    }
}

fn method_not_allowed(methods: &RouteMethods) -> BuiltResponse {
    let allow = allow_header(methods);
    BuiltResponse::static_json(StatusCode::METHOD_NOT_ALLOWED, METHOD_NOT_ALLOWED_BODY)
        .with_header("allow", allow)
}

fn allow_header(methods: &RouteMethods) -> String {
    let mut names: Vec<&str> = methods.keys().map(|method| method.as_str()).collect();
    if methods.contains_key(&Method::GET) && !methods.contains_key(&Method::HEAD) {
        names.push("HEAD");
    }
    if !methods.contains_key(&Method::OPTIONS) {
        names.push("OPTIONS");
    }
    names.sort_unstable();
    names.join(", ")
}

fn parse_query(query: &str) -> HashMap<String, Vec<String>> {
    if query.is_empty() {
        return HashMap::new();
    }

    let pairs = query.bytes().filter(|byte| *byte == b'&').count() + 1;
    let mut result: HashMap<String, Vec<String>> = HashMap::with_capacity(pairs);
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        result
            .entry(key.into_owned())
            .or_default()
            .push(value.into_owned());
    }
    result
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct RequestData {
    method: Method,
    path: Option<String>,
    query_string: Option<String>,
    client: Option<String>,
    headers: Option<Arc<HeaderMap>>,
    params: Vec<(String, String)>,
    query: Option<HashMap<String, Vec<String>>>,
    body: Bytes,
    jwt_claims: Option<Arc<Claims>>,
}

impl RequestData {
    fn to_request(&self) -> Request {
        Request::new(
            self.method.clone(),
            self.path.clone().unwrap_or_default(),
            self.query_string.clone().unwrap_or_default(),
            self.client.clone(),
            self.headers.clone().unwrap_or_default(),
            self.params.clone(),
            self.query.clone().unwrap_or_default(),
            self.body.clone(),
            self.jwt_claims.clone(),
        )
    }
}

#[derive(Debug)]
struct ValidationFailure {
    loc: Vec<String>,
    msg: String,
    kind: String,
}

impl ValidationFailure {
    fn new(kind: &str, alias: &str, msg: impl Into<String>, error_kind: &str) -> Self {
        Self {
            loc: vec![kind.to_string(), alias.to_string()],
            msg: msg.into(),
            kind: error_kind.to_string(),
        }
    }

    fn missing(param: &ParamSpec) -> Self {
        Self::new(
            param_kind_name(param.kind),
            &param.alias,
            "Field required",
            "missing",
        )
    }

    fn from_python(param: &ParamSpec, error: PyErr) -> Self {
        Self::new(
            param_kind_name(param.kind),
            &param.alias,
            error.to_string(),
            "value_error",
        )
    }
}

fn param_kind_name(kind: ParamKind) -> &'static str {
    match kind {
        ParamKind::Path => "path",
        ParamKind::Query => "query",
        ParamKind::Header => "header",
        ParamKind::Body => "body",
        ParamKind::Request => "request",
    }
}

enum CallError {
    Validation(ValidationFailure),
    Python(PyErr),
}

impl From<PyErr> for CallError {
    fn from(error: PyErr) -> Self {
        CallError::Python(error)
    }
}

#[allow(clippy::result_large_err)]
async fn dispatch(
    state: &Arc<ServerState>,
    route_index: usize,
    request: RequestData,
) -> BuiltResponse {
    if state.routes[route_index].spec.is_async {
        return dispatch_async(state, route_index, request).await;
    }

    if state.config.offload_sync_views {
        let task_state = state.clone();
        let handle = tokio::task::spawn_blocking(move || {
            match call_sync_handler(&task_state, route_index, &request) {
                Ok(response) => Ok(response),
                Err(CallError::Validation(failure)) => Ok(validation_response(failure)),
                Err(CallError::Python(error)) => Err((error, request)),
            }
        })
        .await;

        return match handle {
            Ok(Ok(response)) => response,
            Ok(Err((error, request))) => handle_python_error(state, error, &request).await,
            Err(error) => {
                eprintln!("handler task failed: {error}");
                BuiltResponse::static_json(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR_BODY)
            }
        };
    }

    // Run short synchronous handlers directly on the current worker.  The GIL
    // serializes Python execution anyway, so a thread-pool round-trip only adds
    // latency unless the application opts into offloading.
    dispatch_sync(state, route_index, &request).await
}

async fn dispatch_sync(
    state: &Arc<ServerState>,
    route_index: usize,
    request: &RequestData,
) -> BuiltResponse {
    match call_sync_handler(state, route_index, request) {
        Ok(response) => response,
        Err(CallError::Validation(failure)) => validation_response(failure),
        Err(CallError::Python(error)) => handle_python_error(state, error, request).await,
    }
}

fn call_sync_handler(
    state: &ServerState,
    route_index: usize,
    request: &RequestData,
) -> Result<BuiltResponse, CallError> {
    let route = &state.routes[route_index];
    Python::attach(|py| {
        let value = call_handler(py, route, request, None)?;
        Ok(serialize_result(
            py,
            value,
            route.spec.status_code,
            state.event_loop.as_ref(),
        ))
    })
}

async fn dispatch_async(
    state: &Arc<ServerState>,
    route_index: usize,
    request: RequestData,
) -> BuiltResponse {
    let event_loop = match &state.event_loop {
        Some(event_loop) => event_loop,
        None => {
            return BuiltResponse::static_json(
                StatusCode::INTERNAL_SERVER_ERROR,
                INTERNAL_ERROR_BODY,
            )
        }
    };

    let route = &state.routes[route_index];
    if route.spec.cancel_on_drop {
        let response = Python::attach(|py| {
            let awaitable = call_handler(py, route, &request, None)?;
            event_loop
                .future(awaitable.into_bound(py), true)
                .map_err(CallError::Python)
        });
        let result = match response {
            Ok(future) => future.await,
            Err(CallError::Validation(failure)) => return validation_response(failure),
            Err(CallError::Python(error)) => Err(error),
        };
        return match result {
            Ok(value) => Python::attach(|py| {
                serialize_result(py, value, route.spec.status_code, Some(event_loop))
            }),
            Err(error) => handle_python_error(state, error, &request).await,
        };
    }
    if event_loop.task_result_preserves_cancellation
        && route.spec.completes_async_response
        && (route.spec.params.is_empty()
            || matches!(route.spec.params.as_slice(), [param] if param.kind == ParamKind::Request && param.positional))
    {
        // These wrappers can be called without running user code during
        // parameter binding. Queue the request before acquiring the GIL.
        return dispatch_pyaio(state, event_loop, route_index, request).await;
    }
    let response = match Python::attach(|py| event_loop.dispatch_response(py, route, &request)) {
        Ok(future) => future,
        Err(CallError::Validation(failure)) => return validation_response(failure),
        Err(CallError::Python(error)) => return handle_python_error(state, error, &request).await,
    };

    // The asyncio thread converts the result before waking Tokio.
    match response.await {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => handle_python_error(state, error, &request).await,
        Err(_) => {
            handle_python_error(
                state,
                PyRuntimeError::new_err("async response task did not complete"),
                &request,
            )
            .await
        }
    }
}

async fn dispatch_pyaio(
    state: &Arc<ServerState>,
    event_loop: &Arc<PyLoop>,
    route_index: usize,
    request: RequestData,
) -> BuiltResponse {
    let bridge = match event_loop.bridge() {
        Ok(bridge) => bridge,
        Err(error) => return handle_python_error(state, error, &request).await,
    };
    let runtime = Handle::current();
    let request = Arc::new(request);
    let call_request = Arc::clone(&request);
    let call_state = Arc::clone(state);
    let converter_loop = Arc::downgrade(event_loop);
    let status = state.routes[route_index].spec.status_code;
    let result = bridge
        .call(
            move |py| {
                let route = &call_state.routes[route_index];
                let awaitable = call_handler(py, route, &call_request, Some(py.None()))
                    .map_err(|error| match error {
                        CallError::Python(error) => error,
                        CallError::Validation(failure) => PyRuntimeError::new_err(failure.msg),
                    })?
                    .into_bound(py);
                let event_loop = call_state.event_loop.as_ref().expect("queued request loop");
                let loop_obj = event_loop.loop_obj.bind(py);
                if !loop_obj
                    .call_method0(pyo3::intern!(py, "get_task_factory"))?
                    .is_none()
                {
                    return loop_obj.call_method1(pyo3::intern!(py, "create_task"), (awaitable,));
                }
                Ok(awaitable)
            },
            move |value| {
                let py = value.py();
                let _runtime = runtime.enter();
                Ok(serialize_result(
                    py,
                    value.unbind(),
                    status,
                    converter_loop.upgrade().as_ref(),
                ))
            },
        )
        .detached()
        .await;
    match result {
        Ok(response) => response,
        Err(error) => handle_python_error(state, error, &request).await,
    }
}

fn call_handler(
    py: Python<'_>,
    route: &RouteDef,
    request: &RequestData,
    completion: Option<Py<PyAny>>,
) -> Result<Py<PyAny>, CallError> {
    let spec = &route.spec;
    match spec.params.as_slice() {
        [] => {
            return Ok(match completion {
                Some(completion) => route.handler.call1(py, (completion,))?,
                None => route.handler.call0(py)?,
            });
        }
        [param] if param.kind == ParamKind::Request && param.positional => {
            let request = Py::new(py, request.to_request())?;
            return Ok(match completion {
                Some(completion) => route.handler.call1(py, (completion, request))?,
                None => route.handler.call1(py, (request,))?,
            });
        }
        _ => {}
    }
    let request_object = if spec.needs_request {
        Some(
            Py::new(py, request.to_request())
                .map_err(CallError::Python)?
                .into_any(),
        )
    } else {
        None
    };

    let mut args = Vec::with_capacity(spec.params.len() + usize::from(completion.is_some()));
    args.extend(completion);
    let mut kwargs: Option<Bound<'_, PyDict>> = None;
    let mut body_parsed: Option<Bound<'_, PyAny>> = None;

    for param in &spec.params {
        let value: Py<PyAny> = match param.kind {
            ParamKind::Request => request_object
                .as_ref()
                .expect("request object must exist")
                .clone_ref(py),
            ParamKind::Path => {
                let raw = request
                    .params
                    .iter()
                    .find(|(key, _)| key == &param.alias)
                    .map(|(_, value)| value.as_str())
                    .ok_or_else(|| CallError::Validation(ValidationFailure::missing(param)))?;
                convert_scalar(py, param, raw)?
            }
            ParamKind::Header => match request
                .headers
                .as_ref()
                .and_then(|headers| headers.get(param.alias.as_str()))
            {
                Some(raw) => {
                    let raw = raw.to_str().map_err(|_| {
                        CallError::Validation(ValidationFailure::new(
                            "header",
                            &param.alias,
                            "Header value is not valid UTF-8",
                            "value_error",
                        ))
                    })?;
                    convert_scalar(py, param, raw)?
                }
                None => missing_value(py, param)?,
            },
            ParamKind::Query => match request
                .query
                .as_ref()
                .and_then(|query| query.get(&param.alias))
            {
                Some(values) if !values.is_empty() => {
                    if param.ty == TypeKind::StrList {
                        PyList::new(py, values.iter().map(|value| value.as_str()))
                            .map_err(CallError::Python)?
                            .into_any()
                            .unbind()
                    } else {
                        convert_scalar(py, param, values.last().unwrap())?
                    }
                }
                _ => missing_value(py, param)?,
            },
            ParamKind::Body => {
                if param.ty == TypeKind::Bytes {
                    if request.body.is_empty() {
                        missing_value(py, param)?
                    } else {
                        PyBytes::new(py, &request.body).into_any().unbind()
                    }
                } else if body_parsed.is_none() {
                    if request.body.is_empty() {
                        body_parsed = Some(py.None().into_bound(py));
                    } else {
                        let value: serde_json::Value = serde_json::from_slice(&request.body)
                            .map_err(|error| {
                                CallError::Validation(ValidationFailure::new(
                                    "body",
                                    &param.alias,
                                    format!("Invalid JSON: {error}"),
                                    "json_invalid",
                                ))
                            })?;
                        body_parsed = Some(
                            pythonize::pythonize(py, &value)
                                .map_err(|error| CallError::Python(error.into()))?,
                        );
                    }

                    let parsed = body_parsed.as_ref().unwrap();
                    if parsed.is_none() {
                        missing_value(py, param)?
                    } else if param.ty == TypeKind::Model {
                        construct_model(py, param, parsed)?
                    } else {
                        parsed.clone().unbind()
                    }
                } else {
                    let parsed = body_parsed.as_ref().unwrap();
                    if parsed.is_none() {
                        missing_value(py, param)?
                    } else if param.ty == TypeKind::Model {
                        construct_model(py, param, parsed)?
                    } else {
                        parsed.clone().unbind()
                    }
                }
            }
        };

        if param.positional {
            args.push(value);
        } else {
            let dict = kwargs.get_or_insert_with(|| PyDict::new(py));
            dict.set_item(&param.name, value)
                .map_err(CallError::Python)?;
        }
    }

    let args = PyTuple::new(py, args).map_err(CallError::Python)?;
    route
        .handler
        .call(py, args, kwargs.as_ref())
        .map_err(CallError::Python)
}

/// Return a fresh value for a default.  Container defaults are shallow-copied
/// so ``Query(default=[])`` cannot accumulate values across requests.
fn clone_default(py: Python<'_>, value: &Py<PyAny>) -> Py<PyAny> {
    let bound = value.bind(py);
    if bound.is_instance_of::<PyList>() || bound.is_instance_of::<PyDict>() {
        if let Ok(copied) = bound.call_method0("copy") {
            return copied.unbind();
        }
    } else if let Ok(bytes) = bound.cast::<PyByteArray>() {
        return PyByteArray::new(py, &bytes.to_vec()).into_any().unbind();
    }
    value.clone_ref(py)
}

fn missing_value(py: Python<'_>, param: &ParamSpec) -> Result<Py<PyAny>, CallError> {
    if param.required {
        Err(CallError::Validation(ValidationFailure::missing(param)))
    } else {
        Ok(param
            .default
            .as_ref()
            .map(|value| clone_default(py, value))
            .unwrap_or_else(|| py.None()))
    }
}

fn convert_scalar(py: Python<'_>, param: &ParamSpec, raw: &str) -> Result<Py<PyAny>, CallError> {
    match param.ty {
        TypeKind::Str | TypeKind::Json | TypeKind::Model | TypeKind::Bytes => {
            Ok(PyString::new(py, raw).into_any().unbind())
        }
        TypeKind::Int => raw
            .parse::<i64>()
            .map_err(|_| {
                CallError::Validation(ValidationFailure::new(
                    param_kind_name(param.kind),
                    &param.alias,
                    "Input should be a valid integer",
                    "int_parsing",
                ))
            })?
            .into_py_any(py)
            .map_err(CallError::Python),
        TypeKind::Float => raw
            .parse::<f64>()
            .map_err(|_| {
                CallError::Validation(ValidationFailure::new(
                    param_kind_name(param.kind),
                    &param.alias,
                    "Input should be a valid number",
                    "float_parsing",
                ))
            })?
            .into_py_any(py)
            .map_err(CallError::Python),
        TypeKind::Bool => {
            let value = match raw.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => true,
                "0" | "false" | "no" | "off" => false,
                _ => {
                    return Err(CallError::Validation(ValidationFailure::new(
                        param_kind_name(param.kind),
                        &param.alias,
                        "Input should be a valid boolean",
                        "bool_parsing",
                    )))
                }
            };
            value.into_py_any(py).map_err(CallError::Python)
        }
        TypeKind::StrList => Ok(PyList::new(py, [raw])
            .map_err(CallError::Python)?
            .into_any()
            .unbind()),
    }
}

fn construct_model(
    py: Python<'_>,
    param: &ParamSpec,
    data: &Bound<'_, PyAny>,
) -> Result<Py<PyAny>, CallError> {
    let model = param
        .model
        .as_ref()
        .ok_or_else(|| {
            CallError::Validation(ValidationFailure::new(
                "body",
                &param.alias,
                "Model class is missing",
                "model_missing",
            ))
        })?
        .bind(py);

    let result = if model.hasattr("model_validate").map_err(CallError::Python)? {
        model.call_method1("model_validate", (data,))
    } else if model.hasattr("parse_obj").map_err(CallError::Python)? {
        model.call_method1("parse_obj", (data,))
    } else if let Ok(dict) = data.cast::<PyDict>() {
        model.call((), Some(dict))
    } else {
        model.call1((data,))
    };

    result
        .map(Bound::unbind)
        .map_err(|error| CallError::Validation(ValidationFailure::from_python(param, error)))
}

fn validation_response(failure: ValidationFailure) -> BuiltResponse {
    let detail = serde_json::json!({
        "detail": [{
            "loc": failure.loc,
            "msg": failure.msg,
            "type": failure.kind,
        }]
    });
    BuiltResponse::json_vec(
        StatusCode::UNPROCESSABLE_ENTITY,
        serde_json::to_vec(&detail).unwrap_or_else(|_| b"{\"detail\":[]}".to_vec()),
        Vec::new(),
    )
}

async fn handle_python_error(
    state: &ServerState,
    error: PyErr,
    request: &RequestData,
) -> BuiltResponse {
    // User supplied exception handlers take precedence so applications can
    // override the built-in HTTPException rendering.
    for (exc_type, handler) in &state.exception_handlers {
        let call = Python::attach(|py| -> Option<Result<Py<PyAny>, PyErr>> {
            if !error.is_instance(py, exc_type.bind(py)) {
                return None;
            }
            let request_object = match Py::new(py, request.to_request()) {
                Ok(request) => request.into_any(),
                Err(inner) => return Some(Err(inner)),
            };
            let exception = error.value(py).clone().into_any().unbind();
            Some(handler.call1(py, (request_object, exception)))
        });

        let value = match call {
            None => continue,
            Some(Ok(value)) => value,
            Some(Err(handler_error)) => {
                Python::attach(|py| handler_error.print(py));
                break;
            }
        };

        let is_awaitable = Python::attach(|py| -> PyResult<bool> {
            let inspect = py.import("inspect")?;
            inspect
                .call_method1("isawaitable", (value.bind(py),))?
                .is_truthy()
        })
        .unwrap_or(false);

        let result = if is_awaitable {
            let event_loop = match &state.event_loop {
                Some(event_loop) => event_loop.clone(),
                None => {
                    return BuiltResponse::static_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        INTERNAL_ERROR_BODY,
                    )
                }
            };
            let future = match Python::attach(|py| event_loop.future(value.bind(py).clone(), false))
            {
                Ok(future) => future,
                Err(handler_error) => {
                    Python::attach(|py| handler_error.print(py));
                    break;
                }
            };
            future.await
        } else {
            Ok(value)
        };

        match result {
            Ok(value) => {
                return Python::attach(|py| {
                    serialize_result(py, value, 200, state.event_loop.as_ref())
                })
            }
            Err(handler_error) => {
                Python::attach(|py| handler_error.print(py));
                break;
            }
        }
    }

    // Built-in HTTPException support.
    let mut builtin = None;
    Python::attach(|py| {
        if let Some(exc_type) = &state.http_exception_type {
            if error.is_instance(py, exc_type.bind(py)) {
                let value = error.value(py);
                let status = value
                    .getattr("status_code")
                    .ok()
                    .and_then(|status| status.extract::<u16>().ok())
                    .unwrap_or(500);
                let detail = value
                    .getattr("detail")
                    .ok()
                    .and_then(|detail| json_bytes(py, &detail).ok())
                    .unwrap_or_else(|| b"null".to_vec());
                let mut body = Vec::with_capacity(detail.len() + 11);
                body.extend_from_slice(b"{\"detail\":");
                body.extend_from_slice(&detail);
                body.push(b'}');

                let mut headers = Vec::new();
                if let Ok(header_dict) = value.getattr("headers") {
                    if let Ok(header_dict) = header_dict.cast::<PyDict>() {
                        for (key, value) in header_dict.iter() {
                            if let (Ok(key), Ok(value)) =
                                (key.extract::<String>(), value.extract::<String>())
                            {
                                headers.push((key, value));
                            }
                        }
                    }
                }

                builtin = Some(BuiltResponse::json_vec(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    body,
                    headers,
                ));
            }
        }
    });
    if let Some(response) = builtin {
        return response;
    }

    Python::attach(|py| {
        if state.config.debug {
            if let Ok(module) = py.import("alphaapi._debug") {
                if let Ok(html) = module.call_method1("format_exception", (error.value(py),)) {
                    if let Ok(text) = html.extract::<String>() {
                        return BuiltResponse {
                            status: StatusCode::INTERNAL_SERVER_ERROR,
                            headers: Vec::new(),
                            body: Bytes::from(text.into_bytes()),
                            stream: None,
                            media_type: Some(Cow::Borrowed("text/html; charset=utf-8")),
                        };
                    }
                }
            }
        }
        error.print(py);
        BuiltResponse::static_json(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR_BODY)
    })
}

fn serialize_result(
    py: Python<'_>,
    value: Py<PyAny>,
    default_status: u16,
    event_loop: Option<&Arc<PyLoop>>,
) -> BuiltResponse {
    let value = value.bind(py);

    if let Ok(stream) = value.getattr(pyo3::intern!(py, "__alphaapi_stream__")) {
        if !stream.is_none() {
            let response = Response::from_instance(value);
            let (status, headers, media_type) = match response {
                Some(response) => (
                    StatusCode::from_u16(response.status_code)
                        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
                    response.headers,
                    response.media_type.map(Cow::Owned),
                ),
                None => (
                    StatusCode::from_u16(default_status).unwrap_or(StatusCode::OK),
                    Vec::new(),
                    None,
                ),
            };
            match build_python_stream(py, &stream, event_loop.cloned()) {
                Ok(channel) => {
                    return BuiltResponse {
                        status,
                        headers,
                        body: Bytes::new(),
                        stream: Some(channel),
                        media_type,
                    }
                }
                Err(error) => {
                    error.print(py);
                    return BuiltResponse::static_json(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        INTERNAL_ERROR_BODY,
                    );
                }
            }
        }
    }

    if let Some(response) = Response::from_instance(value) {
        let status =
            StatusCode::from_u16(response.status_code).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return BuiltResponse {
            status,
            headers: response.headers,
            body: Bytes::from(response.body),
            stream: None,
            media_type: response.media_type.map(Cow::Owned),
        };
    }

    if value.is_none() {
        return BuiltResponse::json(
            StatusCode::from_u16(default_status).unwrap_or(StatusCode::OK),
            Bytes::from_static(b"null"),
            Vec::new(),
        );
    }

    if let Ok(bytes) = value.cast::<PyBytes>() {
        return BuiltResponse {
            status: StatusCode::from_u16(default_status).unwrap_or(StatusCode::OK),
            headers: Vec::new(),
            body: Bytes::copy_from_slice(bytes.as_bytes()),
            stream: None,
            media_type: Some(Cow::Borrowed("application/octet-stream")),
        };
    }

    if let Ok(bytes) = value.cast::<PyByteArray>() {
        return BuiltResponse {
            status: StatusCode::from_u16(default_status).unwrap_or(StatusCode::OK),
            headers: Vec::new(),
            body: Bytes::from(bytes.to_vec()),
            stream: None,
            media_type: Some(Cow::Borrowed("application/octet-stream")),
        };
    }

    if let Ok(text) = value.cast::<PyString>() {
        return BuiltResponse {
            status: StatusCode::from_u16(default_status).unwrap_or(StatusCode::OK),
            headers: Vec::new(),
            body: Bytes::from(text.to_string_lossy().into_owned().into_bytes()),
            stream: None,
            media_type: Some(Cow::Borrowed("text/plain; charset=utf-8")),
        };
    }

    match json_bytes(py, value) {
        Ok(body) => BuiltResponse::json_vec(
            StatusCode::from_u16(default_status).unwrap_or(StatusCode::OK),
            body,
            Vec::new(),
        ),
        Err(error) => {
            error.print(py);
            BuiltResponse::static_json(StatusCode::INTERNAL_SERVER_ERROR, INTERNAL_ERROR_BODY)
        }
    }
}

fn stream_item_bytes(py: Python<'_>, item: &Bound<'_, PyAny>) -> PyResult<Bytes> {
    if let Ok(bytes) = item.cast::<PyBytes>() {
        return Ok(Bytes::copy_from_slice(bytes.as_bytes()));
    }
    if let Ok(text) = item.cast::<PyString>() {
        return Ok(Bytes::from(
            text.to_string_lossy().into_owned().into_bytes(),
        ));
    }
    Ok(Bytes::from(crate::util::content_to_bytes(py, item)?))
}

fn build_python_stream(
    _py: Python<'_>,
    value: &Bound<'_, PyAny>,
    event_loop: Option<Arc<PyLoop>>,
) -> PyResult<ChannelBody> {
    let (sender, receiver) = mpsc::channel(8);

    if value.hasattr("__aiter__")? {
        let cancel_on_disconnect = value.hasattr("__alphaapi_cancel_on_disconnect__")?;
        let iterator = value.call_method0("__aiter__")?.unbind();
        let event_loop = event_loop.ok_or_else(|| {
            PyRuntimeError::new_err("async streaming requires the asyncio bridge")
        })?;

        enum Step {
            Awaitable(Py<PyAny>),
            Stop,
            Error(String),
        }

        tokio::spawn(async move {
            loop {
                // Bound Python objects stay inside `attach`; only owned,
                // `Send` handles cross the await points below.
                let step = Python::attach(|py| match iterator.bind(py).call_method0("__anext__") {
                    Ok(awaitable) => Step::Awaitable(awaitable.unbind()),
                    Err(error) => {
                        if error.is_instance_of::<PyStopAsyncIteration>(py) {
                            Step::Stop
                        } else {
                            Step::Error(error.to_string())
                        }
                    }
                });

                let awaitable = match step {
                    Step::Awaitable(awaitable) => awaitable,
                    Step::Stop => break,
                    Step::Error(message) => {
                        let _ = sender.send(Err(std::io::Error::other(message))).await;
                        break;
                    }
                };

                let future = match Python::attach(|py| {
                    event_loop.future(awaitable.bind(py).clone(), cancel_on_disconnect)
                }) {
                    Ok(future) => future,
                    Err(error) => {
                        let _ = sender
                            .send(Err(std::io::Error::other(error.to_string())))
                            .await;
                        break;
                    }
                };

                let result = if cancel_on_disconnect {
                    tokio::select! {
                        result = future => result,
                        _ = sender.closed() => break,
                    }
                } else {
                    future.await
                };
                match result {
                    Ok(item) => {
                        let bytes = Python::attach(|py| stream_item_bytes(py, item.bind(py)));
                        match bytes {
                            Ok(bytes) => {
                                if sender.send(Ok(bytes)).await.is_err() {
                                    break;
                                }
                            }
                            Err(error) => {
                                let _ = sender
                                    .send(Err(std::io::Error::other(error.to_string())))
                                    .await;
                                break;
                            }
                        }
                    }
                    Err(error) => {
                        let stop =
                            Python::attach(|py| error.is_instance_of::<PyStopAsyncIteration>(py));
                        if !stop {
                            let _ = sender
                                .send(Err(std::io::Error::other(error.to_string())))
                                .await;
                        }
                        break;
                    }
                }
            }
            if cancel_on_disconnect {
                let close = Python::attach(|py| {
                    iterator
                        .bind(py)
                        .call_method0("aclose")
                        .and_then(|awaitable| event_loop.future(awaitable, false))
                });
                if let Ok(close) = close {
                    if let Err(error) = close.await {
                        Python::attach(|py| error.print(py));
                    }
                }
            }
        });
    } else {
        let iterator = value.try_iter()?.unbind();
        enum SyncStep {
            Item(Py<PyAny>),
            Stop,
            Error(String),
        }

        tokio::task::spawn_blocking(move || loop {
            let step = Python::attach(|py| {
                let mut iterator = iterator.bind(py).clone();
                match iterator.next() {
                    None => SyncStep::Stop,
                    Some(Ok(item)) => SyncStep::Item(item.unbind()),
                    Some(Err(error)) => {
                        if error.is_instance_of::<PyStopIteration>(py) {
                            SyncStep::Stop
                        } else {
                            SyncStep::Error(error.to_string())
                        }
                    }
                }
            });

            match step {
                SyncStep::Stop => break,
                SyncStep::Item(item) => {
                    let bytes = Python::attach(|py| stream_item_bytes(py, item.bind(py)));
                    match bytes {
                        Ok(bytes) => {
                            if sender.blocking_send(Ok(bytes)).is_err() {
                                break;
                            }
                        }
                        Err(error) => {
                            let _ =
                                sender.blocking_send(Err(std::io::Error::other(error.to_string())));
                            break;
                        }
                    }
                }
                SyncStep::Error(message) => {
                    let _ = sender.blocking_send(Err(std::io::Error::other(message)));
                    break;
                }
            }
        });
    }

    Ok(ChannelBody { receiver })
}

// ---------------------------------------------------------------------------
// HTTP responses
// ---------------------------------------------------------------------------

struct BuiltResponse {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: Bytes,
    stream: Option<ChannelBody>,
    media_type: Option<Cow<'static, str>>,
}

impl BuiltResponse {
    fn json(status: StatusCode, body: Bytes, headers: Vec<(String, String)>) -> Self {
        Self {
            status,
            headers,
            body,
            stream: None,
            media_type: Some(Cow::Borrowed("application/json")),
        }
    }

    fn json_vec(status: StatusCode, body: Vec<u8>, headers: Vec<(String, String)>) -> Self {
        Self::json(status, Bytes::from(body), headers)
    }

    fn static_json(status: StatusCode, body: &'static [u8]) -> Self {
        Self::json(status, Bytes::from_static(body), Vec::new())
    }

    fn empty(status: StatusCode, headers: Vec<(String, String)>) -> Self {
        Self {
            status,
            headers,
            body: Bytes::new(),
            stream: None,
            media_type: None,
        }
    }

    fn with_header(mut self, key: &str, value: String) -> Self {
        self.headers.push((key.to_string(), value));
        self
    }

    fn into_hyper(
        self,
        head: bool,
        security_headers: &[(HeaderName, HeaderValue)],
    ) -> HyperResponse<ResponseBody> {
        let status = self.status;
        let no_body = status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED;
        let full_length = if self.stream.is_none() && !no_body {
            Some(self.body.len())
        } else {
            None
        };
        let body = if head || no_body {
            ResponseBody::Full(Full::new(Bytes::new()))
        } else {
            match self.stream {
                Some(channel) => ResponseBody::Channel(channel),
                None => ResponseBody::Full(Full::new(self.body)),
            }
        };

        let mut response = HyperResponse::new(body);
        *response.status_mut() = status;
        let headers = response.headers_mut();

        for (key, value) in &self.headers {
            if let (Ok(name), Ok(value)) = (
                HeaderName::from_bytes(key.as_bytes()),
                HeaderValue::from_str(value),
            ) {
                headers.append(name, value);
            }
        }

        for (name, value) in security_headers {
            if !self
                .headers
                .iter()
                .any(|(key, _)| key.eq_ignore_ascii_case(name.as_str()))
            {
                headers.insert(name.clone(), value.clone());
            }
        }

        if !headers.contains_key(CONTENT_TYPE) {
            if let Some(media_type) = &self.media_type {
                if let Ok(value) = HeaderValue::from_str(media_type.as_ref()) {
                    headers.insert(CONTENT_TYPE, value);
                }
            }
        }

        if let Some(length) = full_length {
            if !headers.contains_key(CONTENT_LENGTH) {
                let mut buffer = itoa::Buffer::new();
                if let Ok(value) = HeaderValue::from_str(buffer.format(length)) {
                    headers.insert(CONTENT_LENGTH, value);
                }
            }
        }

        if !headers.contains_key(SERVER) {
            headers.insert(SERVER, HeaderValue::from_static("alphaapi"));
        }

        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_matching_handles_ports_ipv6_and_trailing_dots() {
        let allowed = vec!["example.com".to_string(), "::1".to_string()];
        assert!(host_allowed(Some("example.com"), &allowed));
        assert!(host_allowed(Some("example.com:8000"), &allowed));
        assert!(host_allowed(Some("example.com."), &allowed));
        assert!(host_allowed(Some("[::1]"), &allowed));
        assert!(host_allowed(Some("[::1]:8000"), &allowed));
        assert!(!host_allowed(Some("[::2]"), &allowed));
        assert!(host_allowed(Some("anything"), &["*".to_string()]));
    }

    #[test]
    fn subdomain_patterns_match_suffixes() {
        let allowed = vec![".example.com".to_string()];
        assert!(host_allowed(Some("example.com"), &allowed));
        assert!(host_allowed(Some("api.example.com"), &allowed));
        assert!(!host_allowed(Some("evil-example.com"), &allowed));
    }

    #[test]
    fn proxy_headers_are_gated_and_use_rightmost_untrusted_hop() {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("203.0.113.9, 10.0.0.2, 10.0.0.3"),
        );
        let proxies = vec!["10.0.0.2".to_string(), "10.0.0.3".to_string()];
        let peer: IpAddr = "10.0.0.3".parse().unwrap();

        // Disabled: the direct peer wins even though it is trusted.
        assert_eq!(effective_client(peer, &headers, &proxies, false), peer);
        // Enabled: skip trusted hops from the right, return the real client.
        assert_eq!(
            effective_client(peer, &headers, &proxies, true),
            "203.0.113.9".parse::<IpAddr>().unwrap()
        );
        // A non-trusted direct peer cannot inject forwarded headers.
        let direct: IpAddr = "198.51.100.7".parse().unwrap();
        assert_eq!(effective_client(direct, &headers, &proxies, true), direct);
    }

    #[test]
    fn log_escaping_and_allow_header_are_stable() {
        assert_eq!(escape_log("a\"b\\c"), "a\\\"b\\\\c");
        let mut methods = HashMap::new();
        methods.insert(Method::GET, 0);
        methods.insert(Method::POST, 1);
        assert_eq!(allow_header(&methods), "GET, HEAD, OPTIONS, POST");
    }
}
