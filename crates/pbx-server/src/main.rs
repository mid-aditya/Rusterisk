use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tracing::{debug, info, warn};

use pbx_acd::{
    AcEngine, Agent, AgentConfig, AgentId, AgentSkills, AgentState, CallQueue, CdrBatch, MohConfig,
    MusicOnHold, QueueConfig, QueueId, Store,
};
use pbx_ai_bridge::{
    AiBridge, AudioConfig as AiAudioConfig, SessionConfig as AiSessionConfig, SttClient, SttConfig,
    SttProvider, TtsClient, TtsConfig, TtsProvider,
};
use pbx_api::{
    AuthConfig, AuthManager, CallController, MetricsConfig as ApiMetricsConfig, MetricsExporter,
    Role, Telemetry, UserConfig, WebhookConfig, WebhookEndpoint, WebhookManager,
    WsConfig as ApiWsConfig, WsServer,
};
use pbx_core::registry::Registry;
use pbx_core::EndpointStore;
use pbx_dialplan::Parser;
use pbx_license::LicenseStatus;
use pbx_media::turn::TurnServer;
use pbx_media::webrtc::{SfuEvent, WebRtcSfu};
use pbx_media::CaptureManager;
use pbx_sip::{
    DialplanOptions, DrainController, InboundMessage, Outbound, SecurityPolicy, SipHandler,
    TransactionLayer, TransportHub, TransportHubConfig, WebhookRouter, WebhookRouterConfig,
};

mod backup;
mod capture_bus;
mod cli;
mod cluster;
mod config;
mod drain;
mod license;
mod logging;
mod observability;
mod storage_bus;
mod tenant_sip_lab;
mod transcribe;
mod voicemail_worker;
mod webhook_bus;
mod ws_bus;

use storage_bus::{load_endpoints, load_registrations, spawn_storage_pump, StorageWriter};
use webhook_bus::{spawn_event_pump, WebhookDispatcher};

type BoxError = Box<dyn std::error::Error + Send + Sync>;

fn main() -> Result<(), BoxError> {
    let command = match cli::parse_args(std::env::args().skip(1)) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("{error}\n\n{}", cli::HELP);
            std::process::exit(2);
        }
    };
    match command {
        cli::Command::Help => {
            println!("{}", cli::HELP);
            return Ok(());
        }
        cli::Command::Version => {
            println!("{}", cli::version_line());
            return Ok(());
        }
        cli::Command::Backup { config, out } => {
            let runtime = tokio::runtime::Runtime::new()?;
            return runtime.block_on(run_backup(config.as_deref(), &out));
        }
        cli::Command::Restore { config, from } => {
            let runtime = tokio::runtime::Runtime::new()?;
            return runtime.block_on(run_restore(config.as_deref(), &from));
        }
        cli::Command::Transcribe {
            config,
            file,
            call_id,
        } => {
            let runtime = tokio::runtime::Runtime::new()?;
            return runtime.block_on(run_transcribe(config.as_deref(), &file, call_id.as_deref()));
        }
        cli::Command::LicenseKeygen { out } => {
            return run_license_keygen(out.as_deref());
        }
        cli::Command::LicenseSign {
            key,
            customer,
            edition,
            license_id,
            days,
            expires_at,
            perpetual,
            not_before,
            features,
            max_calls,
            max_endpoints,
            max_tenants,
            out,
        } => {
            return run_license_sign(
                key.as_deref(),
                &customer,
                edition.as_deref(),
                license_id.as_deref(),
                days,
                expires_at,
                perpetual,
                not_before,
                &features,
                max_calls,
                max_endpoints,
                max_tenants,
                out.as_deref(),
            );
        }
        cli::Command::LicenseVerify {
            config,
            token,
            file,
            public_key,
        } => {
            return run_license_verify(
                config.as_deref(),
                token.as_deref(),
                file.as_deref(),
                public_key.as_deref(),
            );
        }
        cli::Command::LicenseStatus { config } => {
            return run_license_status(config.as_deref());
        }
        cli::Command::LicenseActivate {
            config,
            file,
            public_key,
            out,
        } => {
            return run_license_activate(
                config.as_deref(),
                &file,
                public_key.as_deref(),
                out.as_deref(),
            );
        }
        cli::Command::Run => {}
    }
    let config = config::Config::load()?;
    logging::init_logging(&config.logging.format, &config.logging.level)?;
    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(run(config))
}

fn load_cli_config(arg: Option<&str>) -> Result<(PathBuf, config::Config), BoxError> {
    let path = match arg {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(
            std::env::var("RUSTERISK_CONFIG").unwrap_or_else(|_| "config.toml".to_string()),
        ),
    };
    if !path.is_file() {
        return Err(anyhow::anyhow!("config file not found: {}", path.display()).into());
    }
    let config = config::Config::load_from(&path)?;
    Ok((path, config))
}

