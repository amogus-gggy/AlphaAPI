use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use hmac::{Hmac, Mac};
use http::{header::AUTHORIZATION, HeaderMap};
use pyo3::{exceptions::PyValueError, prelude::*};
use serde_json::{Map, Value};
use sha2::Sha256;

pub type Claims = Map<String, Value>;

#[pyclass(frozen, skip_from_py_object, module = "alphaapi._core")]
#[derive(Clone)]
pub struct JwtPolicy(Arc<Policy>);

struct Policy {
    mac: Hmac<Sha256>,
    issuer: Option<String>,
    audience: Option<String>,
    missing_error: Option<String>,
    invalid_error: Option<String>,
}

#[pymethods]
impl JwtPolicy {
    #[new]
    #[pyo3(signature = (secret, *, issuer = None, audience = None, missing_error = None, invalid_error = None))]
    fn new(
        secret: &[u8],
        issuer: Option<String>,
        audience: Option<String>,
        missing_error: Option<String>,
        invalid_error: Option<String>,
    ) -> PyResult<Self> {
        if secret.len() < 16 {
            return Err(PyValueError::new_err(
                "JWT secret must be at least 16 bytes for HS256",
            ));
        }
        let mac =
            Hmac::new_from_slice(secret).map_err(|_| PyValueError::new_err("invalid HS256 key"))?;
        Ok(Self(Arc::new(Policy {
            mac,
            issuer,
            audience,
            missing_error,
            invalid_error,
        })))
    }
}

impl JwtPolicy {
    pub fn missing_error(&self) -> Option<&str> {
        self.0.missing_error.as_deref()
    }

    pub fn invalid_error(&self) -> Option<&str> {
        self.0.invalid_error.as_deref()
    }

    pub fn authenticate(&self, headers: &HeaderMap) -> Option<Claims> {
        let mut values = headers.get_all(AUTHORIZATION).iter();
        let (scheme, token) = values.next()?.to_str().ok()?.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("Bearer") || values.next().is_some() {
            return None;
        }
        let (signed, signature) = token.trim_start_matches(' ').rsplit_once('.')?;
        let (header, payload) = signed.split_once('.')?;

        let mut mac = self.0.mac.clone();
        mac.update(signed.as_bytes());
        mac.verify_slice(&URL_SAFE_NO_PAD.decode(signature).ok()?)
            .ok()?;

        let header: Map<String, Value> =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(header).ok()?).ok()?;
        if header.get("alg")?.as_str()? != "HS256"
            || header.contains_key("crit")
            || header.contains_key("b64")
        {
            return None;
        }

        let claims: Claims = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).ok()?).ok()?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_secs_f64();
        if now >= claims.get("exp")?.as_f64()? {
            return None;
        }
        if let Some(not_before) = claims.get("nbf") {
            if now < not_before.as_f64()? {
                return None;
            }
        }
        if let Some(issuer) = &self.0.issuer {
            if claims.get("iss")?.as_str()? != issuer {
                return None;
            }
        }
        match (claims.get("aud"), &self.0.audience) {
            (None, None) => {}
            (Some(Value::String(value)), Some(expected)) if value == expected => {}
            (Some(Value::Array(values)), Some(expected))
                if values.iter().all(Value::is_string)
                    && values.iter().any(|value| value.as_str() == Some(expected)) => {}
            _ => return None,
        }
        Some(claims)
    }
}
