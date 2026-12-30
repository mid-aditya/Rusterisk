# Rusterisk

A modern **Rust** replacement for Asterisk — an IP-PBX & Unified Communications Engine
that is *pure* IP (SIP + WebRTC + RTP/SRTP), with no legacy hardware drivers
(DAHDI/TDM/FXO/FXS). PSTN/GSM connectivity goes through external SIP trunks /
VoIP gateways.

The end goal: **1:1 feature parity with Asterisk (v20+, VoIP/IP subset)** — built
incrementally, crate by crate, compiling and tested at every step.
The detailed roadmap lives in [`ASTERISK_PARITY_ROADMAP.md`](ASTERISK_PARITY_ROADMAP.md).

> **Status (verified 2026-12-16):** the server binary wires SIP UDP,
> in-memory registrar, a two-leg B2BUA handler, an RFC 3261 UDP
> transaction layer (matching, retransmission timers, duplicate absorption),
> digest auth, UDP/TCP/TLS/WS/WSS transports, SIP security policy, NAT
> traversal, and SRTP SDES/DTLS-SRTP keying. INVITE forwarding,
> 100/180/183/200 response routing, SDP rewrite into the RTP relay,
> ACK/BYE/CANCEL, re-INVITE, UPDATE, PRACK, INFO DTMF, and REFER work.
> 1:1 Asterisk parity is **not done** — see the status table below.

## Architectural Principles

1. **Pure IP & gateway-first** — no DAHDI/TDM. PSTN access via external SIP trunks.
2. **Async & zero-copy media** — `tokio` for non-blocking I/O, no thread-per-call,
   RTP is forwarded with `bytes::Bytes` without unnecessary transcoding.
3. **Sans-I/O protocol separation** — SIP/SDP/RTP state machines are decoupled from
   socket I/O, so they stay deterministic, easy to test, and free of lock contention.
4. **Programmable control plane** — REST/WebSocket (`axum`), gRPC (`tonic`), and
   webhooks for real-time CRM/application integration (not just static dialplans).

Coding rules enforced across the workspace:

- **Zero `.unwrap()` / `.expect()` in production paths** — `thiserror` in library
  crates, `anyhow` in `pbx-server`. A malformed network packet must never panic a task.
- **Lock hygiene** — never hold a `Mutex`/`RwLock` across an `.await` point.
  Prefer message passing (`mpsc`), `DashMap`, and atomics.
- Every change is verified with `cargo check --workspace` plus the affected crate's tests.

## Workspace Layout

```
Cargo.toml                  # workspace + shared dependencies
config.toml                 # example configuration (SIP & media bind)
crates/
├── pbx-core/               # domain models, endpoint registry, event bus, UUIDv7
├── pbx-sip/                # SIP parser (RFC 3261), UDP/WS transport, registrar, B2BUA-lite
├── pbx-media/              # RTP relay + SDP rewriting, WebRTC (str0m)
├── pbx-dialplan/           # extensions.conf-compatible dialplan parser & engine
├── pbx-acd/                # ACD queues, agent routing, MoH, CDR/CEL batching
├── pbx-ai-bridge/          # bidirectional PCM audio tap for STT/TTS & voice AI agents
├── pbx-api/                # REST + WebSocket + gRPC + webhook control plane
├── pbx-fax/                # T.38 UDPTL + T.30 state machine, PDF/TIFF output
├── pbx-license/            # offline Ed25519-signed licenses, trial/grace evaluation
├── pbx-voicemail/          # mailboxes, greetings, WAV messages, MWI summaries, STT hook, SMTP
├── pbx-loadtest/           # in-process 100/500/1000/5000-call load harness
└── pbx-server/             # main binary: TOML/env config, graceful shutdown, metrics
```

`pbx-confbridge`, `pbx-ami`, `pbx-ari`, and `pbx-moh` are still on
the roadmap (not crates yet) — see `ASTERISK_PARITY_ROADMAP.md`.

## Implementation Status

Source of truth: the current repo contents, not the target roadmap.