async fn run_backup(config_arg: Option<&str>, out: &str) -> Result<(), BoxError> {
    let (config_path, config) = load_cli_config(config_arg)?;
    let summary =
        backup::create_backup(&config, Some(&config_path), std::path::Path::new(out)).await?;
    println!(
        "Backup created at {} ({} files, database={}, recordings={})",
        summary.directory.display(),
        summary.files,
        summary.database,
        summary.recordings
    );
    Ok(())
}

async fn run_restore(config_arg: Option<&str>, from: &str) -> Result<(), BoxError> {
    let (_config_path, config) = load_cli_config(config_arg)?;
    let summary = backup::restore_backup(&config, std::path::Path::new(from)).await?;
    println!(
        "Restore complete from {} (database={}, recordings={}, files={})",
        from, summary.database, summary.recordings, summary.files
    );
    Ok(())
}

async fn run_transcribe(
    config_arg: Option<&str>,
    file: &str,
    call_id: Option<&str>,
) -> Result<(), BoxError> {
    let (_config_path, config) = load_cli_config(config_arg)?;
    let result = transcribe::transcribe_file(&config, std::path::Path::new(file), call_id).await?;
    println!("{}", result.text);
    if result.persisted {
        eprintln!(
            "persisted transcript {} for call {}",
            result
                .transcript_id
                .map(|id| id.to_string())
                .unwrap_or_default(),
            result.call_id
        );
    }
    Ok(())
}

fn run_license_keygen(out: Option<&str>) -> Result<(), BoxError> {
    let keypair = pbx_license::LicenseKeypair::generate()?;
    let payload = serde_json::json!({
        "private_key": keypair.seed_hex(),
        "public_key": keypair.public_key_hex(),
    });
    let text = serde_json::to_string_pretty(&payload)?;
    match out {
        Some(path) => {
            std::fs::write(path, format!("{text}\n"))?;
            println!("license keypair written to {path}");
        }
        None => println!("{text}"),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn run_license_sign(
    key: Option<&str>,
    customer: &str,
    edition: Option<&str>,
    license_id: Option<&str>,
    days: Option<i64>,
    expires_at: Option<i64>,
    perpetual: bool,
    not_before: Option<i64>,
    features: &[String],
    max_calls: Option<u32>,
    max_endpoints: Option<u32>,
    max_tenants: Option<u32>,
    out: Option<&str>,
) -> Result<(), BoxError> {
    let key_hex = key
        .map(str::to_string)
        .or_else(|| std::env::var("RUSTERISK_LICENSE_PRIVATE_KEY").ok())
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| {
            anyhow::anyhow!("license sign requires --key <hex> or RUSTERISK_LICENSE_PRIVATE_KEY")
        })?;
    let keypair = pbx_license::LicenseKeypair::from_seed_hex(&key_hex)?;
    let issued_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_secs() as i64;
    let expires_at = if perpetual {
        None
    } else if let Some(expires_at) = expires_at {
        Some(expires_at)
    } else {
        Some(issued_at + days.unwrap_or(0) * 86_400)
    };
    let mut claims = pbx_license::LicenseClaims::new(
        license_id
            .map(str::to_string)
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string()),
        customer,
        issued_at,
        expires_at,
    );
    claims.edition = edition.unwrap_or("standard").to_string();
    claims.not_before = not_before;
    claims.features = features.to_vec();
    claims.limits = pbx_license::LicenseLimits {
        max_concurrent_calls: max_calls,
        max_endpoints,
        max_tenants,
    };
    let token = keypair.sign(&claims)?;
    match out {
        Some(path) => {
            pbx_license::save_token_file(std::path::Path::new(path), &token)?;
            println!(
                "signed license {} for {} ({}) written to {}",
                claims.license_id, claims.customer, claims.edition, path
            );
        }
        None => println!("{token}"),
    }
    Ok(())
}

fn run_license_verify(
    config_arg: Option<&str>,
    token_arg: Option<&str>,
    file_arg: Option<&str>,
    public_key_arg: Option<&str>,
) -> Result<(), BoxError> {
    let config = match config_arg {
        Some(path) => Some(config::Config::load_from(std::path::Path::new(path))?),
        None => None,
    };
    let default_license = config::LicenseConfig::default();
    let license_config = config
        .as_ref()
        .map(|config| &config.license)
        .unwrap_or(&default_license);
    let public_key_hex = license::resolve_public_key(public_key_arg, license_config)?;
    let token = if let Some(token) = token_arg.map(str::trim).filter(|token| !token.is_empty()) {
        token.to_string()
    } else if let Some(file) = file_arg.map(str::trim).filter(|file| !file.is_empty()) {
        pbx_license::load_token_file(std::path::Path::new(file))?
    } else {
        license::resolve_token(license_config)?.ok_or_else(|| {
            anyhow::anyhow!(
                "license verify requires --token, --file or a configured [license] token/file"
            )
        })?
    };
    let claims = license::verify_token_with_public_key(&token, &public_key_hex)?;
    println!("{}", serde_json::to_string_pretty(&claims)?);
    Ok(())
}

