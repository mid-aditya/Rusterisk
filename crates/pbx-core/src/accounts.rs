//! PJSIP-style configuration model: Endpoint, AOR, Auth, Identify.

use std::net::{IpAddr, SocketAddr};

use dashmap::DashMap;
use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::model::Transport;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AuthScheme {
    #[serde(alias = "md5", alias = "MD5")]
    Md5,
    #[serde(
        alias = "sha-256",
        alias = "SHA-256",
        alias = "sha256",
        alias = "SHA256"
    )]
    Sha256,
    #[serde(
        alias = "sha-512-256",
        alias = "SHA-512-256",
        alias = "sha512-256",
        alias = "SHA512-256"
    )]
    Sha512_256,
}

impl Default for AuthScheme {
    fn default() -> Self {
        AuthScheme::Md5
    }
}

impl AuthScheme {
    pub fn as_str(&self) -> &'static str {
        match self {
            AuthScheme::Md5 => "MD5",
            AuthScheme::Sha256 => "SHA-256",
            AuthScheme::Sha512_256 => "SHA-512-256",
        }
    }

    pub fn from_token(token: &str) -> Option<Self> {
        match token.trim().to_ascii_uppercase().as_str() {
            "MD5" => Some(AuthScheme::Md5),
            "SHA-256" | "SHA256" => Some(AuthScheme::Sha256),
            "SHA-512-256" | "SHA512-256" => Some(AuthScheme::Sha512_256),
            _ => None,
        }
    }
}

/// Logical SIP endpoint account; references AOR and Auth entries by id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    pub id: String,
    #[serde(default)]
    pub aors: Vec<String>,
    #[serde(default)]
    pub auths: Vec<String>,
    #[serde(default)]
    pub transport: Option<Transport>,
    #[serde(default)]
    pub context: Option<String>,
    #[serde(default)]
    pub caller_id: Option<String>,
    /// Preferred codecs for this endpoint, most preferred first (`ulaw`, `alaw`, `g722`, `opus`).
    #[serde(default)]
    pub codecs: Vec<String>,
}

impl Endpoint {
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            aors: Vec::new(),
            auths: Vec::new(),
            transport: None,
            context: None,
            caller_id: None,
            codecs: Vec::new(),
        }
    }

    pub fn with_aor(mut self, aor: impl Into<String>) -> Self {
        self.aors.push(aor.into());
        self
    }

    pub fn with_auth(mut self, auth: impl Into<String>) -> Self {
        self.auths.push(auth.into());
        self
    }

    pub fn with_transport(mut self, transport: Transport) -> Self {
        self.transport = Some(transport);
        self
    }

    pub fn with_caller_id(mut self, caller_id: impl Into<String>) -> Self {
        self.caller_id = Some(caller_id.into());
        self
    }
}

/// Address-of-record definition bound to an endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Aor {
    pub id: String,
    pub endpoint: String,
    #[serde(default = "default_max_contacts")]
    pub max_contacts: usize,
    #[serde(default)]
    pub remove_existing: bool,
    #[serde(default)]
    pub qualify_frequency: Option<u32>,
}

fn default_max_contacts() -> usize {
    5
}

impl Aor {
    pub fn new(id: impl Into<String>, endpoint: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            endpoint: endpoint.into(),
            max_contacts: default_max_contacts(),
            remove_existing: false,
            qualify_frequency: None,
        }
    }
}

/// Digest authentication credentials for an endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Auth {
    pub id: String,
    pub username: String,
    pub password: String,
    #[serde(default = "default_realm")]
    pub realm: String,
    #[serde(default)]
    pub scheme: AuthScheme,
}

fn default_realm() -> String {
    "*".to_string()
}

impl Auth {
    pub fn new(
        id: impl Into<String>,
        username: impl Into<String>,
        password: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            username: username.into(),
            password: password.into(),
            realm: default_realm(),
            scheme: AuthScheme::Md5,
        }
    }

    pub fn with_realm(mut self, realm: impl Into<String>) -> Self {
        self.realm = realm.into();
        self
    }

    pub fn with_scheme(mut self, scheme: AuthScheme) -> Self {
        self.scheme = scheme;
        self
    }
}

