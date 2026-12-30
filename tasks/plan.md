# Implementation Plan: 1:1 Asterisk Feature Parity (Rusterisk)

## Overview
Build a pure-IP, Rust-native IP-PBX with full feature parity to Asterisk 20+ (SIP/VoIP subset). This plan breaks the massive scope into 3 sequential roadmaps, each delivering a working, testable subsystem.

**Base commit:** `219748b` (Phase 1/2 baseline: SIP registrar, B2BUA-lite, RTP relay)  
**Branch:** `feature/asterisk-parity`  
**Runtime:** Rust 1.100+, MSVC on Windows, Linux CI target

---

## Architecture Decisions

| Decision | Rationale |
|----------|-----------|
| **Sans-I/O protocol cores** | Deterministic, testable, no lock contention across `.await` |
| **One crate per subsystem** | Clean boundaries, parallelizable, replaceable |
| **`DashMap` + `mpsc` for state** | Lock-free reads, no `Mutex` across `.await` |
| **`thiserror` in libs, `anyhow` in binary** | Proper error handling without `.unwrap()` in prod paths |
| **No DAHDI/TDM/legacy** | Pure IP focus; PSTN via SIP trunks/gateways only |
| **Vertical slices per roadmap** | Each roadmap delivers end-to-end working features |

---

## Roadmap 1: Core PBX Foundation (Weeks 1-4)
*Goal: A working PBX with dialplan, call control, and multi-transport SIP*

### Phase 1.1: Enhanced Call State Machine (`pbx-sip`)
- [ ] **Task 1.1.1:** Dialog state machine — Early/Confirmed/Terminated states, RFC 3261 compliant
- [ ] **Task 1.1.2:** Re-INVITE handling — hold/resume (a=sendonly/inactive), codec renegotiation
- [ ] **Task 1.1.3:** REFER (blind/attended transfer) + NOTIFY subscription
- [ ] **Task 1.1.4:** REPLACES (call pickup) header handling
- [ ] **Task 1.1.5:** PRACK (RFC 3262) for reliable provisional responses
- [ ] **Task 1.1.6:** UPDATE (RFC 3311) for session refresh
- [ ] **Task 1.1.7:** INFO method (DTMF RFC 4733, application data)

### Phase 1.2: Dialplan Engine (`pbx-dialplan` — new crate)
- [ ] **Task 1.2.1:** Crate scaffold + AST parser for `extensions.conf`-compatible syntax
- [ ] **Task 1.2.2:** Pattern matching (`_X.`, `_NXXNXXXXXX`, `_+X.`)
- [ ] **Task 1.2.3:** Priority execution, `Goto`, `GotoIf`, `ExecIf`, `Return`
- [ ] **Task 1.2.4:** Variable system (`${EXTEN}`, `${CALLERID}`, `${CHANNEL}`, `${UNIQUEID}`)
- [ ] **Task 1.2.5:** Core functions: `CALLERID()`, `CHANNEL()`, `STRFTIME()`, `DB()`, `ODBC_*()`
- [ ] **Task 1.2.6:** Subroutines: `Gosub`, `Return`, `StackPop`, `Local` channel
- [ ] **Task 1.2.7:** Async AGI/AMI compatibility layer (stub for Phase 3)

### Phase 1.3: Multi-Transport SIP Channel Driver (`pbx-sip`)
- [ ] **Task 1.3.1:** Endpoint/AOR/Auth/Identify separation (pjsip-style config)
- [ ] **Task 1.3.2:** TCP/TLS transport + certificate loading (rustls)
- [ ] **Task 1.3.3:** WebSocket (WS/WSS) transport for WebRTC gateway
- [ ] **Task 1.3.4:** Outbound registration (trunk registration to upstream providers)
- [ ] **Task 1.3.5:** Transport selection logic (UDP/TCP/TLS/WS per endpoint)

**Checkpoint: Roadmap 1 Complete**
- [ ] `cargo check --workspace` clean
- [ ] `cargo test --workspace` passes
- [ ] Manual test: Two softphones register (UDP+WS), call via dialplan, hold/resume, transfer
- [ ] Trunk registers to external SIP provider, inbound/outbound calls work

---

## Roadmap 2: Media & Call Center (Weeks 5-10)
*Goal: Production-grade media handling, conferencing, and queue engine*

