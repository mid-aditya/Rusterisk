use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde_json::json;

use crate::audit::AuditAction;
use crate::auth::Role;
use crate::ws::WsState;

pub(crate) const HANDSHAKE_SECONDS: u64 = 300;
pub(crate) const RECEIPT_SECONDS: u64 = 60;
const CAPACITY: usize = 256;

pub(crate) struct Identity {
    pub(crate) subject: String,
    pub(crate) name: String,
    pub(crate) role: Role,
}

pub(crate) struct Tickets<T>(Mutex<HashMap<String, (Instant, T)>>);

impl<T> Tickets<T> {
    pub(crate) fn new() -> Self {
        Self(Mutex::new(HashMap::new()))
    }

    pub(crate) fn insert(&self, key: String, value: T, ttl_seconds: u64) -> Option<()> {
        let mut entries = self.0.lock().ok()?;
        let now = Instant::now();
        entries.retain(|_, (deadline, _)| *deadline > now);
        if entries.len() >= CAPACITY || entries.contains_key(&key) {
            return None;
        }
        entries.insert(key, (now + Duration::from_secs(ttl_seconds), value));
        Some(())
    }

    pub(crate) fn take(&self, key: &str) -> Option<T> {
        let (deadline, value) = self.0.lock().ok()?.remove(key)?;
        (deadline > Instant::now()).then_some(value)
    }
}

pub(crate) fn https_url(url: &reqwest::Url) -> bool {
    url.scheme() == "https"
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none()
}

pub(crate) fn valid_ticket(value: &str) -> bool {
    (16..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

pub(crate) fn private_response(value: impl IntoResponse) -> Response {
    let mut response = value.into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response
}

pub(crate) fn add_cookie(response: &mut Response, name: &str, value: &str, max_age: u64) {
    set_cookie(response, name, value, max_age, "Lax");
}

pub(crate) fn add_cross_site_cookie(
    response: &mut Response,
    name: &str,
    value: &str,
    max_age: u64,
) {
    set_cookie(response, name, value, max_age, "None");
}

fn set_cookie(response: &mut Response, name: &str, value: &str, max_age: u64, same_site: &str) {
    if let Ok(cookie) = HeaderValue::from_str(&format!(
        "{name}={value}; Path=/; Secure; HttpOnly; SameSite={same_site}; Max-Age={max_age}"
    )) {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
}

pub(crate) fn read_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut found = None;
    for part in headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
    {
        if let Some((key, value)) = part.trim().split_once('=') {
            if key == name {
                if found.is_some() || !valid_ticket(value) {
                    return None;
                }
                found = Some(value);
            }
        }
    }
    found
}

pub(crate) async fn redeem(
    state: &WsState,
    headers: &HeaderMap,
    origin: &str,
    receipts: &Tickets<Identity>,
    cookie: &str,
    route: &'static str,
) -> Response {
    let Some(auth) = state.auth.as_ref() else {
        return private_response(StatusCode::NOT_FOUND);
    };
    if headers
        .get(header::ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        != Some(origin)
    {
        return private_response(StatusCode::FORBIDDEN);
    }
    let identity = read_cookie(headers, cookie).and_then(|receipt| receipts.take(receipt));
    let mut response = match identity {
        Some(identity) => {
            match auth.create_role_token(&identity.subject, &identity.name, identity.role) {
                Ok(token) => {
                    if let Some(audit) = &state.audit {
                        audit
                            .record(
                                AuditAction::Login,
                                Some(&identity.subject),
                                &Method::POST,
                                route,
                                StatusCode::OK,
                            )
                            .await;
                    }
                    private_response(Json(json!({
                        "token": token,
                        "token_type": "Bearer",
                        "expires_in": auth.config().jwt_expiry_secs,
                        "user": {
                            "username": identity.subject,
                            "name": identity.name,
                            "role": identity.role.as_token(),
                            "permissions": identity.role.permissions(),
                        }
                    })))
                }
                Err(_) => private_response(StatusCode::INTERNAL_SERVER_ERROR),
            }
        }
        None => private_response(StatusCode::UNAUTHORIZED),
    };
    add_cookie(&mut response, cookie, "", 0);
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    const COOKIE: &str = "__Host-test-receipt";

    #[test]
    fn federation_tickets_are_single_use_expire_and_are_bounded() {
        let tickets = Tickets::new();
        assert_eq!(tickets.insert("replay".into(), 17, 60), Some(()));
        assert_eq!(tickets.take("replay"), Some(17));
        assert_eq!(tickets.take("replay"), None);
        assert_eq!(tickets.insert("expired".into(), 1, 0), Some(()));
        assert_eq!(tickets.take("expired"), None);
        for i in 0..CAPACITY {
            assert_eq!(tickets.insert(i.to_string(), i, 60), Some(()));
        }
        assert_eq!(tickets.insert("overflow".into(), 0, 60), None);
    }

    #[test]
    fn federation_cookie_is_host_only_and_rejects_duplicate_values() {
        let key = "someSessionTicket-00";
        let mut response = private_response(StatusCode::OK);
        add_cookie(&mut response, COOKIE, key, 60);
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(cookie.starts_with("__Host-"));
        assert!(cookie.contains("; Path=/; Secure; HttpOnly; SameSite=Lax; Max-Age=60"));
        assert!(!cookie.contains("Domain="));
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
        let mut headers = HeaderMap::new();
        let value = HeaderValue::from_str(&format!("{COOKIE}={key}")).unwrap();
        headers.append(header::COOKIE, value.clone());
        assert_eq!(read_cookie(&headers, COOKIE), Some(key));
        headers.append(header::COOKIE, value);
        assert!(read_cookie(&headers, COOKIE).is_none());
    }
}