fn run_license_status(config_arg: Option<&str>) -> Result<(), BoxError> {
    let (_path, config) = load_cli_config(config_arg)?;
    let manager =
        license::evaluate_without_recording(&config.license, std::time::SystemTime::now())?;
    let evaluation = manager.evaluation(std::time::SystemTime::now());
    println!("{}", serde_json::to_string_pretty(&evaluation)?);
    Ok(())
}

fn run_license_activate(
    config_arg: Option<&str>,
    file: &str,
    public_key_arg: Option<&str>,
    out_arg: Option<&str>,
) -> Result<(), BoxError> {
    let (_path, config) = load_cli_config(config_arg)?;
    let public_key_hex = license::resolve_public_key(public_key_arg, &config.license)?;
    let destination = license::default_destination(&config.license, out_arg).ok_or_else(|| {
        anyhow::anyhow!("no destination: set [license] file in config or pass --out <path>")
    })?;
    let claims = license::activate(std::path::Path::new(file), &public_key_hex, &destination)?;
    println!(
        "activated license {} for {} (edition {}, expires_at {:?}) at {}",
        claims.license_id,
        claims.customer,
        claims.edition,
        claims.expires_at,
        destination.display()
    );
    Ok(())
}

async fn run(config: config::Config) -> Result<(), BoxError> {
    let tenancy = if let Some(tenancy) = &config.tenancy {
        if !config.ws.enabled
            || (config.ws.users.is_empty()
                && config.ws.ldap.is_none()
                && config.ws.oidc.is_none()
                && config.ws.saml.is_none())
        {
            return Err(anyhow::anyhow!(
                "[tenancy] requires an enabled, authenticated [ws] console"
            )
            .into());
        }
        if !config
            .ws
            .jwt_secret
            .as_ref()
            .is_some_and(|secret| secret.trim().len() >= 32)
        {
            return Err(anyhow::anyhow!(
                "ws.jwt_secret must be at least 32 bytes when [tenancy] is configured"
            )
            .into());
        }
        Some(Arc::new(pbx_api::Tenancy::open(tenancy).await?))
    } else {
        None
    };
    let loaded_license = license::load(&config.license)?;
    let license_manager = loaded_license.manager.clone();
    let license_evaluation = license_manager.evaluation(std::time::SystemTime::now());
    info!(
        status = ?license_evaluation.status,
        edition = %license_evaluation.edition,
        customer = ?license_evaluation.customer,
        license_id = ?license_evaluation.license_id,
        days_remaining = ?license_evaluation.days_remaining,
        grace_ends_at = ?license_evaluation.grace_ends_at,
        features = ?license_evaluation.features,
        enforce = license_evaluation.enforce,
        token_source = loaded_license.token_source,
        trial_started_at = ?loaded_license.trial_started_at,
        "license evaluated"
    );
    if license_evaluation.enforce
        && matches!(
            license_evaluation.status,
            LicenseStatus::Expired | LicenseStatus::Invalid
        )
    {
        warn!(
            message = ?license_evaluation.message,
            "license is not valid: new calls and originates will be rejected until a valid license is activated"
        );
    } else if matches!(license_evaluation.status, LicenseStatus::Grace) {
        warn!(
            message = ?license_evaluation.message,
            days_remaining = ?license_evaluation.days_remaining,
            "license grace period active"
        );
    }

    let udp_bind: std::net::SocketAddr = config.sip.bind.parse()?;
    let tcp_bind = config
        .sip
        .tcp_bind
        .as_deref()
        .map(str::parse::<std::net::SocketAddr>)
        .transpose()?;
    let tls_bind = config
        .sip
        .tls_bind
        .as_deref()
        .map(str::parse::<std::net::SocketAddr>)
        .transpose()?;
    let ws_bind = config
        .sip
        .ws_bind
        .as_deref()
        .map(str::parse::<std::net::SocketAddr>)
        .transpose()?;
    let wss_bind = config
        .sip
        .wss_bind
        .as_deref()
        .map(str::parse::<std::net::SocketAddr>)
        .transpose()?;
    let hub_config = TransportHubConfig {
        udp_bind: Some(udp_bind),
        tcp_bind,
        tls_bind,
        ws_bind,
        wss_bind,
        tls_cert: config.sip.tls_cert.as_ref().map(PathBuf::from),
        tls_key: config.sip.tls_key.as_ref().map(PathBuf::from),
        tls_reload_interval: Duration::from_secs(config.sip.tls_reload_secs),
    };
    let (hub, mut inbound) = TransportHub::bind(hub_config).await?;
    let local = hub
        .udp_addr()
        .or_else(|| hub.tcp_addr())
        .or_else(|| hub.tls_addr())
        .or_else(|| hub.ws_addr())
        .or_else(|| hub.wss_addr())
        .ok_or_else(|| anyhow::anyhow!("no SIP transport bound"))?;
    info!(
        udp = ?hub.udp_addr(),
        tcp = ?hub.tcp_addr(),
        tls = ?hub.tls_addr(),
        ws = ?hub.ws_addr(),
        wss = ?hub.wss_addr(),
        "Rusterisk SIP listening"
    );

    let (registry, mut events) = Registry::new();
    let media_bind_ip = config.media.bind.parse()?;
    let advertise_ip = config.media.advertise_ip.parse()?;
    let capture = if config.capture.enabled {
        let manager = Arc::new(CaptureManager::new(
            &config.capture.dir,
            config.capture.include_sip,
            config.capture.include_rtp,
        )?);
        info!(
            dir = %config.capture.dir,
            sip = config.capture.include_sip,
            rtp = config.capture.include_rtp,
            "packet capture enabled"
        );
        Some(manager)
    } else {
        None
    };

    if !config.webhook.endpoints.is_empty() {
        let endpoints: Vec<WebhookEndpoint> = config
            .webhook
            .endpoints
            .iter()
            .map(|endpoint| WebhookEndpoint {
                id: endpoint.id.clone(),
                url: endpoint.url.clone(),
                events: endpoint.events.clone(),
                secret: endpoint.secret.clone(),
                enabled: endpoint.enabled,
            })
            .collect();
        let manager = Arc::new(WebhookManager::new(WebhookConfig {
            endpoints,
            retry_attempts: config.webhook.retry_attempts,
            timeout_secs: config.webhook.timeout_secs,
            retry_backoff_ms: config.webhook.retry_backoff_ms,
        }));
        let dispatcher = WebhookDispatcher::new(config.webhook.cdr_batch_size);
        let webhook_events = registry.subscribe();
        info!(
            endpoints = config.webhook.endpoints.len(),
            retry_attempts = config.webhook.retry_attempts,
            "webhook event delivery enabled"
        );
        spawn_event_pump(
            manager,
            dispatcher,
            webhook_events,
            Duration::from_secs(config.webhook.cdr_batch_interval_secs.max(1)),
        );
    }

    let field_cipher = config.field_cipher()?;
    if config.cluster.enabled && config.storage.url.is_none() {
        return Err(anyhow::anyhow!("cluster.enabled requires [storage] url").into());
    }
    let mut restored_dialogs = Vec::new();
    let mut cluster_runtime: Option<Arc<cluster::ClusterRuntime>> = None;
    let store = match &config.storage.url {
        Some(url) => {
            let store = Arc::new(Store::connect(url).await?.with_cipher(field_cipher.clone()));
            store.migrate().await?;
            let loaded_registrations = load_registrations(&store, &registry).await?;
            restored_dialogs = store.dialogs().await?;
            info!(
                url = %url,
                backend = ?store.backend(),
                encrypted = store.encrypted(),
                registrations = loaded_registrations,
                dialogs = restored_dialogs.len(),
                "storage enabled"
            );
            if config.cluster.enabled {
                let runtime = cluster::start(store.clone(), &config.cluster).await?;
                info!(
                    node_id = %config.cluster.node_id,
                    role = %config.cluster.role,
                    cdr_writer = runtime.is_cdr_writer(),
                    "cluster runtime started"
                );
                cluster_runtime = Some(runtime);
            }
            let mut writer = StorageWriter::new(store.clone());
            if let Some(runtime) = cluster_runtime.as_ref() {
                writer = writer
                    .with_cluster_node(config.cluster.node_id.clone())
                    .with_cdr_writer(runtime.cdr_writer_flag());
            }
            let storage_events = registry.subscribe();
            spawn_storage_pump(writer, storage_events);
            Some(store)
        }
        None => None,
    };

    let metrics_exporter = if config.metrics.enabled {
        let exporter = Arc::new(MetricsExporter::new(ApiMetricsConfig {
            prometheus_bind_addr: config
                .metrics
                .bind_addr
                .clone()
                .unwrap_or_else(|| "0.0.0.0:9090".to_string()),
            enable_otel: config.metrics.enable_otel,
            otel_endpoint: config.metrics.otel_endpoint.clone(),
        }));
        let bind = config
            .metrics
            .bind_addr
            .clone()
            .unwrap_or_else(|| "0.0.0.0:9090".to_string());
        match exporter.serve_http(&bind).await {
            Ok((addr, _handle)) => info!(%addr, "Prometheus metrics listener started"),
            Err(error) => warn!(%error, addr = %bind, "failed to bind Prometheus metrics listener"),
        }
        Some(exporter)
    } else {
        None
    };
    let telemetry = Telemetry::init(
        config.metrics.enable_otel,
        config.metrics.otel_endpoint.as_deref(),
    )
    .map_err(anyhow::Error::msg)?;
    if metrics_exporter.is_some() || telemetry.enabled() {
        let metrics_events = registry.subscribe();
        observability::spawn_metrics_pump(metrics_events);
        info!(
            prometheus = config.metrics.enabled,
            otel = telemetry.enabled(),
            "observability enabled"
        );
    }

    let webrtc_sfu: Option<Arc<WebRtcSfu>> = if config.webrtc.enabled {
        let bind_ip: std::net::IpAddr = config.webrtc.bind_ip.parse()?;
        let (mut sfu, mut sfu_events) = WebRtcSfu::bind(bind_ip).await?;
        info!(webrtc = %sfu.local_addr()?, "WebRTC SFU bound (str0m)");
        sfu.start();
        let sfu = Arc::new(sfu);
        let forwarder = sfu.clone();
        tokio::spawn(async move {
            while let Some(event) = sfu_events.recv().await {
                match &event {
                    SfuEvent::MediaDataReceived {
                        from_peer_id,
                        media_data,
                    } => {
                        forwarder.forward_media_data(from_peer_id, media_data);
                    }
                    _ => info!(?event, "webrtc sfu event"),
                }
            }
        });
        Some(sfu)
    } else {
        None
    };

    let _turn_server = if config.turn.enabled {
        let bind_ip: std::net::IpAddr = config.turn.bind_ip.parse()?;
        let mut turn =
            TurnServer::bind(std::net::SocketAddr::new(bind_ip, config.turn.port)).await?;
        info!(turn = %turn.local_addr()?, "TURN server bound");
        turn.start();
        Some(turn)
    } else {
        None
    };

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
    if let Some(store) = &store {
        let loaded = load_endpoints(store, &accounts).await?;
        info!(endpoints = loaded, "endpoints loaded from storage");
    }

    let provisioning = if let Some(provisioning) = &config.provisioning {
        if !config.ws.enabled
            || !config
                .ws
                .bind_addr
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|addr| addr.ip().is_loopback())
        {
            return Err(anyhow::anyhow!("provisioning requires an enabled [ws] listener bound to a loopback IP and an HTTPS reverse proxy").into());
        }
        Some(Arc::new(pbx_api::Provisioning::load(
            provisioning,
            &accounts,
        )?))
    } else {
        None
    };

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
    let dialplan = match &config.dialplan.path {
        Some(path) => {
            let text = std::fs::read_to_string(path)?;
            let parsed = Parser::new(text).parse()?;
            info!(
                path = %path,
                contexts = parsed.contexts.len(),
                "dialplan loaded"
            );
            Some(parsed)
        }
        None => None,
    };
    let ivr = config
        .dialplan
        .ivr_state_path
        .as_ref()
        .map(|path| -> anyhow::Result<_> {
            let sound_dir = config.dialplan.sound_dir.as_ref().ok_or_else(|| {
                anyhow::anyhow!("dialplan.ivr_state_path requires dialplan.sound_dir")
            })?;
            Ok(Arc::new(pbx_sip::ivr::IvrStore::open(path, sound_dir)?))
        })
        .transpose()?;
    let voicemail: Option<Arc<pbx_voicemail::VoicemailStore>> = if config.voicemail.enabled {
        let vm_store = Arc::new(pbx_voicemail::VoicemailStore::open(&config.voicemail.dir)?);
        for mailbox in &config.voicemail.mailboxes {
            let mut entry = pbx_voicemail::Mailbox::new(mailbox.id.clone(), mailbox.name.clone());
            if let Some(email) = &mailbox.email {
                entry = entry.with_email(email.clone());
            }
            vm_store.upsert_mailbox(entry)?;
        }
        info!(
            dir = %config.voicemail.dir,
            mailboxes = config.voicemail.mailboxes.len(),
            "voicemail enabled"
        );
        Some(vm_store)
    } else {
        None
    };
    let drain = DrainController::new();
    let admission = Arc::new(pbx_sip::SharedCallAdmission::default());
    let tenant_listeners = tenant_sip_lab::TenantListeners::start(
        &config.sip_lab_tenants,
        udp_bind,
        tenancy.as_ref(),
        voicemail.as_ref(),
        drain.clone(),
        license_manager.clone(),
        admission.clone(),
    )
    .await?;
    let mut handler_builder = SipHandler::new(registry.clone(), local, media_bind_ip, advertise_ip)
        .with_accounts(accounts)
        .with_security(security)
        .with_drain(drain.clone())
        .with_license(license_manager.clone())
        .with_shared_call_admission(admission)
        .with_dialplan_options(DialplanOptions {
            default_context: config.dialplan.default_context.clone(),
            sound_dir: config.dialplan.sound_dir.as_ref().map(PathBuf::from),
            recordings_dir: config.dialplan.recordings_dir.as_ref().map(PathBuf::from),
        });
    if let Some(capture) = &capture {
        handler_builder = handler_builder.with_capture(capture.clone());
    }
    if !restored_dialogs.is_empty() {
        handler_builder = handler_builder.with_restored_dialogs(restored_dialogs);
    }
    if let Some(dialplan) = dialplan {
        handler_builder = handler_builder.with_dialplan(dialplan);
    }
    if let Some(ivr) = &ivr {
        handler_builder = handler_builder.with_ivr(ivr.clone());
    }
    if let Some(voicemail) = &voicemail {
        handler_builder = handler_builder
            .with_voicemail(voicemail.clone())
            .with_voicemail_max_message_secs(config.voicemail.max_message_secs);
    }
    if let Some(acd) = build_acd(&config)? {
        handler_builder = handler_builder.with_acd(acd);
    }
    if config.ai.enabled {
        let stt_provider = SttProvider::parse(&config.ai.stt_provider).ok_or_else(|| {
            anyhow::anyhow!("unknown ai.stt_provider: {}", config.ai.stt_provider)
        })?;
        let tts_provider = TtsProvider::parse(&config.ai.tts_provider).ok_or_else(|| {
            anyhow::anyhow!("unknown ai.tts_provider: {}", config.ai.tts_provider)
        })?;
        let mut audio = AiAudioConfig::default();
        audio.vad_enabled = config.ai.vad_enabled;
        let stt = SttClient::new(SttConfig {
            provider: stt_provider,
            api_key: config.ai.stt_api_key.clone(),
            endpoint: config.ai.stt_endpoint.clone(),
            language: config.ai.language.clone(),
            model: config.ai.stt_model.clone(),
            sample_rate: 16_000,
            ..SttConfig::default()
        });
        let tts = TtsClient::new(TtsConfig {
            provider: tts_provider,
            api_key: config.ai.tts_api_key.clone(),
            endpoint: config.ai.tts_endpoint.clone(),
            voice: config.ai.tts_voice.clone(),
            language: config.ai.language.clone(),
            sample_rate: 16_000,
            ..TtsConfig::default()
        });
        let session = AiSessionConfig {
            audio,
            language: config.ai.language.clone(),
            tts_voice: config.ai.tts_voice.clone(),
            ..AiSessionConfig::default()
        };
        let bridge = Arc::new(AiBridge::new(stt, tts, session));
        info!(
            stt = %config.ai.stt_provider,
            tts = %config.ai.tts_provider,
            language = %config.ai.language,
            listen = config.ai.listen,
            "AI bridge enabled"
        );
        handler_builder =
            handler_builder.with_ai_bridge(bridge, config.ai.greeting.clone(), config.ai.listen);
    }
    if let Some(url) = &config.router.url {
        let router = WebhookRouter::new(
            WebhookRouterConfig::new(url.clone())
                .with_timeout(Duration::from_millis(config.router.timeout_ms)),
        )?;
        info!(
            url = %url,
            timeout_ms = config.router.timeout_ms,
            "routing webhook enabled"
        );
        handler_builder = handler_builder.with_webhook_router(router);
    }
    let (control_tx, mut control_rx) = tokio::sync::mpsc::unbounded_channel::<Outbound>();
    handler_builder = handler_builder.with_outbound_tx(control_tx.clone());
    let handler = Arc::new(handler_builder);

    if let Some(vm_store) = voicemail.clone() {
        let mut template = pbx_voicemail::EmailTemplate::default();
        if let Some(subject) = &config.voicemail.email_subject {
            template.subject = subject.clone();
        }
        if let Some(body) = &config.voicemail.email_body {
            template.body = body.clone();
        }
        let branding = config
            .voicemail
            .branding
            .as_ref()
            .map(|branding| {
                pbx_voicemail::EmailBranding::load(
                    branding,
                    &config.voicemail.smtp_host,
                    &config.voicemail.smtp_from,
                )
                .map(Arc::new)
            })
            .transpose()?;
        let delivery = voicemail_worker::DeliveryConfig {
            stt: pbx_voicemail::SttSettings {
                provider: config.ai.stt_provider.clone(),
                api_key: config.ai.stt_api_key.clone(),
                endpoint: config.ai.stt_endpoint.clone(),
                model: config.ai.stt_model.clone(),
                language: config.ai.language.clone(),
            },
            smtp: pbx_voicemail::SmtpConfig {
                host: config.voicemail.smtp_host.clone(),
                port: config.voicemail.smtp_port,
                username: config.voicemail.smtp_username.clone(),
                password: config.voicemail.smtp_password.clone(),
                from: config.voicemail.smtp_from.clone(),
                timeout_secs: 10,
                branding,
            },
            template,
            acd_store: store.clone(),
        };
        voicemail_worker::spawn_worker(voicemail_worker::WorkerConfig {
            store: vm_store,
            handler: handler.clone(),
            outbound: control_tx.clone(),
            delivery,
        });
    }

    let _ws_handle = if config.ws.enabled {
        let federation = config.ws.oidc.is_some() || config.ws.saml.is_some();
        let auth = if config.ws.users.is_empty() && config.ws.ldap.is_none() && !federation {
            if config.ws.mfa.is_some() {
                return Err(anyhow::anyhow!(
                    "ws.mfa requires configured local or LDAP console accounts"
                )
                .into());
            }
            None
        } else {
            let secret = config.ws.jwt_secret.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "ws.jwt_secret is required when console authentication is configured"
                )
            })?;
            if federation && secret.len() < 32 {
                return Err(anyhow::anyhow!(
                    "ws.jwt_secret must be at least 32 bytes when OIDC or SAML is enabled"
                )
                .into());
            }
            let mut auth_config = AuthConfig::default();
            auth_config.jwt_secret = secret;
            auth_config.jwt_expiry_secs = config.ws.jwt_expiry_secs;
            for user in &config.ws.users {
                let role = Role::from_token(&user.role)
                    .ok_or_else(|| anyhow::anyhow!("invalid ws user role: {}", user.role))?;
                let name = if user.name.trim().is_empty() {
                    user.username.clone()
                } else {
                    user.name.clone()
                };
                auth_config.users.insert(
                    user.username.clone(),
                    UserConfig {
                        username: user.username.clone(),
                        password: user.password.clone(),
                        name,
                        role,
                    },
                );
            }
            let mut auth = AuthManager::new(auth_config);
            if let Some(ldap) = &config.ws.ldap {
                auth = auth.with_ldap(ldap.clone())?;
            }
            if let Some(mfa) = &config.ws.mfa {
                auth = auth.with_mfa(mfa.clone()).await?;
            }
            info!(
                users = config.ws.users.len(),
                ldap = config.ws.ldap.is_some(),
                "console RBAC enabled"
            );
            Some(Arc::new(auth))
        };
        let controller = Arc::new(CallController::new(handler.clone(), control_tx.clone()));
        let mut ws = WsServer::with_controller(
            ApiWsConfig {
                bind_addr: config.ws.bind_addr.clone(),
                ..ApiWsConfig::default()
            },
            controller,
        );
        if let Some(auth) = auth {
            ws = ws.with_auth(auth);
        }
        if let Some(tenancy) = tenancy {
            ws = ws.with_tenancy(tenancy);
        }
        if let Some(provisioning) = &provisioning {
            ws = ws.with_provisioning(provisioning.clone());
        }
        if federation {
            let reserved = |username: &str| {
                (config.ws.oidc.is_some() && username.starts_with("oidc:"))
                    || (config.ws.saml.is_some() && username.starts_with("saml:"))
            };
            if config.ws.users.iter().any(|user| reserved(&user.username))
                || config
                    .ws
                    .ldap
                    .as_ref()
                    .is_some_and(|ldap| ldap.users.iter().any(|user| reserved(&user.username)))
            {
                return Err(anyhow::anyhow!(
                    "local and LDAP accounts cannot use a configured SSO provider's reserved subject prefix"
                )
                .into());
            }
        }
        if let Some(oidc) = &config.ws.oidc {
            ws = ws.with_oidc(Arc::new(pbx_api::Oidc::discover(oidc.clone()).await?));
        }
        if let Some(saml) = &config.ws.saml {
            ws = ws.with_saml(Arc::new(pbx_api::Saml::open(saml.clone()).await?));
        }
        if let Some(path) = &config.ws.audit_log_path {
            let audit = pbx_api::AuditLog::open(path).map_err(|error| {
                anyhow::anyhow!(
                    "cannot open console audit log '{}': {error}",
                    path.display()
                )
            })?;
            ws = ws.with_audit_log(Arc::new(audit));
        }
        if let Some(webrtc) = webrtc_sfu.clone() {
            ws = ws.with_webrtc(webrtc);
        }
        if let Some(metrics) = metrics_exporter.clone() {
            ws = ws.with_metrics(metrics);
        }
        if let Some(store) = store.as_ref() {
            ws = ws.with_store(store.clone());
        }
        ws = ws.with_drain(drain.clone());
        ws = ws.with_license(license_manager.clone());
        if let Some(ivr) = &ivr {
            ws = ws.with_ivr(ivr.clone());
        }
        if let Some(voicemail) = &voicemail {
            ws = ws.with_voicemail(voicemail.clone());
        }
        ws_bus::spawn_ws_event_pump(ws.event_sender(), registry.subscribe());
        info!(
            bind = %config.ws.bind_addr,
            console = true,
            "WebSocket/console server enabled"
        );
        Some(ws.start())
    } else {
        None
    };
    let _control_tx = control_tx;

    // Log core events (registrations, call lifecycle) on the event bus.
    let capture_for_events = capture.clone();
    tokio::spawn(async move {
        while let Ok(event) = events.recv().await {
            if let pbx_core::events::Event::CallStateChanged {
                call_id,
                state: pbx_core::model::CallState::Terminated,
            } = &event
            {
                if let Some(capture) = capture_for_events.as_ref() {
                    capture.close_call(call_id);
                }
            }
            info!(?event, "core event");
        }
    });

    // Periodically evict expired registrar contacts (also persisted via storage events).
    let sweep_registry = registry.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(30));
        interval.tick().await;
        loop {
            interval.tick().await;
            let removed = sweep_registry.sweep_expired();
            if removed > 0 {
                info!(removed, "expired registrations swept");
            }
        }
    });

    let mut transactions = TransactionLayer::new();
    let active_calls = || handler.active_calls() + tenant_listeners.active_calls();
    let drain_timeout_secs = config.upgrade.drain_timeout_secs.max(1);
    let mut drain_tracker = drain::DrainTracker::new(Duration::from_secs(drain_timeout_secs));
    let mut drain_tick = tokio::time::interval(Duration::from_millis(200));
    drain_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    loop {
        let timer_deadline = transactions
            .next_deadline()
            .map(tokio::time::Instant::from_std);
        tokio::select! {
            _ = &mut shutdown, if !drain.is_draining() => {
                if drain.trigger() {
                    info!(
                        drain_timeout_secs,
                        active_calls = active_calls(),
                        "shutdown signal received: draining active calls"
                    );
                }
            }
            _ = drain_tick.tick() => {
                if drain.is_draining() {
                    if !drain_tracker.is_started() {
                        drain_tracker.start(std::time::Instant::now());
                        if let Some(runtime) = cluster_runtime.as_ref() {
                            runtime.begin_drain().await;
                        }
                        info!(
                            drain_timeout_secs,
                            active_calls = active_calls(),
                            "drain started: rejecting new INVITEs until active calls finish"
                        );
                    }
                    match drain_tracker.check(std::time::Instant::now(), active_calls()) {
                        drain::DrainStatus::Draining { remaining } => {
                            debug!(remaining, "drain waiting for active calls");
                        }
                        drain::DrainStatus::Complete => {
                            info!("drain complete: no active calls remain");
                            break;
                        }
                        drain::DrainStatus::TimedOut { remaining } => {
                            warn!(
                                remaining,
                                "drain timeout reached; exiting with active calls still present"
                            );
                            break;
                        }
                    }
                }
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
                    send_captured(&hub, capture.as_ref(), &outbound, local).await;
                }
            }
            control_outbound = control_rx.recv() => {
                if let Some(outbound) = control_outbound {
                    send_captured(&hub, capture.as_ref(), &outbound, local).await;
                }
            }
            message = inbound.recv() => {
                let Some(InboundMessage {
                    data,
                    peer,
                    transport,
                }) = message
                else {
                    warn!("all SIP transports closed");
                    break;
                };
                capture_bus::capture_sip(capture.as_ref(), &data, peer, local);
                let now = std::time::Instant::now();
                let received = transactions.receive(&data, peer, now);
                for outbound in received.outbound {
                    send_captured(&hub, capture.as_ref(), &outbound, local).await;
                }
                let Some(deliver) = received.deliver else {
                    continue;
                };
                let handler_out = handler
                    .handle_with_media_on(&deliver, peer, transport)
                    .await;
                pbx_api::telemetry::record_span(
                    "sip.message",
                    &[
                        ("peer", peer.to_string()),
                        ("transport", transport.as_sip_token().to_string()),
                        ("outbound", handler_out.len().to_string()),
                    ],
                );
                let send_now = std::time::Instant::now();
                for outbound in transactions.send(handler_out, send_now) {
                    send_captured(&hub, capture.as_ref(), &outbound, local).await;
                }
            }
        }
    }

    if let Some(runtime) = cluster_runtime.as_ref() {
        runtime.release().await;
    }
    telemetry.shutdown();
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