### Phase 2.1: Codec & RTP/RTCP Hardening (`pbx-media`)
- [ ] **Task 2.1.1:** Opus encoder/decoder integration (fullband, stereo, FEC, DTX)
- [ ] **Task 2.1.2:** G.711 (PCMU/PCMA) pass-through + transcoding pipeline stub
- [ ] **Task 2.1.3:** RTCP SR/RR generation + parsing (RFC 3550)
- [ ] **Task 2.1.4:** RTCP XR (RFC 3611) — VoIP metrics (jitter, loss, RTT)
- [ ] **Task 2.1.5:** NACK (RFC 4585) + PLI/FIR for video
- [ ] **Task 2.1.6:** Adaptive jitter buffer (per-stream, configurable)
- [ ] **Task 2.1.7:** SRTP/DTLS-SRTP (rustls + `srtp` crate)

### Phase 2.2: Conferencing Bridge (`pbx-confbridge` — new crate)
- [ ] **Task 2.2.1:** Audio mixing engine (fixed-point, SIMD, variable participants)
- [ ] **Task 2.2.2:** Video SFU (str0m/webrtc) — simulcast, SVC layer forwarding
- [ ] **Task 2.2.3:** DTMF detection (RFC 4733 + in-band Goertzel)
- [ ] **Task 2.2.4:** Recording (Opus/WAV), mute/unmute, admin kick, MOH on hold
- [ ] **Task 2.2.5:** Dynamic join/leave, user menus (`*`, `#` controls)

### Phase 2.3: ACD Queue Engine (`pbx-acd` — new crate)
- [ ] **Task 2.3.1:** Queue strategies: ringall, leastrecent, fewestcalls, roundrobin, rrmemory, linear, wrandom
- [ ] **Task 2.3.2:** Skill-based routing (agent skills ↔ caller requirements)
- [ ] **Task 2.3.3:** Agent state machine + pause/unpause with reason codes
- [ ] **Task 2.3.4:** Announcements: position, hold-time, periodic (integrate `pbx-moh`)
- [ ] **Task 2.3.5:** Call recording (per-queue/agent/on-demand)
- [ ] **Task 2.3.6:** Queue callbacks (virtual queue, webhook on agent available)
- [ ] **Task 2.3.7:** Real-time stats WebSocket push

### Phase 2.4: Music on Hold (`pbx-moh` — new crate)
- [ ] **Task 2.4.1:** File-based MoH (MP3/Ogg/Opus/WAV) with in-memory caching
- [ ] **Task 2.4.2:** Live stream input (HTTP/RTMP/Shoutcast)
- [ ] **Task 2.4.3:** Per-class MoH, random/sequential modes

**Checkpoint: Roadmap 2 Complete**
- [ ] `cargo check --workspace` clean
- [ ] `cargo test --workspace` passes
- [ ] Manual test: 3-way conference (audio+video), hold with MOH, queue with 2 agents, callback
- [ ] SRTP media flow verified via Wireshark

---

## Roadmap 3: Advanced Features & Operations (Weeks 11-16)
*Goal: Voicemail, Fax, external interfaces, observability, security*

### Phase 3.1: Voicemail (`pbx-voicemail` — new crate)
- [ ] **Task 3.1.1:** Storage backends: SQLite, PostgreSQL, IMAP (configurable)
- [ ] **Task 3.1.2:** Greetings: unavailable, busy, name, temp (per-mailbox)
- [ ] **Task 3.1.3:** Message ops: play, delete, save, forward, reply
- [ ] **Task 3.1.4:** MWI (NOTIFY + SUBSCRIBE, RFC 3842)
- [ ] **Task 3.1.5:** Email integration (SMTP, attachments, templates)
- [ ] **Task 3.1.6:** Voicemail-to-text hook (STT via `pbx-ai-bridge`)

### Phase 3.2: Fax (`pbx-fax` — new crate)
- [ ] **Task 3.2.1:** T.38 UDPTL (RFC 4612) pass-through + termination
- [ ] **Task 3.2.2:** T.30 state machine (TX/RX), error correction
- [ ] **Task 3.2.3:** PDF/TIFF output (via `lopdf` / `tiff` crate)
- [ ] **Task 3.2.4:** Inbound routing (DID → email / folder / printer)

### Phase 3.3: External Interfaces
- [ ] **Task 3.3.1:** AMI server (`pbx-ami` crate) — TCP/TLS, auth, Action/Event parity
- [ ] **Task 3.3.2:** ARI server (`pbx-ari` crate) — REST + WS, Swagger/OpenAPI
- [ ] **Task 3.3.3:** SIP Presence/BLF — PUBLISH/NOTIFY, dialog-info+xml (RFC 4235)
- [ ] **Task 3.3.4:** Webhooks/Event Bus — HTTP callbacks, HMAC signing, retry/backoff

