use std::collections::{HashMap, HashSet};

use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use base64::prelude::*;
use pbx_core::model::Transport;
use pbx_core::EndpointStore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::ws::WsState;

pub(crate) const INVENTORY_PATH: &str = "/api/v1/provisioning/devices";
pub(crate) const PROFILE_PREFIX: &str = "/provision/";

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvisioningConfig {
    pub sip_host: String,
    #[serde(default = "default_port")]
    pub sip_port: u16,
    #[serde(default, deserialize_with = "parse_transport")]
    pub transport: Option<Transport>,
    #[serde(rename = "device")]
    pub devices: Vec<ProvisioningDeviceConfig>,
}

fn default_port() -> u16 {
    5060
}

fn parse_transport<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Transport>, D::Error> {
    let value = String::deserialize(deserializer)?;
    match value.as_str() {
        "udp" => Ok(Some(Transport::Udp)),
        "tcp" => Ok(Some(Transport::Tcp)),
        "tls" => Ok(Some(Transport::Tls)),
        _ => Err(serde::de::Error::custom(
            "provisioning transport must be udp, tcp, or tls",
        )),
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProvisioningDeviceConfig {
    pub mac: String,
    pub vendor: Vendor,
    pub endpoint: String,
    pub token_env: String,
    pub label: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Vendor {
    Yealink,
    Fanvil,
    Grandstream,
    CiscoMpp,
}

#[derive(Debug, thiserror::Error)]
pub enum ProvisioningError {
    #[error("provisioning requires a SIP hostname or IPv4, nonzero port, UDP/TCP/TLS, and at least one device")]
    Config,
    #[error("invalid or duplicate provisioning MAC address")]
    Mac,
    #[error("provisioning device {0} requires a unique non-trunk endpoint with exactly one AOR and one auth")]
    Endpoint(String),
    #[error("invalid transport or profile values for provisioning device {0}")]
    Profile(String),
    #[error("provisioning device {0} requires a unique token of at least 32 URL-safe characters in the configured environment variable")]
    Token(String),
}

pub struct Provisioning {
    devices: HashMap<String, Device>,
}

#[derive(Serialize)]
struct DeviceInfo {
    mac: String,
    vendor: Vendor,
    endpoint: String,
    filename: String,
}

struct Device {
    info: DeviceInfo,
    token_hash: [u8; 32],
    content_type: &'static str,
    profile: String,
}

impl Provisioning {
    pub fn load(
        config: &ProvisioningConfig,
        accounts: &EndpointStore,
    ) -> Result<Self, ProvisioningError> {
        Self::build(config, accounts, |key| std::env::var(key).ok())
    }

    fn build(
        config: &ProvisioningConfig,
        accounts: &EndpointStore,
        secret: impl Fn(&str) -> Option<String>,
    ) -> Result<Self, ProvisioningError> {
        let transport = config.transport.unwrap_or(Transport::Udp);
        let (transport_code, transport_name) = match transport {
            Transport::Udp => ("0", "UDP"),
            Transport::Tcp => ("1", "TCP"),
            Transport::Tls => ("2", "TLS"),
            _ => return Err(ProvisioningError::Config),
        };
        if !valid_host(&config.sip_host) || config.sip_port == 0 || config.devices.is_empty() {
            return Err(ProvisioningError::Config);
        }
        let mut devices = HashMap::new();
        let mut macs = HashSet::new();
        let mut endpoints = HashSet::new();
        let mut auth_ids = HashSet::new();
        let mut hashes = HashSet::new();
        for entry in &config.devices {
            let mac = normal_mac(&entry.mac).ok_or(ProvisioningError::Mac)?;
            if !macs.insert(mac.clone()) {
                return Err(ProvisioningError::Mac);
            }
            let invalid_endpoint = || ProvisioningError::Endpoint(mac.clone());
            let endpoint = accounts
                .endpoint(&entry.endpoint)
                .ok_or_else(invalid_endpoint)?;
            let ([aor], [auth]) = (endpoint.aors.as_slice(), endpoint.auths.as_slice()) else {
                return Err(invalid_endpoint());
            };
            if accounts.trunk_for_endpoint(&endpoint.id).is_some()
                || accounts.trunk_uses_auth(auth)
                || !endpoints.insert(endpoint.id.clone())
                || !auth_ids.insert(auth.clone())
                || accounts
                    .aor(aor)
                    .is_none_or(|record| record.endpoint != endpoint.id)
            {
                return Err(invalid_endpoint());
            }
            let auth = accounts.auth(auth).ok_or_else(invalid_endpoint)?;
            let label = entry.label.as_deref().unwrap_or(aor);
            if endpoint
                .transport
                .is_some_and(|expected| expected != transport)
                || !valid_sip_user(aor)
                || !valid_sip_user(&auth.username)
                || !valid_text(label, 80)
                || !valid_text(&auth.password, 160)
                || auth.password.chars().any(char::is_whitespace)
                || (matches!(entry.vendor, Vendor::Yealink)
                    && (!valid_cfg_text(label) || !valid_cfg_text(&auth.password)))
            {
                return Err(ProvisioningError::Profile(mac));
            }
            let token = secret(&entry.token_env)
                .filter(|value| valid_token(value))
                .ok_or_else(|| ProvisioningError::Token(mac.clone()))?;
            let token_hash = digest(&token);
            if !hashes.insert(token_hash) {
                return Err(ProvisioningError::Token(mac));
            }
            let filename = match entry.vendor {
                Vendor::Yealink | Vendor::Fanvil => format!("{mac}.cfg"),
                Vendor::Grandstream => format!("cfg{mac}.xml"),
                Vendor::CiscoMpp => format!("{mac}.xml"),
            };
            let (content_type, profile) = render(
                entry.vendor,
                &mac,
                &config.sip_host,
                config.sip_port,
                transport_code,
                transport_name,
                aor,
                &auth.username,
                &auth.password,
                label,
            );
            devices.insert(
                filename.clone(),
                Device {
                    info: DeviceInfo {
                        mac,
                        vendor: entry.vendor,
                        endpoint: endpoint.id,
                        filename,
                    },
                    token_hash,
                    content_type,
                    profile,
                },
            );
        }
        Ok(Self { devices })
    }

    fn checked_profile(&self, filename: &str, headers: &HeaderMap) -> Option<&Device> {
        let device = (filename.len() <= 20)
            .then(|| self.devices.get(&filename.to_ascii_lowercase()))
            .flatten()?;
        let raw = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
        let (scheme, value) = raw.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("basic") || value.len() > 200 {
            return None;
        }
        let decoded = BASE64_STANDARD.decode(value).ok()?;
        let (username, token) = std::str::from_utf8(&decoded).ok()?.split_once(':')?;
        if !username.eq_ignore_ascii_case(&device.info.mac) || !valid_token(token) {
            return None;
        }
        let actual = digest(token);
        crate::auth::constant_time_eq(&actual, &device.token_hash).then_some(device)
    }
}

fn normal_mac(input: &str) -> Option<String> {
    let value = input.replace(['-', ':'], "");
    (value.len() == 12
        && value.bytes().all(|byte| byte.is_ascii_hexdigit())
        && value != "000000000000"
        && !value.eq_ignore_ascii_case("ffffffffffff"))
    .then(|| value.to_ascii_lowercase())
}

fn valid_token(value: &str) -> bool {
    (32..=128).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn valid_host(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 253
        && value.split('.').all(|part| {
            !part.is_empty()
                && part.len() <= 63
                && !part.starts_with('-')
                && !part.ends_with('-')
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}

fn valid_sip_user(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 80
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.' | b'_'))
}

fn valid_text(value: &str, max: usize) -> bool {
    !value.trim().is_empty()
        && value.len() <= max
        && value
            .chars()
            .all(|c| !c.is_control() && !matches!(c, '\u{fffe}' | '\u{ffff}'))
}

fn valid_cfg_text(value: &str) -> bool {
    value.trim() == value
        && value
            .bytes()
            .all(|b| b.is_ascii() && !matches!(b, b'#' | b';' | b'=' | b'\\' | b'"' | b'\''))
}

fn xml(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            _ => output.push(ch),
        }
    }
    output
}

#[allow(clippy::too_many_arguments)]
fn render(
    vendor: Vendor,
    mac: &str,
    host: &str,
    port: u16,
    transport: &str,
    transport_name: &str,
    user: &str,
    auth: &str,
    password: &str,
    label: &str,
) -> (&'static str, String) {
    if matches!(vendor, Vendor::Yealink) {
        return ("text/plain; charset=utf-8", format!("#!version:1.0.0.1\naccount.1.enable = 1\naccount.1.label = {label}\naccount.1.display_name = {label}\naccount.1.user_name = {user}\naccount.1.auth_name = {auth}\naccount.1.password = {password}\naccount.1.sip_server.1.address = {host}\naccount.1.sip_server.1.port = {port}\naccount.1.sip_server.1.transport_type = {transport}\n"));
    }
    let (user, auth, password, label) = (xml(user), xml(auth), xml(password), xml(label));
    let body = match vendor {
        Vendor::Fanvil => format!("<VOIP_CONFIG_FILE><version>2.0002</version><SIP_CONFIG_MODULE><SIP_Line_List><SIP_Line_List_Entry><ID>SIP1</ID><Phone_Number>{user}</Phone_Number><Display_Name>{label}</Display_Name><Register_Addr>{host}</Register_Addr><Register_Port>{port}</Register_Port><Register_User>{auth}</Register_User><Register_Pswd>{password}</Register_Pswd><Enable_Reg>1</Enable_Reg><Transport>{transport}</Transport></SIP_Line_List_Entry></SIP_Line_List></SIP_CONFIG_MODULE></VOIP_CONFIG_FILE>"),
        Vendor::Grandstream => format!("<gs_provision version=\"1\"><mac>{mac}</mac><config version=\"1\"><P271>1</P271><P31>1</P31><P47>{host}:{port}</P47><P130>{transport}</P130><P35>{user}</P35><P36>{auth}</P36><P34>{password}</P34><P3>{label}</P3><P270>{label}</P270></config></gs_provision>"),
        Vendor::CiscoMpp => format!("<flat-profile><Line_Enable_1_>Yes</Line_Enable_1_><Register_1_>Yes</Register_1_><Proxy_1_>{host}:{port}</Proxy_1_><SIP_Transport_1_>{transport_name}</SIP_Transport_1_><User_ID_1_>{user}</User_ID_1_><Use_Auth_ID_1_>Yes</Use_Auth_ID_1_><Auth_ID_1_>{auth}</Auth_ID_1_><Password_1_>{password}</Password_1_><Display_Name_1_>{label}</Display_Name_1_></flat-profile>"),
        Vendor::Yealink => unreachable!(),
    };
    (
        "application/xml; charset=utf-8",
        format!("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n{body}\n"),
    )
}

pub(crate) fn routes() -> Router<WsState> {
    Router::new()
        .route("/provision/:filename", get(profile))
        .route(INVENTORY_PATH, get(inventory))
}

async fn profile(
    State(state): State<WsState>,
    Path(filename): Path<String>,
    headers: HeaderMap,
) -> Response {
    let Some(manager) = &state.provisioning else {
        return protected(StatusCode::NOT_FOUND);
    };
    let Some(device) = manager.checked_profile(&filename, &headers) else {
        return protected((
            StatusCode::UNAUTHORIZED,
            [(
                header::WWW_AUTHENTICATE,
                "Basic realm=\"Rusterisk Provisioning\"",
            )],
        ));
    };
    protected((
        [(header::CONTENT_TYPE, device.content_type)],
        device.profile.clone(),
    ))
}

async fn inventory(State(state): State<WsState>) -> Response {
    let Some(manager) = &state.provisioning else {
        return protected(StatusCode::NOT_FOUND);
    };
    let mut devices: Vec<_> = manager
        .devices
        .values()
        .map(|device| &device.info)
        .collect();
    devices.sort_unstable_by(|left, right| left.mac.cmp(&right.mac));
    protected(Json(devices))
}

fn protected(value: impl IntoResponse) -> Response {
    let mut response = value.into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

#[cfg(test)]
#[path = "provisioning_tests.rs"]
mod tests;