/// Match rule mapping inbound source addresses to an endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identify {
    pub id: String,
    pub endpoint: String,
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub transport: Option<Transport>,
}

impl Identify {
    pub fn new(id: impl Into<String>, endpoint: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            endpoint: endpoint.into(),
            ip: None,
            port: None,
            transport: None,
        }
    }

    pub fn with_ip(mut self, ip: impl Into<String>) -> Self {
        self.ip = Some(ip.into());
        self
    }

    pub fn with_port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    pub fn with_transport(mut self, transport: Transport) -> Self {
        self.transport = Some(transport);
        self
    }

    pub fn matches(&self, addr: SocketAddr, transport: Transport) -> bool {
        if let Some(port) = self.port {
            if addr.port() != port {
                return false;
            }
        }
        if let Some(expected) = self.transport {
            if expected != transport {
                return false;
            }
        }
        match self.ip.as_deref() {
            Some(pattern) => ip_matches(pattern, addr.ip()),
            None => true,
        }
    }
}

fn ip_matches(pattern: &str, ip: IpAddr) -> bool {
    let pattern = pattern.trim();
    if let Some((network, prefix)) = pattern.split_once('/') {
        let Ok(network) = network.parse::<IpAddr>() else {
            return false;
        };
        let Ok(prefix) = prefix.parse::<u32>() else {
            return false;
        };
        match (network, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) => {
                if prefix > 32 {
                    return false;
                }
                if prefix == 0 {
                    return true;
                }
                let mask = u32::MAX << (32 - prefix);
                (u32::from(network) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) => {
                if prefix > 128 {
                    return false;
                }
                if prefix == 0 {
                    return true;
                }
                let mask = u128::MAX << (128 - prefix);
                (u128::from(network) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    } else {
        pattern.parse::<IpAddr>().ok() == Some(ip)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TrunkDirection {
    Inbound,
    Outbound,
    #[default]
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trunk {
    pub id: String,
    pub endpoint: String,
    #[serde(default)]
    pub direction: TrunkDirection,
    #[serde(default)]
    pub targets: Vec<SocketAddr>,
    #[serde(default)]
    pub prefixes: Vec<String>,
    #[serde(default)]
    pub caller_id: Option<String>,
    #[serde(default)]
    pub max_cps: Option<u32>,
    #[serde(default)]
    pub max_concurrent: Option<u32>,
}

impl Trunk {
    pub fn new(id: impl Into<String>, endpoint: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            endpoint: endpoint.into(),
            direction: TrunkDirection::Both,
            targets: Vec::new(),
            prefixes: Vec::new(),
            caller_id: None,
            max_cps: None,
            max_concurrent: None,
        }
    }

    pub fn with_direction(mut self, direction: TrunkDirection) -> Self {
        self.direction = direction;
        self
    }

    pub fn with_target(mut self, target: SocketAddr) -> Self {
        self.targets.push(target);
        self
    }

    pub fn with_prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefixes.push(prefix.into());
        self
    }

    pub fn with_caller_id(mut self, caller_id: impl Into<String>) -> Self {
        self.caller_id = Some(caller_id.into());
        self
    }

    pub fn with_max_cps(mut self, max_cps: u32) -> Self {
        self.max_cps = Some(max_cps);
        self
    }

    pub fn with_max_concurrent(mut self, max_concurrent: u32) -> Self {
        self.max_concurrent = Some(max_concurrent);
        self
    }

    pub fn allows_inbound(&self) -> bool {
        matches!(
            self.direction,
            TrunkDirection::Inbound | TrunkDirection::Both
        )
    }

    pub fn allows_outbound(&self) -> bool {
        matches!(
            self.direction,
            TrunkDirection::Outbound | TrunkDirection::Both
        )
    }
}

#[derive(Debug, Default)]
pub struct EndpointStore {
    endpoints: DashMap<String, Endpoint>,
    aors: DashMap<String, Aor>,
    auths: DashMap<String, Auth>,
    identifies: DashMap<String, Identify>,
    trunks: DashMap<String, Trunk>,
}

impl EndpointStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_endpoint(&self, endpoint: Endpoint) -> Result<(), CoreError> {
        if endpoint.id.trim().is_empty() {
            return Err(CoreError::InvalidConfig("endpoint id is empty".into()));
        }
        if endpoint.codecs.iter().any(|codec| codec.trim().is_empty()) {
            return Err(CoreError::InvalidConfig("endpoint codec is empty".into()));
        }
        if self.endpoints.contains_key(&endpoint.id) {
            return Err(CoreError::EndpointAlreadyRegistered(endpoint.id));
        }
        self.endpoints.insert(endpoint.id.clone(), endpoint);
        Ok(())
    }

    pub fn upsert_endpoint(&self, endpoint: Endpoint) -> Result<(), CoreError> {
        if endpoint.id.trim().is_empty() {
            return Err(CoreError::InvalidConfig("endpoint id is empty".into()));
        }
        if endpoint.codecs.iter().any(|codec| codec.trim().is_empty()) {
            return Err(CoreError::InvalidConfig("endpoint codec is empty".into()));
        }
        self.endpoints.insert(endpoint.id.clone(), endpoint);
        Ok(())
    }

    pub fn add_aor(&self, aor: Aor) -> Result<(), CoreError> {
        if aor.id.trim().is_empty() {
            return Err(CoreError::InvalidConfig("aor id is empty".into()));
        }
        if !self.endpoints.contains_key(&aor.endpoint) {
            return Err(CoreError::EndpointNotFound(aor.endpoint));
        }
        self.aors.insert(aor.id.clone(), aor);
        Ok(())
    }

    pub fn add_auth(&self, auth: Auth) -> Result<(), CoreError> {
        if auth.id.trim().is_empty() {
            return Err(CoreError::InvalidConfig("auth id is empty".into()));
        }
        if auth.username.trim().is_empty() {
            return Err(CoreError::InvalidConfig("auth username is empty".into()));
        }
        self.auths.insert(auth.id.clone(), auth);
        Ok(())
    }

    pub fn add_identify(&self, identify: Identify) -> Result<(), CoreError> {
        if identify.id.trim().is_empty() {
            return Err(CoreError::InvalidConfig("identify id is empty".into()));
        }
        if !self.endpoints.contains_key(&identify.endpoint) {
            return Err(CoreError::EndpointNotFound(identify.endpoint));
        }
        self.identifies.insert(identify.id.clone(), identify);
        Ok(())
    }

    pub fn endpoint(&self, id: &str) -> Option<Endpoint> {
        self.endpoints.get(id).map(|entry| entry.clone())
    }

    pub fn aor(&self, id: &str) -> Option<Aor> {
        self.aors.get(id).map(|entry| entry.clone())
    }

    pub fn auth(&self, id: &str) -> Option<Auth> {
        self.auths.get(id).map(|entry| entry.clone())
    }

    pub fn identify(&self, id: &str) -> Option<Identify> {
        self.identifies.get(id).map(|entry| entry.clone())
    }

    pub fn endpoint_for_aor(&self, aor_id: &str) -> Option<Endpoint> {
        let endpoint_id = self.aors.get(aor_id)?.endpoint.clone();
        self.endpoint(&endpoint_id)
    }

    pub fn auths_for_endpoint(&self, endpoint_id: &str) -> Vec<Auth> {
        let Some(endpoint) = self.endpoints.get(endpoint_id) else {
            return Vec::new();
        };
        let ids = endpoint.auths.clone();
        ids.iter().filter_map(|id| self.auth(id)).collect()
    }

    pub fn auth_for_username(&self, username: &str) -> Option<Auth> {
        self.auths
            .iter()
            .find(|entry| entry.value().username == username)
            .map(|entry| entry.value().clone())
    }

    pub fn identify_endpoint(&self, addr: SocketAddr, transport: Transport) -> Option<Endpoint> {
        let endpoint_id = self
            .identifies
            .iter()
            .find(|entry| entry.value().matches(addr, transport))
            .map(|entry| entry.value().endpoint.clone())?;
        self.endpoint(&endpoint_id)
    }

    pub fn add_trunk(&self, trunk: Trunk) -> Result<(), CoreError> {
        if trunk.id.trim().is_empty() {
            return Err(CoreError::InvalidConfig("trunk id is empty".into()));
        }
        if self.trunks.contains_key(&trunk.id) {
            return Err(CoreError::InvalidConfig(format!(
                "trunk `{}` already exists",
                trunk.id
            )));
        }
        if !self.endpoints.contains_key(&trunk.endpoint) {
            return Err(CoreError::EndpointNotFound(trunk.endpoint));
        }
        if trunk.allows_outbound() && trunk.targets.is_empty() {
            return Err(CoreError::InvalidConfig(format!(
                "outbound trunk `{}` has no targets",
                trunk.id
            )));
        }
        self.trunks.insert(trunk.id.clone(), trunk);
        Ok(())
    }

    pub fn trunk(&self, id: &str) -> Option<Trunk> {
        self.trunks.get(id).map(|entry| entry.clone())
    }

    pub fn trunk_for_endpoint(&self, endpoint_id: &str) -> Option<Trunk> {
        self.trunks
            .iter()
            .find(|entry| entry.value().endpoint == endpoint_id && entry.value().allows_inbound())
            .map(|entry| entry.value().clone())
    }

    pub fn trunk_uses_auth(&self, auth_id: &str) -> bool {
        self.trunks.iter().any(|trunk| {
            self.endpoints
                .get(&trunk.endpoint)
                .is_some_and(|endpoint| endpoint.auths.iter().any(|id| id == auth_id))
        })
    }

    pub fn trunk_for_number(&self, dialed: &str) -> Option<Trunk> {
        let mut best: Option<(usize, Trunk)> = None;
        for entry in self.trunks.iter() {
            let trunk = entry.value();
            if !trunk.allows_outbound() || trunk.targets.is_empty() {
                continue;
            }
            let matches = trunk.prefixes.is_empty()
                || trunk
                    .prefixes
                    .iter()
                    .any(|prefix| dialed.starts_with(prefix.as_str()));
            if !matches {
                continue;
            }
            let prefix_len = trunk
                .prefixes
                .iter()
                .filter(|prefix| dialed.starts_with(prefix.as_str()))
                .map(String::len)
                .max()
                .unwrap_or(0);
            let replace = match &best {
                None => true,
                Some((best_len, _)) => prefix_len > *best_len,
            };
            if replace {
                best = Some((prefix_len, trunk.clone()));
            }
        }
        best.map(|(_, trunk)| trunk)
    }

    pub fn endpoint_count(&self) -> usize {
        self.endpoints.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_scheme_tokens_and_defaults() {
        assert_eq!(AuthScheme::default(), AuthScheme::Md5);
        assert_eq!(AuthScheme::from_token("md5"), Some(AuthScheme::Md5));
        assert_eq!(AuthScheme::from_token("SHA-256"), Some(AuthScheme::Sha256));
        assert_eq!(
            AuthScheme::from_token("sha512-256"),
            Some(AuthScheme::Sha512_256)
        );
        assert_eq!(AuthScheme::from_token("bogus"), None);
        assert_eq!(AuthScheme::Sha256.as_str(), "SHA-256");
        let auth = Auth::new("a1", "alice", "secret");
        assert_eq!(auth.realm, "*");
        assert_eq!(auth.scheme, AuthScheme::Md5);
    }

    #[test]
    fn identify_matches_ip_cidr_port_and_transport() {
        let addr = SocketAddr::from(([192, 168, 1, 20], 5060));
        let rule = Identify::new("id1", "ep1")
            .with_ip("192.168.1.0/24")
            .with_transport(Transport::Udp);
        assert!(rule.matches(addr, Transport::Udp));
        assert!(!rule.matches(addr, Transport::Tcp));
        assert!(!rule.matches(SocketAddr::from(([192, 168, 2, 20], 5060)), Transport::Udp));
        assert!(Identify::new("id2", "ep1")
            .with_ip("192.168.1.20")
            .matches(addr, Transport::Tcp));
        assert!(Identify::new("id3", "ep1")
            .with_ip("192.168.1.0/24")
            .with_port(5060)
            .matches(addr, Transport::Udp));
        assert!(!Identify::new("id4", "ep1")
            .with_port(5070)
            .matches(addr, Transport::Udp));
        assert!(!Identify::new("id5", "ep1")
            .with_ip("not-an-ip")
            .matches(addr, Transport::Udp));
    }

    #[test]
    fn store_resolves_aor_endpoint_and_auths() {
        let store = EndpointStore::new();
        store
            .add_auth(Auth::new("auth1001", "1001", "secret").with_realm("pbx.local"))
            .unwrap();
        store
            .add_endpoint(
                Endpoint::new("ep1001")
                    .with_aor("1001")
                    .with_auth("auth1001"),
            )
            .unwrap();
        store.add_aor(Aor::new("1001", "ep1001")).unwrap();

        let endpoint = store.endpoint_for_aor("1001").expect("endpoint via aor");
        assert_eq!(endpoint.id, "ep1001");
        let auths = store.auths_for_endpoint("ep1001");
        assert_eq!(auths.len(), 1);
        assert_eq!(auths[0].realm, "pbx.local");
        assert_eq!(store.auth_for_username("1001").unwrap().id, "auth1001");
        assert!(store.auth_for_username("missing").is_none());
        assert!(matches!(
            store.add_endpoint(Endpoint::new("ep1001")),
            Err(CoreError::EndpointAlreadyRegistered(_))
        ));
        assert!(matches!(
            store.add_aor(Aor::new("1002", "missing-endpoint")),
            Err(CoreError::EndpointNotFound(_))
        ));
    }

    #[test]
    fn store_identifies_source_address_to_endpoint() {
        let store = EndpointStore::new();
        store.add_endpoint(Endpoint::new("trunk1")).unwrap();
        store
            .add_identify(
                Identify::new("id-trunk", "trunk1")
                    .with_ip("10.0.0.0/8")
                    .with_transport(Transport::Udp),
            )
            .unwrap();
        let matched = store
            .identify_endpoint(SocketAddr::from(([10, 1, 2, 3], 5060)), Transport::Udp)
            .expect("identify match");
        assert_eq!(matched.id, "trunk1");
        assert!(store
            .identify_endpoint(SocketAddr::from(([10, 1, 2, 3], 5060)), Transport::Tcp)
            .is_none());
        assert!(store
            .identify_endpoint(SocketAddr::from(([192, 168, 1, 1], 5060)), Transport::Udp)
            .is_none());
    }

    #[test]
    fn store_validates_and_routes_trunks_by_prefix() {
        let store = EndpointStore::new();
        store.add_endpoint(Endpoint::new("ep-trunk")).unwrap();
        let target = SocketAddr::from(([10, 0, 0, 1], 5060));
        let trunk = Trunk::new("carrier", "ep-trunk")
            .with_target(target)
            .with_prefix("1")
            .with_max_cps(5)
            .with_max_concurrent(10);
        store.add_trunk(trunk.clone()).unwrap();
        assert_eq!(store.trunk("carrier"), Some(trunk.clone()));
        assert_eq!(
            store.trunk_for_endpoint("ep-trunk").map(|trunk| trunk.id),
            Some("carrier".to_string())
        );
        assert_eq!(
            store.trunk_for_number("18005550100").map(|trunk| trunk.id),
            Some("carrier".to_string())
        );
        assert!(store.trunk_for_number("2001").is_none());

        store
            .add_trunk(
                Trunk::new("specific", "ep-trunk")
                    .with_target(SocketAddr::from(([10, 0, 0, 2], 5060)))
                    .with_prefix("1800"),
            )
            .unwrap();
        assert_eq!(
            store.trunk_for_number("18005550100").map(|trunk| trunk.id),
            Some("specific".to_string())
        );

        assert!(matches!(
            store.add_trunk(Trunk::new("bad", "missing")),
            Err(CoreError::EndpointNotFound(_))
        ));
        assert!(matches!(
            store.add_trunk(Trunk::new("no-targets", "ep-trunk")),
            Err(CoreError::InvalidConfig(_))
        ));
        assert!(matches!(
            store.add_trunk(trunk),
            Err(CoreError::InvalidConfig(_))
        ));
    }
}
