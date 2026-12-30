# Task Checklist: 1:1 Asterisk Feature Parity

## Roadmap 1: Core PBX Foundation

### Phase 1.1: Enhanced Call State Machine (`pbx-sip`)
- [x] Task 1.1.1: Dialog state machine — Early/Confirmed/Terminated states
- [ ] Task 1.1.2: Re-INVITE handling — hold/resume, codec renegotiation
- [ ] Task 1.1.3: REFER (blind/attended transfer) + NOTIFY
- [ ] Task 1.1.4: REPLACES (call pickup) header handling
- [ ] Task 1.1.5: PRACK (RFC 3262) reliable provisional responses
- [ ] Task 1.1.6: UPDATE (RFC 3311) session refresh
- [ ] Task 1.1.7: INFO method (DTMF RFC 4733, app data)

### Phase 1.2: Dialplan Engine (`pbx-dialplan` — new crate)
- [ ] Task 1.2.1: Crate scaffold + AST parser (extensions.conf syntax)
- [ ] Task 1.2.2: Pattern matching (`_X.`, `_NXXNXXXXXX`, `_+X.`)
- [ ] Task 1.2.3: Priority execution, Goto, GotoIf, ExecIf, Return
- [ ] Task 1.2.4: Variable system (`${EXTEN}`, `${CALLERID}`, `${CHANNEL}`, `${UNIQUEID}`)
- [ ] Task 1.2.5: Core functions (CALLERID, CHANNEL, STRFTIME, DB, ODBC)
- [ ] Task 1.2.6: Subroutines (Gosub, Return, StackPop, Local channel)
- [ ] Task 1.2.7: Async AGI/AMI compatibility layer (stub)

### Phase 1.3: Multi-Transport SIP Channel Driver (`pbx-sip`)
- [ ] Task 1.3.1: Endpoint/AOR/Auth/Identify separation (pjsip-style)
- [ ] Task 1.3.2: TCP/TLS transport + certificate loading (rustls)
- [ ] Task 1.3.3: WebSocket (WS/WSS) transport for WebRTC gateway
- [ ] Task 1.3.4: Outbound registration (trunk registration)
- [ ] Task 1.3.5: Transport selection logic (UDP/TCP/TLS/WS per endpoint)

**Checkpoint: Roadmap 1 Complete**
- [ ] `cargo check --workspace` clean
- [ ] `cargo test --workspace` passes
- [ ] Manual test: 2 softphones (UDP+WS), dialplan call, hold/resume, transfer
- [ ] Trunk registers to provider, inbound/outbound works

---

## Roadmap 2: Media & Call Center

### Phase 2.1: Codec & RTP/RTCP Hardening (`pbx-media`)
- [ ] Task 2.1.1: Opus encoder/decoder (fullband, stereo, FEC, DTX)
- [ ] Task 2.1.2: G.711 pass-through + transcoding pipeline stub
- [ ] Task 2.1.3: RTCP SR/RR generation + parsing (RFC 3550)
- [ ] Task 2.1.4: RTCP XR (RFC 3611) VoIP metrics
- [ ] Task 2.1.5: NACK (RFC 4585) + PLI/FIR for video
- [ ] Task 2.1.6: Adaptive jitter buffer (per-stream)
- [ ] Task 2.1.7: SRTP/DTLS-SRTP (rustls + srtp crate)

### Phase 2.2: Conferencing Bridge (`pbx-confbridge` — new crate)
- [ ] Task 2.2.1: Audio mixing engine (fixed-point, SIMD)
- [ ] Task 2.2.2: Video SFU (str0m/webrtc) — simulcast, SVC
- [ ] Task 2.2.3: DTMF detection (RFC 4733 + in-band Goertzel)
- [ ] Task 2.2.4: Recording, mute/unmute, admin kick, MOH on hold
- [ ] Task 2.2.5: Dynamic join/leave, user menus

### Phase 2.3: ACD Queue Engine (`pbx-acd` — new crate)
- [ ] Task 2.3.1: Queue strategies (ringall, leastrecent, fewestcalls, roundrobin, rrmemory, linear, wrandom)
- [ ] Task 2.3.2: Skill-based routing
- [ ] Task 2.3.3: Agent state machine + pause/unpause with reason codes
- [ ] Task 2.3.4: Announcements (position, hold-time, periodic)
- [ ] Task 2.3.5: Call recording (per-queue/agent/on-demand)
- [ ] Task 2.3.6: Queue callbacks (virtual queue)
- [ ] Task 2.3.7: Real-time stats WebSocket push

### Phase 2.4: Music on Hold (`pbx-moh` — new crate)
- [ ] Task 2.4.1: File-based MoH (MP3/Ogg/Opus/WAV) with caching
- [ ] Task 2.4.2: Live stream input (HTTP/RTMP/Shoutcast)
- [ ] Task 2.4.3: Per-class MoH, random/sequential modes

**Checkpoint: Roadmap 2 Complete**
- [ ] `cargo check --workspace` clean
- [ ] `cargo test --workspace` passes
- [ ] Manual test: 3-way conference (audio+video), hold with MOH, queue with 2 agents, callback
- [ ] SRTP media flow verified via Wireshark

---

## Wholesale: R-1004

- [x] Record per-tenant carrier attempt outcomes and answered durations; verify ASR/ACD accounting, retry attribution, and isolation.
- [x] Add the breaker policy and apply it to initial and retry selection; verify cooldown, a single recovery probe, and exhaustion without global fallback.
- [x] Connect outbound INVITE timeouts to failover; verify late responses and call-admission release.
- [x] Run targeted tests and the binary loopback smoke test; document the lab configuration and limitations.

## Wholesale: R-1005

