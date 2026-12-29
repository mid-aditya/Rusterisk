use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

use pbx_license::LicenseManager;

use pbx_core::accounts::{Aor, Auth, Endpoint, EndpointStore};
use pbx_core::registry::Registry;
use pbx_core::CoreError;

use crate::{DrainController, Outbound, SipHandler};

/// In-memory SIP state for an already-selected tenant. The transport must select
/// the tenant before delivering a message and send responses in the same scope.
pub struct TenantSip {
    handler: SipHandler,
}

impl TenantSip {
    pub fn new(
        bind_addr: SocketAddr,
        media_bind_ip: IpAddr,
        advertise_ip: IpAddr,
        accounts: impl IntoIterator<Item = (String, Auth)>,
    ) -> Result<Self, CoreError> {
        let store = EndpointStore::new();
        let mut extensions = HashSet::new();
        let mut auth_ids = HashSet::new();
        let mut auth_users = HashSet::new();
        for (extension, auth) in accounts {
            if extension.is_empty()
                || !extension.bytes().all(|byte| byte.is_ascii_digit())
                || auth.username.trim().is_empty()
                || auth.password.trim().is_empty()
            {
                return Err(CoreError::InvalidConfig(
                    "tenant SIP accounts require a numeric extension and nonempty credentials"
                        .into(),
                ));
            }
            if !extensions.insert(extension.clone())
                || !auth_ids.insert(auth.id.clone())
                || !auth_users.insert(auth.username.clone())
            {
                return Err(CoreError::InvalidConfig(
                    "duplicate tenant SIP extension or authentication identity".into(),
                ));
            }
            let auth_id = auth.id.clone();
            store.add_auth(auth)?;
            store.add_endpoint(
                Endpoint::new(&extension)
                    .with_aor(&extension)
                    .with_auth(auth_id),
            )?;
            store.add_aor(Aor::new(&extension, &extension))?;
        }
        let (registry, _) = Registry::new();
        Ok(Self {
            handler: SipHandler::new(registry, bind_addr, media_bind_ip, advertise_ip)
                .with_accounts(store)
                .require_account_auth(),
        })
    }

    pub fn with_call_policy(
        mut self,
        drain: DrainController,
        license: Arc<LicenseManager>,
    ) -> Self {
        self.handler = self.handler.with_drain(drain).with_license(license);
        self
    }

    pub fn active_calls(&self) -> usize {
        self.handler.active_calls()
    }

    pub fn handle_udp(&self, datagram: &[u8], peer: SocketAddr) -> Vec<Outbound> {
        self.handler.handle(datagram, peer)
    }
}
