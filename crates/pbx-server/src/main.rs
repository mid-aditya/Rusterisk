use std::sync::Arc;
use std::time::Duration;

use tracing::{debug, info, warn};

use pbx_core::registry::Registry;
use pbx_core::EndpointStore;
use pbx_sip::{SecurityPolicy, SipHandler, TransactionLayer, UdpTransport};

mod config;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn main() -> Result<(), BoxError> {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();

    let config = config::Config::load()?;
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(run(config))
}

async fn run(config: config::Config) -> Result<(), BoxError> {
    let bind: std::net::SocketAddr = config.sip.bind.parse()?;

    let transport = UdpTransport::bind(bind).await?;
    let local = transport.local_addr()?;
    info!(local = %local, "Rusterisk SIP listening");

    let (registry, mut events) = Registry::new();
    let media_bind_ip = config.media.bind.parse()?;
    let advertise_ip = config.media.advertise_ip.parse()?;

    let accounts = EndpointStore::new();
    for endpoint in &config.endpoints {
        accounts.add_endpoint(endpoint.clone())?;
    }
    for auth in &config.auths {
        accounts.add_auth(auth.clone())?;
    }
    for aor in &config.aors {
        accounts.add_aor(aor.clone())?;
    }
    for identify in &config.identifies {
        accounts.add_identify(identify.clone())?;
    }
    for trunk in &config.trunks {
        accounts.add_trunk(trunk.clone())?;
    }

    let mut security = SecurityPolicy::new();
    for rule in &config.security.acl {
        security = security.rule(rule)?;
    }
    match (
        config.security.rate_limit_burst,
        config.security.rate_limit_refill_per_second,
    ) {
        (Some(burst), Some(refill)) => {
            security = security.with_rate_limit(burst, refill);
        }
        (Some(_), None) => {
            return Err(anyhow::anyhow!(
                "security.rate_limit_refill_per_second is required when rate_limit_burst is set"
            )
            .into());
        }
        (None, Some(_)) => {
            return Err(anyhow::anyhow!(
                "security.rate_limit_burst is required when rate_limit_refill_per_second is set"
            )
            .into());
        }
        (None, None) => {}
    }
    if let Some(max_failures) = config.security.fail2ban_max_failures {
        security = security.with_fail2ban(
            max_failures,
            Duration::from_secs(config.security.fail2ban_window_secs),
            Duration::from_secs(config.security.fail2ban_ban_secs),
        );
    }
    let handler = Arc::new(
        SipHandler::new(registry, local, media_bind_ip, advertise_ip)
            .with_accounts(accounts)
            .with_security(security),
    );

    // Log core events (registrations, call lifecycle) on the event bus.
    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            info!(?event, "core event");
        }
    });

    let mut transactions = TransactionLayer::new();

    loop {
        let timer_deadline = transactions
            .next_deadline()
            .map(tokio::time::Instant::from_std);
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("graceful shutdown");
                break;
            }
            _ = async move {
                match timer_deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                let tick = transactions.tick(std::time::Instant::now());
                for timed_out in tick.timed_out {
                    debug!(?timed_out, "SIP transaction timed out");
                }
                for outbound in tick.outbound {
                    if let Err(e) = transport.send(&outbound.bytes, outbound.addr).await {
                        warn!(error = %e, addr = %outbound.addr, "send failed");
                    }
                }
            }
            res = transport.recv() => {
                let (data, peer) = match res {
                    Ok(v) => v,
                    Err(e) => {
                        warn!(error = %e, "recv failed");
                        continue;
                    }
                };
                let now = std::time::Instant::now();
                let received = transactions.receive(&data, peer, now);
                for outbound in received.outbound {
                    if let Err(e) = transport.send(&outbound.bytes, outbound.addr).await {
                        warn!(error = %e, addr = %outbound.addr, "send failed");
                    }
                }
                let Some(deliver) = received.deliver else {
                    continue;
                };
                let handler_out = handler.handle_with_media(&deliver, peer).await;
                let send_now = std::time::Instant::now();
                for outbound in transactions.send(handler_out, send_now) {
                    if let Err(e) = transport.send(&outbound.bytes, outbound.addr).await {
                        warn!(error = %e, addr = %outbound.addr, "send failed");
                    }
                }
            }
        }
    }

    Ok(())
}