async fn send_captured(
    hub: &TransportHub,
    capture: Option<&Arc<CaptureManager>>,
    outbound: &Outbound,
    local: std::net::SocketAddr,
) {
    capture_bus::capture_sip(capture, &outbound.bytes, local, outbound.addr);
    if let Err(error) = hub.send(&outbound.bytes, outbound.addr).await {
        warn!(%error, addr = %outbound.addr, "send failed");
    }
}

fn build_acd(config: &config::Config) -> Result<Option<Arc<AcEngine>>, BoxError> {
    if config.queues.is_empty() && config.agents.is_empty() {
        return Ok(None);
    }
    let moh = MusicOnHold::new(MohConfig::default());
    let (cdr_batch, _cdr_rx) = CdrBatch::new(100, Duration::from_secs(30));
    let engine = AcEngine::new(moh, cdr_batch);
    let mut queue_ids: HashMap<String, QueueId> = HashMap::new();
    for queue in &config.queues {
        let id = QueueId::new();
        let (call_queue, _rx) = CallQueue::new(QueueConfig {
            id,
            name: queue.name.clone(),
            strategy: queue.strategy,
            max_size: queue.max_size,
            timeout_secs: queue.timeout_secs,
            wrap_up_time_secs: 30,
            announce_position: false,
            announce_hold_time: false,
            music_on_hold: queue.music_on_hold.clone(),
            recording_enabled: queue.recording_enabled,
            priority: queue.priority,
        });
        engine.add_queue(Arc::new(call_queue));
        queue_ids.insert(queue.name.clone(), id);
    }
    for agent_config in &config.agents {
        let mut skills = AgentSkills::new();
        for skill in &agent_config.skills {
            skills.add_skill(skill.clone(), 5);
        }
        let queues: Vec<QueueId> = agent_config
            .queues
            .iter()
            .filter_map(|name| queue_ids.get(name).copied())
            .collect();
        let agent = Agent::new(AgentConfig {
            id: AgentId::new(),
            name: agent_config.name.clone(),
            extension: agent_config.extension.clone(),
            skills,
            max_concurrent_calls: agent_config.max_concurrent_calls,
            wrap_up_time_secs: agent_config.wrap_up_time_secs,
            queues,
        });
        agent.set_state(AgentState::Available);
        engine.add_agent(Arc::new(agent));
    }
    info!(
        queues = config.queues.len(),
        agents = config.agents.len(),
        "ACD queues loaded"
    );
    Ok(Some(Arc::new(engine)))
}