| Area | Status | Notes |
|---|---|---|
| Workspace & TOML config | ✅ Working | `pbx-server` reads `config.toml` / `RUSTERISK_CONFIG` |
| SIP security (ACL / rate limit / fail2ban) | 🟡 Partial | `[security]` ACL allow/deny CIDR (deny wins), token-bucket rate limit per source IP and per endpoint (429 + Retry-After), in-process fail2ban-style ban after repeated auth failures, structured `SECURITY ...` log lines for external fail2ban; STIR/SHAKEN not yet |
| SIP transports (UDP / TCP / TLS / WS / WSS / ACME reload) | 🟡 Partial | UDP, TCP, TLS, and SIP-over-WebSocket (WS/WSS, RFC 7118 per-frame messages) listeners via `TransportHub` with Content-Length stream framing and connection-based response routing; TLS PEM cert/key (PKCS#8/PKCS#1/EC) using rustls ring provider with hot-reload on file change/interval for ACME renewals (certbot/lego); built-in ACME client and outbound TLS client not yet, generated Via/Record-Route still advertise the primary UDP bind address |
| NAT traversal (rport / symmetric RTP / STUN / TURN) | 🟡 Partial | SIP responses add Via `received`/`rport` for NAT per RFC 3581; `RtpRelay` latches symmetric RTP sources behind NAT and answers STUN Binding requests with XOR-MAPPED-ADDRESS; minimal unauthenticated TURN server (Allocate, CreatePermission, Refresh, Send/Data indication) can be enabled with `[turn]`; TURN long-term auth/channel binding and full ICE integration not yet |
| Endpoint/AOR/Auth/Identify model | 🟡 Partial | PJSIP-style model + in-memory `EndpointStore` (endpoint, AOR, auth schemes MD5/SHA-256/SHA-512-256, Identify IP/CIDR+port+transport) is unit-tested, accepted by `SipHandler::with_accounts` for digest auth, and loaded from `[[endpoint]]`/`[[aor]]`/`[[auth]]`/`[[identify]]` server config |
| Trunks (inbound/outbound, caller ID, failover, limits) | 🟡 Partial | `[[trunk]]` config with ordered `targets`, outbound dial `prefixes` (longest match), outbound `From`/`P-Asserted-Identity` caller ID, sequential failover to next target on error responses, inbound trunk identification via Identify (caller ID preserved), and per-trunk CPS (503 + Retry-After) and max-concurrent limits released on CANCEL/BYE/final error; outbound registration to carrier and DNS target resolution not yet |
| SIP REGISTER & OPTIONS | 🟡 Partial | basic registrar, unregister, and OPTIONS work; multi-contact bindings with per-Contact `expires` (overrides `Expires`), Expires:0 per contact or all when no Contact, expired-contact eviction/sweep, and in-place refresh by Contact URI; digest auth (MD5/SHA-256/SHA-512-256, qop nonce + replay protection) and anti-hijack enforced when an `EndpointStore` is attached |
| INVITE / ACK / BYE / CANCEL (B2BUA-lite) | 🟡 Partial | two-leg B2BUA forwards 100/180/183/200 back to caller and routes ACK/BYE/CANCEL/REFER/re-INVITE/UPDATE/PRACK/INFO; parallel forking across multi-contact registrar with branch CANCEL on 2xx/6xx; Record-Route/Route loose-routing cleanup, Max-Forwards decrement, 482/483 loop protection; UDP transaction layer absorbs duplicate requests and retransmits via Timers A/B/E/F/G/H/I/J; compact headers, display names, and multi-contact parsing are supported; digest auth on initial INVITE, anti-hijack checks (unexpected-source responses and in-dialog requests rejected), trunk outbound routing/failover caller ID and limits. Handler test baseline: 20/20 active green |
| RTP relay + SDP rewriting between endpoints | 🟡 Partial | multi m-line SDP parser/rewriter (`SdpSession`) wired into B2BUA offer/answer/failover flow; `RtpRelay` binds one caller/callee socket pair per media stream with symmetric RTP source latching and STUN binding responder per stream; per-m-line `a=rtcp`/`a=crypto` rewriting with distinct per-stream SDES keys; RTCP SR/RR/BYE parse/encode and forwarding with protocol validation; codec engine (G.711 µ-law/A-law, G.722, Opus) with per-stream RTP transcoding in the relay and `[[endpoint]] codecs` negotiation that rewrites `m=`/`a=rtpmap` per leg; RTCP stats generation/XR/NACK and re-INVITE streams beyond the initial offer's stream count not yet |
| SRTP (SDES + DTLS-SRTP) | 🟡 Partial | AES-CM-128/HMAC-SHA1-80/32 and AEAD AES-128/256-GCM SRTP/SRTCP contexts with replay window and rollover handling; SDES `a=crypto` offer/answer rewriting uses a fresh callee-leg key and restores the caller key in the answer; DTLS-SRTP keying wrapper uses dimpl via `str0m-rust-crypto` (handshake + interoperable contexts tested); Wireshark capture verification not yet |
| WebRTC media (`str0m`) | 🟡 Partial | `WebRtcSfu` supports local offer (`add_peer`) and remote offer answer (`accept_offer`) with ICE-lite str0m; optional `[webrtc] enabled/bind_ip` server lifecycle starts the SFU and logs events; WS/WSS SIP signaling is available, but full SIP↔WebRTC SDP/media bridge, ICE trickle, and video SFU forwarding not yet |
| Dialplan (parser + engine) | 🟡 Partial | extensions.conf-style parser (contexts, `exten =>`, `same =>`, sequential `n` priorities, `include`, `_` patterns with `X`/`Z`/`N`/`.`/`[...]` sorted by specificity, `Goto`/`GotoIf`/`ExecIf`/`Gosub`/`Return`, `${EXTEN}`/`${CALLERID(num)}`/`${CHANNEL}`/`${UNIQUEID}` expansion) wired into `SipHandler::with_dialplan`: INVITEs resolve a context (endpoint `context` or `default_context`), `Dial(SIP/...)` reroutes and rewrites the callee Request-URI, `Hangup(cause)` maps to SIP error codes, `Answer` + `Playback` answers locally with SDP and streams WAV via the relay, `Record(...)` starts two-leg WAV recording when a bridged call answers, and `Queue(name)` routes the call to the next available ACD agent round-robin; configured via `[dialplan]` in `config.toml`; `Voicemail(mailbox)` answers locally through `pbx-voicemail` when `[voicemail] enabled = true` (greeting/beep, caller recording, DTMF save/discard/re-record, hangup finalize) |
| HTTP routing webhook | 🟡 Partial | `[router] url/timeout_ms` configures an external JSON webhook consulted for initial INVITEs on the async handler path: POST `{"call_id","from","to","context"}`, then obey `{"action":"dial","destination":...}` (overrides the dialplan and rewrites the callee Request-URI), `{"action":"playback","files":[...]}` (local SDP answer + WAV playback), `{"action":"hangup","code":486,"reason":...}` (SIP error) or fall back on `"continue"`/204; HTTP errors, timeouts, empty destinations and invalid JSON log and fall back to the dialplan; no inbound webhook auth/signing yet |
| WebSocket call control | 🟡 Partial | `[ws] enabled/bind_addr` starts an axum `/ws` server (`CallController` + `SipHandler` control methods) accepting JSON commands `originate` (outbound single-leg UAC call to a registered endpoint, PCMU offer), `bridge` (cross-wire caller-side media of two calls, e.g. two originated calls), `transfer` (outbound REFER `Refer-Sub: false` to a leg), `hold`/`unhold` (re-INVITE `inactive`/`sendrecv` + ACK handling), `play` (WAV through the relay) and `record` (mono/stereo WAV capture); responses echo `id` with `ok`/`call_id`/`result`/`error`; no WebSocket auth yet and REST/gRPC endpoints remain placeholders |
| Outbound webhooks (events / CDR) | 🟡 Partial | `[webhook]` config + `[[webhook.endpoint]]` deliver JSON events from the core event bus (`call_started`, `channel_state_changed` for staging/dialing/ringing/up/hangup, `call_ended`, `cdr_generated`, buffered `cdr_batch`, and `custom` `dtmf_received`) with per-endpoint event filters, exponential-backoff retries, and optional HMAC-SHA256 `X-Rusterisk-Signature` (`sha256=<hex>` over `<timestamp>.<body>`) plus event/delivery/timestamp headers; CDRs are built in-memory from call lifecycle events (no persistent CDR store/CEL push or durable outbox yet) |
| Web console, RBAC & WebRTC phone | 🟡 Partial | `[ws] enabled` listener serves an embedded console (`GET /` with JWT sign-in, WebRTC phone panel, WebSocket call-control client and console API buttons); `[[ws.user]]` + `ws.jwt_secret` enable `AuthManager` login tokens (`Role`: admin/supervisor/agent/viewer permission sets) and RBAC middleware enforces `resource:read/write` on `/api/v1/*`, `/ws` (`calls:write`) and `/metrics` (`metrics:read`), accepting `Authorization: Bearer`, `?token=` on `/ws` or `X-API-Key`; `POST /api/v1/webrtc/offer` + `DELETE /api/v1/webrtc/:peer_id` (`phone:use`) negotiate a browser audio offer against the shared live `WebRtcSfu` (ICE-lite DTLS-SRTP), the SFU event loop now stays alive and accepts peers after start, and the SFU forwards media between connected peers; console list endpoints (`/calls`, `/queues`, `/agents`, `/cdrs`, `/cel`, `/config`, `/webhooks`) are RBAC-gated placeholders (only `POST /calls` originates through `CallController`), browser WebRTC media is not bridged to SIP/ACD legs yet, and user passwords live in config as plaintext |
| Persistence (SQLite / PostgreSQL) | 🟡 Partial | `[storage] url` selects SQLite (`sqlite://...`, `:memory:`, `*.db`) or PostgreSQL (`postgres://...`); startup migrations create `endpoints`, `cdr`, `cel`, `recordings` tables; stored endpoints are loaded into `EndpointStore` (existing IDs override config entries and their AORs are registered), and a core-event subscriber writes CDR rows (start/answer/end), CEL rows (channel create/update/progress/ring/answer/hangup, DTMF) and recording metadata when a recording starts; repository supports endpoint upsert/list plus CDR/CEL/recording queries by call ID or SIP Call-ID; PostgreSQL DDL/queries are implemented alongside SQLite but only the SQLite path is exercised by local tests (no PostgreSQL server available here), and CSV/ODBC, CEL query APIs and post-capture recording duration updates are not implemented yet |
| Observability (Prometheus / OpenTelemetry / JSON logs) | 🟡 Partial | `[logging] format/level` selects text or structured JSON `tracing-subscriber` output; `[metrics] enabled` installs the global Prometheus recorder, serves `GET /metrics` on the standalone `bind_addr` (default `0.0.0.0:9090`) and on the console `/metrics` route (RBAC `metrics:read`), and a core-event subscriber records `rusterisk_calls_total`, `rusterisk_calls_active`, `rusterisk_calls_terminated_total`, `rusterisk_call_duration_seconds`, `rusterisk_registrations_total`, `rusterisk_unregistrations_total`, `rusterisk_endpoints_registered`, `rusterisk_dtmf_total`, `rusterisk_recordings_total`, plus console `rusterisk_http_requests_total{method,path,status}` and WebRTC offer/close counters; `enable_otel` + `otel_endpoint` configures an OTLP/tonic tracer provider and emits `http.request`, `webrtc.offer`, `sip.message`, `call.created`/`call.state`/`call.dtmf`/`recording.started` spans via the global tracer; OTLP export has not been verified against a live collector, and SIP transaction/media instrumentation is minimal (per-message span, no per-transaction trace propagation yet) |
| Docker & release packaging | 🟡 Partial | `Dockerfile` multi-stage builds `pbx-server` with `--locked` + BuildKit cargo cache mounts and runs on `debian:bookworm-slim` as non-root `rusterisk` (ports 5060/udp-tcp, 5061/tcp, 8080/8443/tcp, 8081/tcp, 9090/tcp, 3478/udp, 20000-20100/udp, `STOPSIGNAL SIGINT`); `.github/workflows/release.yml` builds Linux (`.tar.gz`) and Windows (`.zip`) archives with `.sha256` checksums, attaches them to the GitHub release on `v*` tags and pushes a GHCR image; `scripts/package-release.ps1` / `scripts/package-release.sh` produce the same archives locally; `pbx-server --version`/`--help` supported; Docker build and the release workflow have not been executed in this environment (no Docker daemon / remote Actions) |
| Multi-node cluster coordination (locator/transfer/CDR single-writer) | 🟡 Partial | `[cluster] enabled` requires `[storage] url`; tables `cluster_nodes`, `cluster_locations`, `cluster_transfers`, `cluster_leases`; `pbx-server::cluster::start` upserts node heartbeat (`heartbeat_secs`, `node_timeout_secs`), grants an exclusive renewable `cdr-writer` lease (`lease_ttl_secs`, renewed at half TTL) to one node, and `StorageWriter` uses `with_cluster_node`/`with_cdr_writer` to publish endpoint/dialog locator rows and to gate CDR writes (lease holder only; other nodes still write CEL/registrations/dialogs); `Store` implements node/location upsert+lookup+delete, transfer protocol (`pending -> accepted -> completed`, accept moves `call` locator), and atomic lease acquire/holder/release with expiry takeover; tests cover store protocol/leases, heartbeat+single-writer election, locator updates and CDR gate; limitations: no SIP proxy/inter-node INVITE routing, no live dialog/RTP media migration or automatic call handoff execution, active-passive only; follower CDRs are skipped (not buffered) while another node holds the lease, so a short CDR gap occurs on failover; stale node rows/locations are not auto-pruned (`node_timeout_secs` only via `ClusterNode::is_active`), PostgreSQL path untested live |
| Zero-downtime upgrade (graceful drain) | 🟡 Partial | `[upgrade] drain_timeout_secs` (default 60); `Ctrl+C`/`SIGTERM` (Unix) or `POST /api/v1/admin/drain` (RBAC `config:write`) triggers drain: `SipHandler` rejects new initial INVITEs with `503` + `Retry-After` and control `originate` with `CallControlError::Draining`, while REGISTER/OPTIONS and in-dialog requests (BYE/ACK/re-INVITE/...) continue; `/ready` returns `503 {"status":"draining"}`; the server loop waits until `active_calls()` reaches zero or the timeout elapses, marks `cluster_nodes.role = "draining"`, and releases the `cdr-writer` lease immediately on exit; rolling upgrade (new node starts, traffic moves, old node drains) is documented in `docs/operations.md`; single-node upgrades still have a short handover window because the old process holds the SIP port, and live RTP/dialog media state is not migrated |
| Voicemail Pro, MWI, transcription & email | Partial | `pbx-voicemail` crate: mailbox/greeting/message model, WAV storage (`voicemail.json` index plus greeting/recording files), operations play/delete/save/forward/reply, MWI summary formatting, local `pbx-ai-bridge` STT transcription hook and SMTP email with transcript + WAV attachment; `[voicemail]` config (`enabled`, `dir`, `max_message_secs`, SMTP fields, email templates, `[[voicemail.mailbox]]`), dialplan `Voicemail(mailbox)` answered locally (greeting WAV + beep, caller RTP tap recording, DTMF `1`/`#` save via SIP INFO, `2` re-record, `3`/`*` discard, finalize on hangup/BYE/CANCEL), RFC 3842 `message-summary` SUBSCRIBE/NOTIFY MWI (OPTIONS `Allow` advertises SUBSCRIBE/NOTIFY), background server worker (STT -> `transcripts` row with `source = "voicemail"` -> SMTP email -> `mark_email_sent` -> `notify_mwi`), console API `/api/v1/voicemail/*` with `voicemail:read`/`voicemail:write` RBAC; limitations: plain SMTP TCP with optional AUTH PLAIN only (no STARTTLS/SMTPS), no durable retry queue, SIP INFO DTMF only (no RFC 4733/in-band), in-memory MWI subscriptions, and a single greeting per mailbox |
| Licensing platform (offline signed, trial/grace) | 🟡 Partial | `pbx-license` crate: Ed25519-signed claims token `RSK1.<base64url(json)>.<base64url(sig)>` with offline keygen/sign/verify (seed/public key hex, tamper/wrong-key rejection); `LicenseManager` evaluates `licensed`/`trial`/`grace`/`expired`/`invalid` with `trial_days` (default 30, 0 disables), `grace_days` (default 7), `not_before`/`expires_at` (perpetual when omitted), and first trial start persisted in `[license] state_path`; `[license]` config (`public_key`, inline `token` or `file`, `enforce`) loads at startup into `SipHandler::with_license` (new initial INVITE → `403` for expired/invalid, `503` + `Retry-After: 1` when `limits.max_concurrent_calls` is reached; control `originate` → `CallControlError::License`; existing dialogs/REGISTER keep working) and console `GET /api/v1/license` (RBAC `config:read`); CLI `pbx-server license keygen|sign|verify|status|activate`; limitations: `features`/`max_endpoints`/`max_tenants` are reported but not enforced yet, no revocation/online activation/rotation tooling, trial state is a plain local file, and the vendor private key is managed externally |
| Registrar & dialog persistence / restart recovery | 🟡 Partial | `[storage] url` persists `registrations` (on `EndpointRegistered`, `EndpointContactRemoved`, `EndpointUnregistered`) and `dialogs` (`Event::DialogUpdated` / `DialogRemoved` emitted by `SipHandler` insert/remove/state/peer-key updates and `TransferContext`); startup migrates both tables, restores unexpired contacts into `Registry::restore_registration` (expired rows deleted), loads dialog legs into `SipHandler::with_restored_dialogs`, and a 30 s background task runs `Registry::sweep_expired` (persisting removals); `pbx-sip` restart test shows a call established before "restart" can receive BYE after handler rebuild, answer 200 OK + forward BYE to restored peer, and clear persisted dialogs; limitations: RTP relays/media, SDP/re-INVITE state, queue/AI/transfer metadata and active call media are not restored, stale dialog rows remain if peer never sends BYE, persistence is best-effort via the bounded broadcast event bus (lagged storage subscriber can drop updates), and PostgreSQL path is untested live |
| Sensitive field encryption | 🟡 Partial | `[security] field_encryption_key` (or `RUSTERISK_FIELD_ENCRYPTION_KEY`) builds a `FieldCipher` (`pbx-acd::field_crypto`, AES-256-GCM with SHA-256-derived key, random 12-byte nonce, field name as AAD, format `enc:v1:<base64(nonce||ciphertext+tag)>`); `Store::with_cipher` encrypts CDR (`from`, `to`, `from_name`, `to_name`, `recording_path`, metadata values), CEL (`channel`, `application_data`, extra values), recording `path`, and transcript `text`/`source_path` on write and transparently decrypts on read; legacy plaintext values pass through, wrong field/key or tampered ciphertext fails with `StoreError::Crypto`; `pbx-server main` and offline `transcribe` both attach the cipher; config secrets, file contents/recordings audio, endpoints, SIP passwords, and capture pcap files remain unencrypted, key rotation/re-encryption and KMS/HSM are not implemented, and the PostgreSQL path is untested live |
| Load testing (100/500/1000/5000 calls) | 🟡 Partial | `pbx-loadtest` binary (`crates/pbx-loadtest`) drives the real `SipHandler` through concurrent INVITE/200/ACK/BYE calls (all N tasks at once per level) in `media` mode (SDP offer/answer + real `RtpRelay` bind, 2 UDP sockets per call) or `signaling` mode (no SDP/relay), reports setup/total latency p50/p95/p99/max, wall time, throughput and error samples as JSON; reproduced on Windows 11 / Ryzen 7 4700U / rustc 1.100.0 with 100/500/1000/5000 calls all succeeded (media 5000: 502.5 ms wall, setup p99 0.99 ms, 9,950 calls/sec; signaling 5000: 147.0 ms, p99 0.51 ms, 34,006 calls/sec; raw JSON in `docs/loadtest-results/`, reproduction scripts `scripts/loadtest.ps1`/`.sh`, analysis `docs/loadtest.md`); limitations: in-process only (no UDP packet loss/NAT/digest/TLS/external endpoints), one static callee AOR, no media packet flow, storage/webhooks/metrics/capture disabled, results are host-specific and not a production capacity guarantee |
| Packet capture (SIP + RTP) | 🟡 Partial | `[capture] enabled` creates a `CaptureManager` (`dir`, `include_sip`, `include_rtp`); the server loop records inbound/outbound SIP datagrams per `Call-ID` via `capture_bus::capture_sip` (inbound peer→local, outbound local→peer), `SipHandler::with_capture` attaches `CaptureSink` to every RTP relay (`RtpRelay::set_capture_at`), and relay tasks write IPv4/IPv6+UDP synthetic packets (decrypted RTP/RTCP) into one classic pcap per call (`LINKTYPE_RAW`, `<sanitized-call-id>-<hash>.pcap`); files flush per packet, append after close and are closed on `CallState::Terminated`; SIP over TCP/TLS/WS is captured with synthetic UDP framing, only ingress RTP/RTCP is captured (no egress copies), SRTP is recorded after decryption, and there is no rotation/retention/compression, no per-call capture toggle in the dialplan, and capture files are excluded from `pbx-server backup` |
| Documentation & backup/restore | 🟡 Partial | `docs/quickstart.md` (Docker to first call), `docs/configuration.md` (all config sections), `docs/api.md` (REST/RBAC/WS/WebRTC/webhooks/metrics) and `docs/operations.md` (backup/restore, upgrade, troubleshooting); `pbx-server backup --out <dir>` snapshots SQLite via `VACUUM INTO` plus recordings + config + `manifest.json`, `pbx-server restore --from <dir>` restores SQLite + recordings; PostgreSQL uses `pg_dump`/`pg_restore` (documented, not automated); restore requires the server to be stopped and does not overwrite `config.toml` |
| ACD queues / agents / MoH / CDR | 🟡 Partial | `[[queue]]` and `[[agent]]` config load into `AcEngine` and wire into `SipHandler::with_acd`: dialplan `Queue(name)` enqueues the caller, selects the next available agent round-robin (ordered by extension), rings the agent's registered AOR, bridges media on answer (marking the agent OnCall and dequeuing), releases the agent back to Available on BYE/CANCEL/rejection, and rejects with 503 when no agent is available; only one agent attempt per call, no queue hold/MoH/position announcements, no wrap-up timer, and no skill/priority selection wired yet |
| AI bridge (PCM → STT/TTS) | 🟡 Partial | `[ai]` config builds `AiBridge` (`SttClient`/`TtsClient` providers parsed from config) and wires it into `SipHandler` via the `AI(...)` dialplan application; locally answered AI calls play TTS greeting events to the caller through the RTP relay, tap caller RTP (decoded to 8 kHz PCM via `RtpRelay::tap_at`) into `AiBridgeSession::push_audio`, forward frames to the STT stream, and emit `Event::AiTranscript` (mapped to `ai_transcript` webhooks and `rusterisk_ai_transcripts_total`); caller speech while TTS is playing triggers barge-in (`SessionEvent::TtsInterrupted` → playback stopped, `Event::AiInterrupted` → `ai_interrupted` webhook + `rusterisk_ai_interruptions_total`); `AI(..., transfer=<registered AOR>, transfer_on=<keyword>)` performs a server-side transfer (session ended, INVITE to target with relay-side PCMU/PCMA offer, 2xx ACK + relay bridge/transcode, no 200 forwarded to caller) using the handler outbound channel; `BYE` ends/removes AI sessions and forwards BYE to the transfer target; `Event::AiTranscript` is persisted to the `transcripts` table (`source=live`, interim+final), broadcast as WebSocket `WsEvent::Transcript` for live clients, and exposed via `GET /api/v1/transcripts` (RBAC `transcripts:read`, query `call_id`/`final_only`/`limit`); offline WAV transcription via `pbx-server transcribe --file <wav> [--call-id <ref>]` resamples to 16 kHz and calls STT `recognize_once`, storing `source=offline` rows; providers remain stubs (mock STT transcript, synthetic 440 Hz TTS tone), so no real cloud/Whisper/Piper engine yet, transfer offer is PCMU/PCMA-only and target must be registered, barge-in relies on energy VAD (no echo cancellation), transcripts have no UI/export/retention yet, and AI does not join an already-bridged non-AI call |
| REST / WS / gRPC / webhook API | 🟡 Partial | WebSocket call control server (axum `/ws`) is wired to `SipHandler` via `CallController` and `[ws]` config; REST/gRPC/webhook endpoints remain placeholders from earlier scaffolding |
| Fax T.38 UDPTL → T.30 | 🟡 Partial | transport + state machine + UDPTL→T.30 wiring exist (see tests S1–S7); image → PDF/TIFF not end-to-end yet |
| Voicemail / AMI / ARI / BLF presence | 🔲 Roadmap | not started |
| Codecs (PCMU / PCMA / G.722 / Opus) | 🟡 Partial | encode/decode plus `Transcoder`/`RtpTranscoder` and handler negotiation: `[[endpoint]] codecs` is advertised to that leg, the caller keeps its own codec, and the relay transcodes per stream (PCMU/PCMA/G.722/Opus, with timestamp-clock rescaling); G.722 uses the MIT `oxideav-g722` crate (bit-exact against the ITU-T G.191 conformance corpus); Opus is terminated as 48 kHz mono, video streams are not transcoded, and re-INVITE does not renegotiate |
| DTMF (RFC 4733 / INFO / in-band) | 🟡 Partial | `telephone-event` is offered to the codec-rewritten leg and mirrored back to the caller with its own payload type; the relay rewrites telephone-event payload types between legs and can inject RFC 4733 bursts (`RtpRelay::send_dtmf_at`, SRTP-protected); INFO DTMF (`application/dtmf-relay` and `application/dtmf`) is parsed, raised as `DtmfReceived`, and converted to RTP when the peer negotiated telephone-event (otherwise INFO is forwarded); an in-band Goertzel detector (20 ms blocks, dominance/twist checks) is unit-tested but not yet wired to an IVR |
| Jitter buffer + PLC | 🟡 Partial | `jitter::JitterBuffer` (sans-I/O) reorders by extended sequence, drops duplicates/late packets, bounds depth, estimates interarrival jitter (RFC 3550 style) to pick an adaptive playout depth, and reports losses; `RtpRelay::set_jitter_at` runs a per-direction playout task (`packet_ms` ticks, SRTP-protected output) and conceals gaps via `RtpTranscoder::conceal` (libopus PLC for Opus, decaying frame repeat for G.711/G.722); RTCP bypasses the buffer; jitter is opt-in (no server config yet) and PLC only applies when the stream transcodes |
| IVR playback / background / MoH | 🟡 Partial | `playback::AudioClip` decodes WAV (8/16/24/32-bit int, 32-bit float) to mono 8 kHz with resampling and gain, `Playlist`/`PlaybackSource` produce 20 ms frames (loop = MoH), and `RtpRelay::play_at` streams a playlist toward one leg encoded into the negotiated codec (G.711/G.722/Opus), SRTP-protected, with a `PlaybackHandle` for interrupting (background) playback; `pbx-acd` MoH now loads WAV files/directories and loops them; not yet driven by a dialplan and no MP3/Ogg/Opus file decoding |
| Call recording (WAV) | 🟡 Partial | `recording::CallRecorder` writes aligned 8 kHz WAV (mono mix or caller-left/callee-right stereo), `RecordingSlot` decodes inbound RTP per leg (PCMU/PCMA/G.722/Opus; telephone-event/CN ignored), and `RtpRelay::record_at`/`record` starts capture with a `RecordingHandle` ([`stop`] finalises the file; dropping the relay also finalises it); recording is API-driven (no dialplan/queue trigger yet) and files are uncompressed WAV only |
| Conference bridge (audio) | 🟡 Partial | `conference::Mixer` mixes N participants sans-I/O with self-exclusion, mute, per-leg gain, saturating sums and active-speaker detection; `ConferenceBridge` runs a paced 20 ms RTP room on one port (participants auto-join by source address, room codec decode → mix → encode → send per participant); not yet joined from SIP/dialplan, single room codec, no participant timeout or video |
| Full ICE | 🔲 Roadmap | not started |

✅ = used by the current binary · 🟡 = code exists & compiles, not fully integrated · 🔲 = not implemented

## Requirements

- **Rust** (stable). This repo is developed with Rust 1.100.0 via **FlyEnv**.
- **Windows (MSVC):** Visual Studio 2022 BuildTools with the *Desktop development
  with C++* workload (`Microsoft.VisualStudio.Workload.VCTools`) — the MSVC linker
  is required for native crates such as `str0m`/crypto. Linux is also supported (CI later).
- No heavy processes are needed just to `check`/`test` — `cargo check` is enough.

## Quickstart

```powershell
# 1. Clone & enter the folder
git clone <this-repo> Rusterisk
cd Rusterisk

# 2. (Optional) adjust config.toml — defaults bind SIP to 0.0.0.0:5060
#    Override the config path with:
$env:RUSTERISK_CONFIG = "C:\path\to\config.toml"

# 3. Verify the whole workspace compiles
cargo check --workspace

# 4. Run the server (SIP UDP listener)
cargo run -p pbx-server
```

The server logs `Rusterisk SIP listening` and shuts down gracefully on `Ctrl+C`.
Today it can answer REGISTER/OPTIONS over UDP/TCP/TLS/WS/WSS, reject unknown
extensions with 404, forward INVITE to a registered callee (with digest auth
when configured), and route outbound calls to configured trunks with failover
and caller ID. Do not expect a complete two-way call or audio yet; that
requires the Epic 1 SIP core work tracked in `tasks/agent-progress.md`.

### Configuration (`config.toml`)

```toml
[sip]
bind = "0.0.0.0:5060"

[media]
bind = "0.0.0.0"           # RTP socket bind IP
advertise_ip = "127.0.0.1" # IP written into SDP

[security]
# Optional. Deny wins; when any allow rule exists, unmatched sources are denied.
acl = ["allow 10.0.0.0/8", "deny 203.0.113.0/24"]
# Optional token bucket per source IP and per endpoint (AOR).
rate_limit_burst = 120
rate_limit_refill_per_second = 20.0
# Optional in-process fail2ban-style ban after repeated auth failures.
fail2ban_max_failures = 5
fail2ban_window_secs = 300
fail2ban_ban_secs = 600
```

Without a config file the same defaults apply. A different path can be selected
with `RUSTERISK_CONFIG`. Every `[security]` setting is optional (`config.toml.example`
shows them commented out).

Optional TCP/TLS listeners live under `[sip]`:

```toml
[sip]
bind = "0.0.0.0:5060"
tcp_bind = "0.0.0.0:5060"
tls_bind = "0.0.0.0:5061"
ws_bind = "0.0.0.0:8080"
wss_bind = "0.0.0.0:8443"
tls_cert = "/etc/letsencrypt/live/pbx.example/fullchain.pem"
tls_key = "/etc/letsencrypt/live/pbx.example/privkey.pem"
tls_reload_secs = 60

[webrtc]
enabled = false
bind_ip = "0.0.0.0"

[turn]
enabled = false
bind_ip = "0.0.0.0"
port = 3478
```

`ws_bind`/`wss_bind` expose SIP-over-WebSocket (RFC 7118); WSS reuses
`tls_cert`/`tls_key`. When `[webrtc] enabled = true`, the server binds and
starts the str0m SFU on `bind_ip` and logs SFU events. When `[turn] enabled = true`,
a minimal unauthenticated STUN/TURN relay server binds on `bind_ip:port`.

Optional dialplan routing lives under `[dialplan]`:

```toml
[dialplan]
path = "extensions.conf"       # optional; leave unset to keep raw Request-URI routing
default_context = "default"    # used when the caller endpoint has no context
sound_dir = "sounds"           # Playback(name) resolves name or name.wav here
recordings_dir = "recordings"  # Record(file) resolves relative paths here
```

```ini
[default]
exten => 100,1,Dial(SIP/100,30)
exten => 600,1,Answer()
same => n,Playback(welcome)
same => n,Hangup()
```

Optional HTTP call routing is configured under `[router]`:

```toml
[router]
url = "http://127.0.0.1:9000/route"  # optional; consulted before the dialplan
timeout_ms = 2000
```

The PBX POSTs `{"call_id","from","to","context"}` and obeys the JSON response:
`{"action":"dial","destination":"bob"}`, `{"action":"playback","files":["welcome"]}`,
`{"action":"hangup","code":486,"reason":"Busy Here"}`, or `{"action":"continue"}`
(204 works too) to fall back to `[dialplan]`. Errors and timeouts also fall back.

Optional WebSocket call control is configured under `[ws]`:

```toml
[ws]
enabled = true
bind_addr = "0.0.0.0:8081"
```

Clients connect to `/ws` and send JSON commands:
`{"id":"1","command":"originate","from":"alice","to":"bob"}` (response carries
`call_id`), then `bridge` (`call_id` + `target_call_id`), `transfer` (`call_id` +
`target`, optional `leg`), `hold`/`unhold` (`call_id`, optional `leg`), `play`
(`call_id`, `file`, optional `leg`) or `record` (`call_id`, `file`, optional
`mode` = `mono`/`stereo`). Responses echo `id` with `ok`, `call_id`, `result`
or `error`.

TLS certificate/key files are loaded from PEM and hot-reloaded when their
size/mtime changes (and periodically every `tls_reload_secs`), so renewals
written by an external ACME client such as certbot or lego are picked up
automatically. A built-in ACME client is not implemented yet.

Static accounts and trunks use TOML arrays (all optional; see `config.toml.example`):

```toml
[[auth]]
id = "auth-trunk"
username = "carrier"
password = "secret"
scheme = "sha-256"

[[endpoint]]
id = "ep-trunk"
auths = ["auth-trunk"]
caller_id = "<sip:+15550000000@pbx.example>"

[[identify]]
id = "id-carrier"
endpoint = "ep-trunk"
ip = "203.0.113.0/24"

[[trunk]]
id = "carrier"
endpoint = "ep-trunk"
direction = "both"
targets = ["203.0.113.10:5060", "203.0.113.11:5060"]
prefixes = ["1", "+62"]
caller_id = "<sip:+15550000000@pbx.example>"
max_cps = 5
max_concurrent = 20
```

### Fail2ban log integration

Security events are emitted as single lines with the `SECURITY` prefix:

```
SECURITY auth_failure ip=203.0.113.10 username=alice
SECURITY auth_banned ip=203.0.113.10 failures=5 ban_seconds=600
SECURITY rate_limited ip=203.0.113.20 retry_after=10
SECURITY acl_denied ip=192.0.2.10
```

Example `/etc/fail2ban/filter.d/rusterisk-sip.conf`:

```ini
[Definition]
failregex = ^.*SECURITY auth_failure ip=<HOST> username=
ignoreregex =
```

Example jail:

```ini
[rusterisk-sip]
enabled = true
filter = rusterisk-sip
logpath = /var/log/rusterisk.log
maxretry = 5
bantime = 600
```

### Console tenant mode (R-907)

Tenant mode is off by default. To enable it, keep `[ws] enabled = true`, configure console authentication, and use a randomly generated `ws.jwt_secret` of at least 32 bytes. Add a persistent SQLite path (with an existing, writable parent directory) and explicitly allowlist an existing console administrator to bootstrap the tenant registry:

```toml
[tenancy]
state_path = "./tenants.sqlite"
platform_subjects = ["admin"]
```

Use exact subjects from `GET /api/v1/auth/me` (`username`), including `oidc:` or `saml:` for federated accounts. Being allowlisted does not grant extra console permissions. Keep `tenants.sqlite` in your operational backups; the PBX storage backup does not include this separate database.

| Tenant API | Access |
| --- | --- |
| `GET /api/v1/tenants` | Signed-in console users. Returns console scope and tenant rows visible to the account. |
| `GET /api/v1/tenants/:id` | Platform `config:read`, or a member of that tenant. |
| `POST /api/v1/tenants` with `{ "id", "name" }` | Platform `config:write`. IDs use lowercase ASCII letters, digits, and internal hyphens. |
| `PATCH /api/v1/tenants/:id` with `{ "name" }` | Platform `config:write`, or an `admin` of that tenant. |
| `GET /api/v1/tenants/:id/members` | Platform `config:read`. |
| `PUT` / `DELETE /api/v1/tenants/:id/members` | Platform `config:write`. PUT takes `subject` and `role` (`admin` or `viewer`); DELETE takes `subject`. |

Tenant membership changes apply to subsequent requests even if the user keeps the same JWT. Non-platform accounts can use the tenant panel and `/api/v1/auth/me`, but cannot use global console APIs, WebSocket call control, or WebRTC. API keys cannot access the console in tenant mode. The separate device-authenticated `/provision/` endpoint remains unchanged. When tenant mode is off, the tenant list reports `enabled: false` and existing console access rules still apply.

`[tenancy]` on its own separates console access and the tenant registry, not SIP traffic. The separate [`[[sip_lab_tenant]]` pilot](docs/configuration.md#sip_lab_tenant-experimental-loopback-only) isolates tenant SIP, media, and data within its supported configurations. It does not make the default listener tenant-aware or preserve active calls across restart.

## Docker & Release

```powershell
docker build -t rusterisk:local .
docker run --rm -p 5060:5060/udp -p 5060:5060/tcp -p 8081:8081 -p 9090:9090 rusterisk:local
```

The image builds `pbx-server` with `--locked` and runs as non-root `rusterisk`
with `/etc/rusterisk/config.toml` copied from `config.toml.example`
(`RUSTERISK_CONFIG`). Mount your own config with
`-v ${PWD}\config.toml:/etc/rusterisk/config.toml:ro`.

Tag `vX.Y.Z` and push to trigger `.github/workflows/release.yml`, which builds
Linux and Windows binaries, packages `rusterisk-<version>-<platform>.tar.gz` /
`.zip` with `config.toml.example`, README and licenses, writes `.sha256`
checksums, publishes a GitHub release and pushes a GHCR image. Local packaging:

```powershell
.\scripts\package-release.ps1 -Version 0.1.0
```

On Linux/macOS use `bash scripts/package-release.sh 0.1.0`.

### Backup and restore

```powershell
.\pbx-server.exe backup --config config.toml --out backups\2026-12-24
.\pbx-server.exe restore --config config.toml --from backups\2026-12-24
```

Backups contain a consistent SQLite snapshot (`storage.db`), `recordings/`,
`config.toml` and `manifest.json`. Stop the server before restoring. PostgreSQL
deployments use `pg_dump`/`pg_restore` (see [docs/operations.md](docs/operations.md)).

## Documentation

- [docs/quickstart.md](docs/quickstart.md) — Docker to first call
- [docs/configuration.md](docs/configuration.md) — full configuration reference
- [docs/api.md](docs/api.md) — REST, RBAC, WebSocket, WebRTC, webhook and metrics API
- [docs/operations.md](docs/operations.md) — backup/restore, upgrade, troubleshooting
- [docs/loadtest.md](docs/loadtest.md) — reproducible 100/500/1000/5000-call load test results and commands

## Tests

```powershell
cargo test --workspace --no-fail-fast          # all unit + integration tests
cargo test -p pbx-sip --test ai_bridge          # AI dialplan: TTS/STT, barge-in, keyword transfer and RTP bridging
cargo test -p pbx-ai-bridge                     # AI bridge audio tap, STT transcript and TTS events
cargo test -p pbx-server transcribe             # offline WAV transcription + transcript persistence
cargo test -p pbx-api --test transcripts        # transcript REST query/RBAC and live WebSocket event
cargo test -p pbx-loadtest                      # load harness unit + smoke (10 media + 10 signaling calls)
cargo test -p pbx-acd --lib field_crypto        # AES-256-GCM field cipher roundtrip/errors
cargo test -p pbx-media --lib capture           # pcap writer and relay RTP capture
cargo test -p pbx-sip --test packet_capture     # handler attaches RTP capture per Call-ID
cargo test -p pbx-sip --test restart_recovery   # registrar/dialog restore + BYE after restart
cargo test -p pbx-sip --test drain_mode         # graceful drain: 503 new INVITE, active call/REGISTER continue, originate rejected
cargo test -p pbx-api --test drain_ready        # /ready 503 while draining and POST /api/v1/admin/drain RBAC
cargo test -p pbx-server --bin pbx-server cluster # cluster protocol, heartbeat/lease election, locator + CDR gate, drain release
cargo test -p pbx-server --bin pbx-server drain # drain tracker state machine
cargo test -p pbx-license                      # Ed25519 license sign/verify, trial/grace/expiry, state files
cargo test -p pbx-sip --test license_enforcement # 403 expired, 503 call limit + recovery, invalid token blocks originate
cargo test -p pbx-api --test license_status   # GET /api/v1/license RBAC, licensed/trial payloads, 503 unconfigured
cargo test -p pbx-server --bin pbx-server license # [license] config, token activation, trial state persistence
cargo test -p pbx-voicemail                     # mailbox/WAV store, MWI body, STT hook and SMTP email units
cargo test -p pbx-sip --test voicemail          # dialplan Voicemail recording/DTMF/BYE finalize and MWI SUBSCRIBE/NOTIFY
cargo test -p pbx-api --test voicemail          # voicemail console API RBAC, greeting/message ops, 503 unconfigured
cargo test -p pbx-server voicemail_worker       # STT transcript persistence + SMTP delivery worker
cargo test -p pbx-sip --test sip_handler_scenarios
cargo test -p pbx-sip --test anti_hijack
cargo test -p pbx-sip --test security_policy
cargo test -p pbx-sip --test trunk_routing
cargo test -p pbx-sip --test transport_tls
cargo test -p pbx-sip --test ws_transport
cargo test -p pbx-sip --test nat_traversal
cargo test -p pbx-sip --test srtp_sdes
cargo test -p pbx-sip --test sdp_multiline
cargo test -p pbx-fax                          # internal unit tests (T.30, UDPTL, image)
cargo test -p pbx-fax --test t38_reception     # T.38 → T.30 integration scenarios (S1–S7)
cargo test -p pbx-media                        # codecs, DTMF, SDP/SRTP/STUN/TURN, RTP relay
cargo test -p pbx-media --test codec_relay     # codec transcoding through the RTP relay
cargo test -p pbx-media --test dtmf_relay      # RFC 4733 injection and payload-type rewrite
cargo test -p pbx-media --test jitter_relay    # buffered playout, reordering and PLC concealment
cargo test -p pbx-media --test playback_relay  # playlist playback toward a leg, stop on demand
cargo test -p pbx-media --test recording_relay # both-leg capture into a WAV file
cargo test -p pbx-media --test conference_bridge # three-party RTP mixing
cargo test -p pbx-acd                          # ACD queues, SQLite store round-trips and WAV-backed MoH
cargo test -p pbx-sip --test acd_queue         # dialplan Queue → ACD agent round-robin routing
cargo test -p pbx-sip --test codec_negotiation # endpoint codec negotiation + transcoding over SIP
cargo test -p pbx-sip --test dtmf_bridge       # INFO → RFC 4733 bridging over SIP dialogues
cargo test -p pbx-sip --test dialplan_routing # dialplan routing, IVR playback and recording
cargo test -p pbx-sip --test routing_webhook  # HTTP routing webhook decisions and fallback
cargo test -p pbx-api --test ws_control       # WebSocket control originate/bridge/hold/play/record
cargo test -p pbx-api --test console_rbac     # web console, JWT RBAC, WS auth, WebRTC signaling and /metrics
cargo test -p pbx-api                          # metrics, telemetry, webhook HMAC/retry/filter and API units
cargo test -p pbx-server                       # server config, JSON logging, metrics pump, webhook/CDR and storage writers
cargo test -p pbx-server --test release_packaging # Dockerfile/release workflow checks and archive packaging
cargo test -p pbx-server backup                # SQLite + recordings backup/restore round-trip
cargo test -p pbx-dialplan                    # dialplan parser/engine units
cargo check --workspace                        # verify the whole workspace
```

Current verified baseline: `cargo test --workspace --no-fail-fast` reports
**447 passed, 0 failed, 0 ignored** (includes 15 R-903 voicemail tests; the
working tree also contains concurrent R-904 audit-log changes). Digest auth (MD5/SHA-256) is wired into
the handler via `SipHandler::with_accounts(EndpointStore)`, ACL/rate-limit/
fail2ban via `SipHandler::with_security(SecurityPolicy)`, trunk routing/
caller ID/failover/CPS+concurrency limits via `[[trunk]]` server config,
UDP/TCP/TLS/WS/WSS listeners with hot-reloaded TLS certificates via
`TransportHub`, the str0m WebRTC SFU offer/answer API plus `[webrtc]`
server lifecycle, NAT rport/symmetric RTP/STUN plus minimal `[turn]`
relay, SDES SRTP (`a=crypto`) per-leg key termination with DTLS-SRTP
keying, multi m-line SDP rewrite with per-stream RTP relays plus RTCP
SR/RR/BYE framing/forwarding, the codec engine (G.711 µ-law/A-law,
G.722, Opus) with per-stream RTP transcoding driven by `[[endpoint]] codecs`
negotiation, DTMF handling (RFC 4733 telephone-events, INFO parsing and
INFO→RTP bridging, in-band detection), dialplan-driven routing/IVR/
recording via `[dialplan]` (pushed to `SipHandler::with_dialplan`), ACD queue
routing (`[[queue]]`/`[[agent]]` loaded into `AcEngine`, dialplan `Queue(name)`
round-robin to registered agents via `SipHandler::with_acd`), the
`[router]` HTTP routing webhook (`SipHandler::with_webhook_router`), outbound
webhook event/CDR delivery (`[webhook]` config: `call_started`,
`channel_state_changed`, `call_ended`, `cdr_generated`, `cdr_batch`, HMAC-SHA256
signing, retries), SQLite/PostgreSQL persistence (`[storage] url`: endpoint
loading plus CDR/CEL/recording metadata written from the event bus), the
`[ws]` WebSocket call-control server + embedded console (`CallController`,
JWT RBAC via `[[ws.user]]`/`ws.jwt_secret`, and WebRTC offer/answer signaling
against the live SFU), observability (`[logging]` text/JSON output,
`[metrics]` Prometheus counters on a standalone listener and console `/metrics`,
plus optional OTLP trace spans), and graceful drain for upgrades
(`[upgrade] drain_timeout_secs`, `SipHandler` rejects new INVITEs/originates
while existing calls finish, `/ready` 503 + `POST /api/v1/admin/drain`, cluster
node marked `draining`, CDR lease released on exit), and offline-signed
licensing (`pbx-license`: Ed25519 tokens, trial/grace evaluation, call-admission
enforcement, `pbx-server license keygen|sign|verify|status|activate`, console
`GET /api/v1/license`), and voicemail (`pbx-voicemail`: mailboxes/greetings/WAV
messages, MWI `message-summary`, STT transcript hook + SMTP email,
`Voicemail(mailbox)` local answer with SIP INFO DTMF controls, RFC 3842
SUBSCRIBE/NOTIFY, background transcription/email worker, console
`/api/v1/voicemail/*` with `voicemail:read`/`voicemail:write` RBAC); suites live in
`crates/pbx-sip/tests/` (`digest_auth.rs`,
`anti_hijack.rs`, `security_policy.rs`, `trunk_routing.rs`, `transport_tls.rs`,
`ws_transport.rs`, `nat_traversal.rs`, `srtp_sdes.rs`, `sdp_multiline.rs`,
`codec_negotiation.rs`, `dtmf_bridge.rs`, `dialplan_routing.rs`,
`routing_webhook.rs`, `acd_queue.rs`, `drain_mode.rs`, `license_enforcement.rs`,
`voicemail.rs`),
`crates/pbx-api/tests/ws_control.rs` / `drain_ready.rs` / `license_status.rs` /
`voicemail.rs`,
`crates/pbx-media/tests/codec_relay.rs` / `dtmf_relay.rs` / `jitter_relay.rs` /
`playback_relay.rs` / `recording_relay.rs` / `conference_bridge.rs`, and all 20
permanent SIP handler scenarios are active green.

The scenarios in `crates/pbx-fax/tests/t38_reception.rs` cover: HDLC roundtrip,
DIS→DCS + modulation negotiation, TCF→CFR / EOP→MCF / DCN→Idle, multi-page MPS,
panic-free `handle_udptl_packet`, UDPTL loopback, and gateway session registration.

CI (`.github/workflows/ci.yml`) runs `cargo fmt --all -- --check`,
`cargo check --workspace`, `cargo clippy --workspace --all-targets`, and
`cargo test --workspace --no-fail-fast` on Ubuntu and Windows.

> Windows/MSVC note: native crates pulling in `aws-lc-sys` via `str0m` must be
> compiled with MSVC `cl.exe`. If MinGW gcc is on PATH, `cc-rs` can pick it and
> linking fails with `LNK2019`/`LNK1120`. Load the MSVC environment and point
> `CC`/`CXX` at `cl.exe` before running tests:
>
> ```powershell
> cmd /c '"C:\Program Files (x86)\Microsoft Visual Studio\2022\BuildTools\VC\Auxiliary\Build\vcvars64.bat" && set CC=cl.exe && set CXX=cl.exe && cargo test --workspace --no-fail-fast'
> ```
>
> The CI workflow does the equivalent on `windows-latest` via
> `ilammy/msvc-dev-cmd`.

## Tech Stack

| Concern | Choice |
|---|---|
| Async runtime | `tokio`, `tokio-util`, `bytes`, `dashmap`, `futures-util` |
| SIP & signaling | hand-written sans-I/O parser/serializer + `uuid` v7 |
| WebRTC & media | `str0m`, `str0m-proto`, `str0m-rust-crypto`, `opus`, `hound`, `symphonia` |
| API & serialization | `axum`, `tonic`/`prost`, `serde`, `serde_json`, `toml` |
| Storage | `sqlx` (PostgreSQL/SQLite) for CDR & state |
| Observability | `tracing`, `tracing-subscriber`, `prometheus`, OpenTelemetry |
| Fax | `tiff`, `image`, `printpdf` |

## Non-Goals

Deliberately **out of scope** (outside the IP subset of Asterisk):

- DAHDI / TDM / FXO / FXS / PRI / SS7 / ISDN, any analog hardware drivers
- Legacy `chan_sip` (deprecated in Asterisk)
- Licensed codecs (G.729 — use Opus), Skinny/SCCP, H.323, MGCP, Jingle, XMPP

## Roadmap

The detailed work plan (Phase 3 dialplan & dialogs, Phase 4 media/codecs,
Phase 5 ACD, Phase 6 voicemail, Phase 7 fax, Phase 8 AMI/ARI/presence,
Phase 9 CDR/persistence, Phase 10 observability, Phase 11 security)
lives in [`ASTERISK_PARITY_ROADMAP.md`](ASTERISK_PARITY_ROADMAP.md).
Work proceeds crate by crate, one task per commit, confirmed before moving to the next phase.

## License

Dual-licensed under either of:

- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

as declared in the workspace `Cargo.toml`.