- [x] Decide the lab pricing policy: separate retail deck, cumulative charge rounded up to one micro-unit.
- [x] Persist tenant credit, reservations, and settlement in SQLite; test concurrent spend, idempotency, and tenant isolation.
- [x] Persist a separate retail rate deck per tenant and pin the selected retail rate to the reservation.
- [x] Extend paid time atomically up to available funds, checkpoint usage, and recover interrupted reservations once.
- [x] Enforce reservation, charging from answer, release on failure, and live cutoff on the ranked UDP route.
- [x] Verify lab restart recovery, linkage to the interrupted CDR, and tenant separation in the binary smoke test.

## Wholesale: R-1006

- [x] Define the lab tax and invoice rounding policy: explicit flat tax, subtotal and tax rounded half up in billing minor units.
- [x] Persist postpaid credit limits and move tax-aware holds to unbilled exposure atomically.
- [x] Move invoiced usage into unpaid exposure atomically and apply trusted settlement idempotently.
- [x] Issue immutable, idempotent monthly lab invoices with tax snapshots and CDR-linked items.
- [x] Connect postpaid credit admission, pinned pricing, and recovery to the ranked UDP listener; verify tenant CDR reconciliation in the binary smoke test.

## Wholesale: R-1007

- [x] Bound authenticated INVITEs per tenant by CPS and concurrent calls; verify rolling-window behavior and slot release after BYE.
- [x] Apply optional limits per mapped tenant carrier to initial selection and failover without changing global trunk policy.
- [x] Verify carrier slot transfer and release on final failure, CANCEL, timeout, billing cutoff, and BYE using targeted SIP tests and the binary smoke test.

## Wholesale: R-1008

- [x] Persist the wholesale rate of the answering carrier for billed lab calls, including after failover.
- [x] Reconcile retail charge, measured duration, and wholesale cost by tenant and CDR UUID; retain recovery and missing-data states.
- [x] Verify margin totals and reconciliation across multiple carriers and tenants; document the lab scope.

## Wholesale: R-1009

- [x] Expose read-only tenant balance and billed CDRs with explicit billing permission, membership checks, integer-safe money fields, and bounded cursor pagination.
- [x] Reuse the existing tenant rate deck and routing preview APIs; verify authorization, revocation, tenant isolation, and pagination over HTTP.

## Roadmap 3: Advanced Features & Operations

### Phase 3.1: Voicemail (`pbx-voicemail` — new crate)
- [ ] Task 3.1.1: Storage backends (SQLite, PostgreSQL, IMAP)
- [ ] Task 3.1.2: Greetings (unavailable, busy, name, temp)
- [ ] Task 3.1.3: Message ops (play, delete, save, forward, reply)
- [ ] Task 3.1.4: MWI (NOTIFY + SUBSCRIBE, RFC 3842)
- [ ] Task 3.1.5: Email integration (SMTP, attachments)
- [ ] Task 3.1.6: Voicemail-to-text hook (STT via pbx-ai-bridge)

### Phase 3.2: Fax (`pbx-fax` — new crate)
- [ ] Task 3.2.1: T.38 UDPTL (RFC 4612) pass-through + termination
- [ ] Task 3.2.2: T.30 state machine (TX/RX), error correction
- [ ] Task 3.2.3: PDF/TIFF output (lopdf / tiff crate)
- [ ] Task 3.2.4: Inbound routing (DID → email / folder / printer)

### Phase 3.3: External Interfaces
- [ ] Task 3.3.1: AMI server (`pbx-ami`) — TCP/TLS, auth, Action/Event parity
- [ ] Task 3.3.2: ARI server (`pbx-ari`) — REST + WS, Swagger/OpenAPI
- [ ] Task 3.3.3: SIP Presence/BLF — PUBLISH/NOTIFY, dialog-info+xml (RFC 4235)
- [ ] Task 3.3.4: Webhooks/Event Bus — HTTP callbacks, HMAC signing, retry

### Phase 3.4: Data & Persistence
- [ ] Task 3.4.1: CDR (PostgreSQL, SQLite, CSV, ODBC) — batch async writer
- [ ] Task 3.4.2: CEL — structured event logging
- [ ] Task 3.4.3: Realtime (ARA) — PostgreSQL/MySQL/SQLite for endpoints/queues/voicemail
- [ ] Task 3.4.4: Config migration tool (extensions.conf → DSL / DB)

### Phase 3.5: Observability & Operations
- [ ] Task 3.5.1: Prometheus metrics (all subsystems)
- [ ] Task 3.5.2: OpenTelemetry traces (SIP transactions, media flows)
- [ ] Task 3.5.3: Structured JSON logging (tracing), log levels per module
- [ ] Task 3.5.4: Health checks, graceful shutdown (drain calls)
- [ ] Task 3.5.5: CLI (`pbx-ctl`) — core show channels, sip show peers, queue show, confbridge list

### Phase 3.6: Security & Hardening
- [ ] Task 3.6.1: SIP digest auth (MD5, SHA-256, SHA-512-256)
- [ ] Task 3.6.2: TLS 1.3 only, cert auto-reload (ACME/Let's Encrypt)
- [ ] Task 3.6.3: Rate limiting (per IP, per endpoint, token bucket)
- [ ] Task 3.6.4: STIR/SHAKEN (Identity headers, verification)
- [ ] Task 3.6.5: Fail2ban log format integration

**Checkpoint: Roadmap 3 Complete (1:1 Parity)**
- [ ] `cargo check --workspace` clean
- [ ] `cargo test --workspace` passes
- [ ] Full integration test: SIPp, WebRTC browser, AMI/ARI clients
- [ ] Load test: 1000 registrations, 200 concurrent calls
- [ ] Documentation: config reference, CLI reference, API spec