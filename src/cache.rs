use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use bytes::Bytes;
use pyo3::exceptions::{PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyBytes;

struct Entry {
    value: Bytes,
    expires: Option<Instant>,
}

impl Entry {
    fn expired(&self, now: Instant) -> bool {
        self.expires.is_some_and(|expires| expires <= now)
    }
}

/// Bounded in-process cache. Keys, values and expiration are owned by Rust.
#[pyclass(module = "alphaapi._core")]
pub struct Cache {
    entries: Mutex<HashMap<String, Entry>>,
    max_entries: usize,
    default_ttl: Option<Duration>,
}

fn duration(seconds: f64) -> PyResult<Duration> {
    Duration::try_from_secs_f64(seconds)
        .map_err(|_| PyValueError::new_err("ttl must be a finite non-negative duration"))
}

impl Cache {
    fn entries(&self) -> PyResult<MutexGuard<'_, HashMap<String, Entry>>> {
        self.entries
            .lock()
            .map_err(|_| PyRuntimeError::new_err("cache lock poisoned"))
    }
}

#[pymethods]
impl Cache {
    #[new]
    #[pyo3(signature = (*, max_entries = 1024, default_ttl = None))]
    fn new(max_entries: usize, default_ttl: Option<f64>) -> PyResult<Self> {
        if max_entries == 0 {
            return Err(PyValueError::new_err("max_entries must be positive"));
        }
        Ok(Self {
            entries: Mutex::new(HashMap::new()),
            max_entries,
            default_ttl: default_ttl.map(duration).transpose()?,
        })
    }

    #[pyo3(signature = (key, value, *, ttl = None))]
    fn set(&self, key: String, value: &Bound<'_, PyBytes>, ttl: Option<f64>) -> PyResult<bool> {
        let ttl = ttl.map(duration).transpose()?.or(self.default_ttl);
        let mut entries = self.entries()?;
        let now = Instant::now();
        let expires = ttl
            .map(|ttl| {
                now.checked_add(ttl)
                    .ok_or_else(|| PyValueError::new_err("ttl is too large"))
            })
            .transpose()?;
        if expires == Some(now) {
            entries.remove(&key);
            return Ok(true);
        }
        if entries.len() == self.max_entries && !entries.contains_key(&key) {
            entries.retain(|_, entry| !entry.expired(now));
            if entries.len() == self.max_entries {
                return Ok(false);
            }
        }
        entries.insert(
            key,
            Entry {
                value: Bytes::copy_from_slice(value.as_bytes()),
                expires,
            },
        );
        Ok(true)
    }

    fn get(&self, py: Python<'_>, key: &str) -> PyResult<Option<Py<PyBytes>>> {
        let mut entries = self.entries()?;
        if entries
            .get(key)
            .is_some_and(|entry| entry.expired(Instant::now()))
        {
            entries.remove(key);
        }
        let value = entries.get(key).map(|entry| entry.value.clone());
        drop(entries);
        Ok(value.map(|value| PyBytes::new(py, &value).unbind()))
    }

    fn delete(&self, key: &str) -> PyResult<bool> {
        Ok(self
            .entries()?
            .remove(key)
            .is_some_and(|entry| !entry.expired(Instant::now())))
    }

    fn clear(&self) -> PyResult<()> {
        self.entries()?.clear();
        Ok(())
    }

    fn prune(&self) -> PyResult<usize> {
        let mut entries = self.entries()?;
        let before = entries.len();
        let now = Instant::now();
        entries.retain(|_, entry| !entry.expired(now));
        Ok(before - entries.len())
    }
}