### Phase 3.4: Data & Persistence
- [ ] **Task 3.4.1:** CDR (PostgreSQL, SQLite, CSV, ODBC) — batch async writer
- [ ] **Task 3.4.2:** CEL — structured event logging, queryable
- [ ] **Task 3.4.3:** Realtime (ARA) — PostgreSQL/MySQL/SQLite for endpoints/queues/voicemail
- [ ] **Task 3.4.4:** Config migration tool (`extensions.conf` → DSL / DB)

### Phase 3.5: Observability & Operations
- [ ] **Task 3.5.1:** Prometheus metrics (all subsystems: SIP, media, queues, confbridge)
- [ ] **Task 3.5.2:** OpenTelemetry traces (SIP transactions, media flows)
- [ ] **Task 3.5.3:** Structured JSON logging (`tracing`), log levels per module
- [ ] **Task 3.5.4:** Health checks (liveness/readiness), graceful shutdown (drain calls)
- [ ] **Task 3.5.5:** CLI (`pbx-ctl`) — `core show channels`, `sip show peers`, `queue show`, `confbridge list`

### Phase 3.6: Security & Hardening
- [ ] **Task 3.6.1:** SIP digest auth (MD5, SHA-256, SHA-512-256)
- [ ] **Task 3.6.2:** TLS 1.3 only, cert auto-reload (ACME/Let's Encrypt integration)
- [ ] **Task 3.6.3:** Rate limiting (per IP, per endpoint, token bucket)
- [ ] **Task 3.6.4:** STIR/SHAKEN (Identity headers, verification)
- [ ] **Task 3.6.5:** Fail2ban log format integration

**Checkpoint: Roadmap 3 Complete (1:1 Parity Achieved)**
- [ ] `cargo check --workspace` clean
- [ ] `cargo test --workspace` passes
- [ ] Full integration test suite: SIPp scenarios, WebRTC browser clients, AMI/ARI clients
- [ ] Load test: 1000 concurrent registrations, 200 concurrent calls
- [ ] Documentation: config reference, CLI reference, API spec

---

## Wholesale: R-1004 Carrier health and failover

Scope: extend R-1003's bodyless UDP loopback routing. Keep health in-process and isolated per tenant and carrier. Do not add a global trunk fallback, external trunks, or a media path.

1. **Measure actual attempts.** Count each sent carrier INVITE once, record one terminal outcome, and measure answered duration from `2xx` to dialog end. Compute ASR from answered attempts over eligible completed attempts and ACD from completed answered calls. Document which outcomes enter the denominator. Keep caller cancellation separate from carrier failures. Verify duplicate finals, failed attempts before a successful retry, and overlapping carrier IDs across tenants.
2. **Gate candidates by health.** Use bounded samples and a minimum sample count before applying configurable health thresholds and cooldown. Preserve LCR order among eligible candidates, skip open carriers both on first selection and during retry, and allow one half-open probe after cooldown. A healthy probe closes the breaker; a carrier failure reopens it. If no candidate is eligible, fail the call without taking a global route. Verify state transitions with a fake clock and exercise skip/recovery over UDP.
3. **Handle no response.** The lab timer currently sends retransmissions but discards timeout events. Distinguish outbound INVITE expiry from inbound ACK expiry, then correlate branch and peer to the current carrier attempt before retrying. Retire the old attempt so a late final cannot answer the replacement leg. Verify timeout to next carrier, exhaustion and call-admission release, late responses, explicit `5xx`, and caller cancellation.

Checkpoints: targeted policy and SIP tests after each slice; finish with the binary smoke test using loopback carrier sockets. Treat thresholds as lab policy, not production defaults. ASR and ACD are affected by traffic mix; busy, no-answer and short answered calls are not individually evidence of a carrier outage.

## Wholesale: R-1005 Real-time prepaid billing

Proposed pilot: opt-in for tenant outbound UDP loopback calls only, with test credit in one currency per tenant. A separately configured retail rate deck prices the original normalized destination; carrier decks remain wholesale costs for LCR. Pin the retail quote when the call is admitted so retrying another carrier cannot change what the tenant pays. This pilot does not accept payments or enable external trunks, conversion, tax, or invoicing.

1. **Persist test credit and reservations.** Add a tenant-scoped SQLite ledger with currency-bound integer micro-units. Make test credits, reservations, and settlements atomic and idempotent using server-generated references. Keep balance writes platform-only and reject missing or mismatched pricing, overflow, and concurrent attempts to spend the same balance. Verify transaction races, replay, and tenant isolation against a disposable database.
2. **Enforce prepaid at call admission and during the call.** Reserve spend after SIP authentication and local destination lookup, before sending an outbound INVITE. Charge answered time only using the pinned rate, with cumulative rounding up to one micro-unit rather than rounding every tick. Cancelled and unanswered attempts release the reservation; retries share the reservation. Before continuing past an authorized interval, extend it atomically or end the call and block further prepaid outbound calls until credit is restored. Verify that registered local calls remain unaffected and no path falls back to global trunks.
3. **Recover and reconcile.** Record durable billing checkpoints independently of the asynchronous CDR journal. On restart settle only provable elapsed cost and release the remainder once; do not bill time while the process was down. Verify restart, repeated callbacks, and cost reconciliation. Run a binary smoke test with two tenants and concurrent calls, including one cut off when its credit runs out.

Decision to confirm: use a separate retail deck and cumulative micro-unit rounding for the lab pilot, rather than charging the carrier purchase rate. The cutoff should be enforced by live signaling, not by a later CDR report.

## Wholesale: R-1006 Postpaid credit limits and invoices

Proposed pilot: opt-in postpaid accounts for ranked tenant UDP loopback calls, separate from prepaid accounts. Reuse the pinned retail rate and tenant CDR reference. Keep one currency per account; no conversion, payment integration, or legally compliant tax invoice is claimed.

1. **Credit limit and live exposure.** Reserve credit before sending the first ranked INVITE. Include active reservations, settled but unbilled usage, and unpaid invoice amounts in exposure. Move charges between those buckets atomically so issuing an invoice never releases credit or counts the same usage twice. Include estimated tax in the admission check. Verify concurrent calls, exhausted credit, retry under one reservation, and tenant separation.
2. **Invoice and tax snapshot.** Issue an immutable lab invoice for a closed UTC calendar month with one item per settled CDR, unique per tenant and call. Calculate unbilled exposure per posting month so issuance transfers exactly the same amount. Repeating invoice creation for the same month must not issue a duplicate or re-invoice usage. Post late usage to the next month with no issued invoice, keeping the original CDR end timestamp. Store the tax rate, currency precision, subtotal, tax, and total with the invoice. Proposed rounding: sum usage in micro-units, round the subtotal to the configured billing unit, then apply the explicitly configured tax rate to that subtotal and round once. Use integer arithmetic throughout.
3. **Reconciliation and recovery.** Reconcile all issued lines to the CDR UUID and pinned rate, including interrupted calls settled at the last durable checkpoint. Verify period boundaries, rounding, restart, and that an idempotent operator settlement releases credit only once. Run a lab smoke test with two tenants before calling the pilot complete.

Lab tax policy: configure one flat, exclusive tax rate explicitly for each account, including `0%`. Round the subtotal and then tax half up in the configured minor unit. The admission hold rounds upward to cover the maximum increase in the rounded subtotal and tax. This is a test invoice policy, not a default for any jurisdiction or a production tax document.

## Wholesale: R-1008 Margin and reconciliation

1. Pin the active wholesale rate of the carrier that answered each billed lab call, keyed by tenant and CDR UUID. Never infer the winning carrier from the initial LCR rank or the current rate deck.
2. Record the measured billed duration for the same reference and retain the checkpoint distinction on recovery. Reconcile actual retail charges and wholesale cost separately; show missing facts and incompatible currencies instead of treating either as zero.
3. Provide a tenant-scoped margin report over a bounded period. Separate postpaid invoice tax from retail revenue. Verify failover attribution, tenant isolation, interrupted calls, and reconciliation to invoice and ledger fixtures before enabling a public reporting API.

## Risks and Mitigations

| Risk | Impact | Mitigation |
|------|--------|------------|
| Scope creep / endless parity | High | Strict phase gates; no new crates without checkpoint approval |
| MSVC/FlyEnv toolchain flakiness | Medium | Pin rustc/cargo versions; document exact env setup |
| SRTP/DTLS complexity | High | Use `str0m` (sans-I/O) or `webrtc` crate; defer to Phase 2.1.7 |
| Dialplan parser complexity | Medium | Start with subset; use `pest`/`nom` for grammar; test against real `extensions.conf` |
| Load/performance unknowns | Medium | Benchmark each roadmap; target 10k registrations, 1k calls on modest HW |

---

## Open Questions
1. **Dialplan compatibility level:** Full `extensions.conf` parser vs. Rust-native DSL with migration tool?
2. **Video transcoding:** Required? Or SFU-only (forward only)?
3. **Database:** PostgreSQL-only or multi-backend (SQLite for embedded)?
4. **ACME/Let's Encrypt:** Built-in or external (certbot + reload hook)?
5. **Clippy:** Install component in FlyEnv for CI?