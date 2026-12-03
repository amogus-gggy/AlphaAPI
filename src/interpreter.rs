//! Own-GIL interpreter entry point for CPython 3.12 and 3.13.

use std::ffi::{c_char, c_int, CStr, CString};
use std::ptr;

use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::{ffi, prelude::*};

/// CPython's full C API layout, deliberately used only for 3.12 and 3.13.
#[repr(C)]
struct InterpreterConfig {
    use_main_obmalloc: c_int,
    allow_fork: c_int,
    allow_exec: c_int,
    allow_threads: c_int,
    allow_daemon_threads: c_int,
    check_multi_interp_extensions: c_int,
    gil: c_int,
}

#[repr(C)]
struct Status {
    kind: c_int,
    function: *const c_char,
    error: *const c_char,
    exit_code: c_int,
}

type NewInterpreter =
    unsafe extern "C" fn(*mut *mut ffi::PyThreadState, *const InterpreterConfig) -> Status;

#[pyfunction]
pub fn _run_own_gil_interpreter(py: Python<'_>, source: &str) -> PyResult<()> {
    let version = py.version_info();
    if version.major != 3 || !(12..=13).contains(&version.minor) {
        return Err(PyRuntimeError::new_err(
            "native interpreter runner requires CPython 3.12 or 3.13",
        ));
    }
    let source =
        CString::new(source).map_err(|_| PyValueError::new_err("invalid worker source"))?;

    // Resolve the full-API function in the active runtime without adding a
    // Python-version-specific import to the abi3 extension.
    let ctypes = py.import("ctypes")?;
    let symbol = ctypes
        .getattr("pythonapi")?
        .getattr("Py_NewInterpreterFromConfig")?;
    let address: usize = ctypes
        .call_method1("cast", (symbol, ctypes.getattr("c_void_p")?))?
        .getattr("value")?
        .extract()?;
    if address == 0 {
        return Err(PyRuntimeError::new_err(
            "CPython interpreter creation function is missing",
        ));
    }

    let config = InterpreterConfig {
        use_main_obmalloc: 0,
        allow_fork: 0,
        allow_exec: 0,
        allow_threads: 1,
        allow_daemon_threads: 0,
        check_multi_interp_extensions: 1,
        gil: 2, // PyInterpreterConfig_OWN_GIL
    };
    // SAFETY: The function address and C structures correspond to the
    // version-checked CPython runtime. The calling thread is attached to the
    // host interpreter. No PyO3 API or host objects are used while switched.
    let outcome = unsafe {
        let create: NewInterpreter = std::mem::transmute(address);
        let host = ffi::PyThreadState_Get();
        let mut worker = ptr::null_mut();
        let status = create(&mut worker, &config);
        if status.kind != 0 || worker.is_null() {
            // CPython restores the previous thread state when creation fails.
            let message = if status.error.is_null() {
                "CPython could not create an isolated worker".to_owned()
            } else {
                CStr::from_ptr(status.error).to_string_lossy().into_owned()
            };
            Err(message)
        } else {
            let success = evaluate(&source);
            ffi::Py_EndInterpreter(worker);
            ffi::PyEval_RestoreThread(host);
            if success {
                Ok(())
            } else {
                Err("Python worker bootstrap raised an exception".to_owned())
            }
        }
    };
    outcome.map_err(PyRuntimeError::new_err)
}

/// Evaluate source entirely within the attached worker. Any diagnostics must
/// be sent through the bootstrap channel before this interpreter is destroyed.
unsafe fn evaluate(source: &CStr) -> bool {
    let module = ffi::PyImport_AddModule(c"__main__".as_ptr());
    if !module.is_null() {
        let globals = ffi::PyModule_GetDict(module);
        let code = ffi::Py_CompileString(
            source.as_ptr(),
            c"<alphaapi-worker>".as_ptr(),
            ffi::Py_file_input,
        );
        if !code.is_null() {
            let result = ffi::PyEval_EvalCode(code, globals, globals);
            ffi::Py_DECREF(code);
            if !result.is_null() {
                ffi::Py_DECREF(result);
                return true;
            }
        }
    }
    ffi::PyErr_Clear();
    false
}
