use std::collections::HashSet;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context};
use pbx_api::Tenancy;
use pbx_core::{Auth, AuthScheme};
use pbx_license::LicenseManager;
use pbx_sip::message::response_to;
use pbx_sip::tenant::TenantSip;
use pbx_sip::{
    cseq_method, parse_message, DrainController, Method, Outbound, TransactionLayer, UdpTransport,
};
use serde::Deserialize;
use tracing::{info, warn};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantConfig {
    pub id: String,
    pub bind: SocketAddr,
    pub account: Vec<AccountConfig>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    pub extension: String,
    pub password_env: String,
}

#[derive(Default)]
pub struct TenantListeners {
    listeners: Vec<(Arc<TenantSip>, tokio::task::JoinHandle<()>)>,
}

impl TenantListeners {
    pub async fn start(
        configs: &[TenantConfig],
        tenancy: Option<&Tenancy>,
        drain: DrainController,
        license: Arc<LicenseManager>,
    ) -> anyhow::Result<Self> {
        if configs.is_empty() {
            return Ok(Self::default());
        }
        let tenancy = tenancy.context("SIP lab tenants require [tenancy]")?;
        let evaluation = license.evaluation(SystemTime::now());
        if evaluation.enforce && evaluation.limits.max_concurrent_calls.is_some() {
            bail!("SIP lab tenants do not support a shared license call limit");
        }

        let mut ids = HashSet::new();
        let mut binds = HashSet::new();
        let mut passwords = HashSet::new();
        let mut prepared = Vec::with_capacity(configs.len());
        for cfg in configs {
            if !ids.insert(&cfg.id) || !tenancy.contains_tenant(&cfg.id).await? {
                bail!(
                    "SIP lab tenant '{}' must exist in the console and appear only once",
                    cfg.id
                );
            }
            if !cfg.bind.ip().is_loopback() || cfg.bind.port() == 0 || !binds.insert(cfg.bind) {
                bail!(
                    "SIP lab tenant '{}' requires a unique loopback IP and port",
                    cfg.id
                );
            }
            if cfg.account.is_empty() {
                bail!("SIP lab tenant '{}' requires at least one account", cfg.id);
            }
            let mut accounts = Vec::with_capacity(cfg.account.len());
            for account in &cfg.account {
                let password = std::env::var(&account.password_env)
                    .ok()
                    .filter(|value| value.len() >= 16 && !value.chars().any(char::is_whitespace))
                    .with_context(|| format!("SIP lab tenant '{}' requires a password of at least 16 non-whitespace characters in {}", cfg.id, account.password_env))?;
                if !passwords.insert(password.clone()) {
                    bail!("SIP lab accounts must not reuse passwords");
                }
                let extension = &account.extension;
                let auth = Auth::new(extension, extension, password)
                    .with_scheme(AuthScheme::Sha256)
                    .with_realm(format!("sip-lab-{}", cfg.id));
                accounts.push((extension.clone(), auth));
            }
            let handler = Arc::new(
                TenantSip::new(cfg.bind, cfg.bind.ip(), cfg.bind.ip(), accounts)?
                    .with_call_policy(drain.clone(), license.clone()),
            );
            let socket = UdpTransport::bind(cfg.bind).await.with_context(|| {
                format!("cannot bind SIP lab tenant '{}' on {}", cfg.id, cfg.bind)
            })?;
            prepared.push((&cfg.id, cfg.bind, handler, socket));
        }

        let listeners = prepared
            .into_iter()
            .map(|(id, bind, handler, socket)| {
                info!(tenant = %id, %bind, "SIP signaling lab listener started");
                let task = tokio::spawn(serve(socket, handler.clone()));
                (handler, task)
            })
            .collect();
        Ok(Self { listeners })
    }

    pub fn active_calls(&self) -> usize {
        self.listeners
            .iter()
            .map(|(handler, _)| handler.active_calls())
            .sum()
    }
}

impl Drop for TenantListeners {
    fn drop(&mut self) {
        for (_, task) in &self.listeners {
            task.abort();
        }
    }
}

async fn serve(socket: UdpTransport, handler: Arc<TenantSip>) {
    let mut transactions = TransactionLayer::new();
    let mut tick = tokio::time::interval(Duration::from_millis(100));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        let outbound = tokio::select! {
            _ = tick.tick() => transactions.tick(Instant::now()).outbound,
            packet = socket.recv() => {
                let (data, peer) = match packet {
                    Ok(packet) => packet,
                    Err(error) => {
                        warn!(%error, "SIP lab listener stopped");
                        return;
                    }
                };
                if !peer.ip().is_loopback() {
                    continue;
                }
                let Ok(message) = parse_message(&data) else { continue };
                let method = if message.is_request() { message.method().cloned() } else { cseq_method(&message) };
                if !message.body.is_empty() {
                    if message.is_request() && method == Some(Method::Invite) {
                        let response = response_to(&message, 488, "Not Acceptable Here");
                        let _ = socket.send(&response.into_bytes(), peer).await;
                    }
                    continue;
                }
                if !matches!(method, Some(Method::Register | Method::Invite | Method::Options | Method::Ack | Method::Bye | Method::Cancel)) {
                    continue;
                }
                let received = transactions.receive(&data, peer, Instant::now());
                let mut outbound = received.outbound;
                if let Some(bytes) = received.deliver {
                    outbound.extend(transactions.send(handler.handle_udp(&bytes, peer), Instant::now()));
                }
                outbound
            }
        };
        for message in outbound {
            let Outbound { bytes, addr } = message;
            if addr.ip().is_loopback() {
                let _ = socket.send(&bytes, addr).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pbx_sip::message::new_branch;
    use pbx_sip::{cseq_method, SipMessage};
    use sha2::{Digest, Sha256};
    use tokio::net::UdpSocket;

    #[tokio::test]
    async fn sip_lab_keeps_identical_transactions_on_their_own_listener() {
        async fn listener(realm: &str) -> (SocketAddr, tokio::task::JoinHandle<()>) {
            let socket = UdpTransport::bind("127.0.0.1:0".parse().unwrap())
                .await
                .unwrap();
            let addr = socket.local_addr().unwrap();
            let handler = TenantSip::new(
                addr,
                addr.ip(),
                addr.ip(),
                ["1001", "1002"].map(|extension| {
                    (
                        extension.to_string(),
                        Auth::new(
                            extension,
                            extension,
                            format!("{realm}-{extension}-test-only"),
                        )
                        .with_realm(realm)
                        .with_scheme(AuthScheme::Sha256),
                    )
                }),
            )
            .unwrap();
            (addr, tokio::spawn(serve(socket, Arc::new(handler))))
        }

        async fn exchange(client: &UdpSocket, addr: SocketAddr, message: SipMessage) -> SipMessage {
            client.send_to(&message.into_bytes(), addr).await.unwrap();
            receive(client, addr).await
        }

        async fn receive(client: &UdpSocket, addr: SocketAddr) -> SipMessage {
            let mut buffer = [0; 2048];
            let (size, source) =
                tokio::time::timeout(Duration::from_secs(2), client.recv_from(&mut buffer))
                    .await
                    .unwrap()
                    .unwrap();
            assert_eq!(source, addr);
            parse_message(&buffer[..size]).unwrap()
        }

        async fn authenticate(
            client: &UdpSocket,
            addr: SocketAddr,
            mut request: SipMessage,
            extension: &str,
            password: &str,
        ) -> SipMessage {
            let challenge = exchange(client, addr, request.clone()).await;
            assert_eq!(challenge.status_code(), Some(401));
            let challenge =
                pbx_sip::digest::parse_challenge(challenge.header("WWW-Authenticate").unwrap())
                    .unwrap();
            let method = request.method().unwrap().as_str();
            let uri = request.request_uri().unwrap();
            let ha1 = format!(
                "{:x}",
                Sha256::digest(format!("{extension}:{}:{password}", challenge.realm))
            );
            let ha2 = format!("{:x}", Sha256::digest(format!("{method}:{uri}")));
            let response = format!(
                "{:x}",
                Sha256::digest(format!(
                    "{ha1}:{}:00000001:lab-test:auth:{ha2}",
                    challenge.nonce
                ))
            );
            let authorization = format!(
                "Digest username=\"{extension}\", realm=\"{}\", nonce=\"{}\", uri=\"{uri}\", response=\"{response}\", algorithm=SHA-256, qop=auth, nc=00000001, cnonce=\"lab-test\"",
                challenge.realm, challenge.nonce,
            );
            request.set_header("CSeq", &format!("2 {method}"));
            request.set_header("Via", &via(client));
            request.set_header("Authorization", &authorization);
            exchange(client, addr, request).await
        }

        fn via(client: &UdpSocket) -> String {
            format!(
                "SIP/2.0/UDP {};branch={}",
                client.local_addr().unwrap(),
                new_branch()
            )
        }

        fn registration(template: &SipMessage, client: &UdpSocket) -> SipMessage {
            let mut registration = template.clone();
            registration.set_header("Via", &via(client));
            registration.set_header(
                "Contact",
                &format!("<sip:1001@{}>", client.local_addr().unwrap()),
            );
            registration
        }

        let (a, task_a) = listener("lab-a").await;
        let (b, task_b) = listener("lab-b").await;
        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let from = client.local_addr().unwrap();
        let mut request = SipMessage::new_request(Method::Register, "sip:localhost");
        request.set_header("Via", &format!("SIP/2.0/UDP {from};branch=z9hG4bK-shared"));
        request.set_header("From", "<sip:1001@localhost>;tag=shared");
        request.set_header("To", "<sip:1001@localhost>");
        request.set_header("Call-ID", "same-call-id");
        request.set_header("CSeq", "1 REGISTER");
        for (addr, realm) in [(a, "lab-a"), (b, "lab-b"), (a, "lab-a")] {
            let response = exchange(&client, addr, request.clone()).await;
            assert_eq!(response.status_code(), Some(401));
            let challenge =
                pbx_sip::digest::parse_challenge(response.header("WWW-Authenticate").unwrap())
                    .unwrap();
            assert_eq!(challenge.realm, realm);
        }

        let phone_a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let phone_b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let rejected = authenticate(
            &phone_b,
            b,
            registration(&request, &phone_b),
            "1001",
            "lab-a-1001-test-only",
        )
        .await;
        assert_eq!(rejected.status_code(), Some(401));
        for (addr, phone, password) in [
            (a, &phone_a, "lab-a-1001-test-only"),
            (b, &phone_b, "lab-b-1001-test-only"),
        ] {
            let registered =
                authenticate(phone, addr, registration(&request, phone), "1001", password).await;
            assert_eq!(registered.status_code(), Some(200));
        }

        let mut invite = SipMessage::new_request(Method::Invite, "sip:1001@localhost");
        invite.headers = request.headers;
        invite.set_header("Via", &via(&client));
        invite.set_header("From", "<sip:1002@localhost>;tag=shared-invite");
        invite.set_header("CSeq", "1 INVITE");
        for (addr, phone, password) in [
            (a, &phone_a, "lab-a-1002-test-only"),
            (b, &phone_b, "lab-b-1002-test-only"),
        ] {
            let trying = authenticate(&client, addr, invite.clone(), "1002", password).await;
            assert_eq!(trying.status_code(), Some(100));
            let delivered = receive(phone, addr).await;
            assert_eq!(delivered.method(), Some(&Method::Invite));
            assert_eq!(delivered.header("Call-ID"), Some("same-call-id"));
        }

        invite.set_header("Via", &via(&client));
        invite.set_header("Content-Type", "application/sdp");
        invite.body = b"v=0\r\n".to_vec();
        let response = exchange(&client, a, invite).await;
        assert_eq!(response.status_code(), Some(488));
        assert_eq!(cseq_method(&response), Some(Method::Invite));
        task_a.abort();
        task_b.abort();
    }
}
