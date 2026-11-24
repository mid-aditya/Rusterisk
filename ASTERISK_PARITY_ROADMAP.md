# Rusterisk — 1:1 Asterisk Feature Parity Roadmap

**Branch:** `feature/asterisk-parity`  
**Goal:** Full feature parity with Asterisk (v20+) as a pure-IP, Rust-native IP-PBX  
**Approach:** Incremental, crate-by-crate, validated per module

---

## Core Architecture (✓ Phase 1-2 baseline)
- [x] Cargo workspace with `pbx-core`, `pbx-sip`, `pbx-media`, `pbx-server`
- [x] SIP registrar (REGISTER, OPTIONS)
- [x] B2BUA-lite (INVITE, ACK, BYE, CANCEL)
- [x] RTP relay with SDP rewriting
- [x] TOML config, UUIDv7 sessions, DashMap registry

---

## Phase 3 — Core PBX Features (Dialplan Equivalent)

### 3.1 Call Control & State Machine
- [ ] Full SIP dialog state machine (Early, Confirmed, Terminated)
- [ ] Re-INVITE handling (hold/resume, codec renegotiation)
- [ ] REFER (attended/blind transfer)
- [ ] REPLACES (call pickup)
- [ ] INFO (DTMF, application data)
- [ ] UPDATE (session refresh)
- [ ] PRACK (reliable provisional responses)

### 3.2 Dialplan / Control Plane (`pbx-dialplan` crate)
- [ ] AST-like DSL parser (extensions.conf compatible syntax)
- [ ] Priority-based execution, `Goto`, `GotoIf`, `ExecIf`
- [ ] Pattern matching (`_X.`, `_NXXNXXXXXX`, etc.)
- [ ] Variables: `${EXTEN}`, `${CALLERID}`, `${CHANNEL}`, `${UNIQUEID}`
- [ ] Functions: `CALLERID()`, `CHANNEL()`, `STRFTIME()`, `DB()`, `ODBC_*()`
- [ ] Subroutines: `Gosub`, `Return`, `StackPop`
- [ ] Macro support (legacy) + `Gosub` (modern)
- [ ] Async AGI/AMI compatibility layer

### 3.3 Channel Drivers (SIP only — no DAHDI)
- [ ] `chan_pjsip` parity: multiple transports (UDP/TCP/TLS/WS/WSS)
- [ ] Endpoint / AOR / Auth / Identify separation
- [ ] Outbound registration (trunk registration)
- [ ] SIP TLS with certificate management
- [ ] WebSocket transport for WebRTC gateway

---

## Phase 4 — Media & Codecs (`pbx-media`)

### 4.1 Codec Support
- [ ] Opus (full bandwidth, stereo, FEC, DTX)
- [ ] G.711 (PCMU/PCMA) — pass-through
- [ ] G.722, G.729 (licensed), iLBC, Speex
- [ ] Video: VP8, VP9, H.264 (packet forwarding only, no transcode)
- [ ] Transcoding pipeline (optional, via `ffmpeg-next` or `rav1e`)

### 4.2 RTP/RTCP
- [ ] RTCP Sender/Receiver Reports (SR/RR)
- [ ] RTCP XR (VoIP metrics, RFC 3611)
- [ ] NACK (RFC 4585) / PLI / FIR for video
- [ ] Jitter buffer (adaptive, per-stream)
- [ ] SRTP/DTLS-SRTP (RFC 3711 / 5764) — `srtp` crate
- [ ] ICE (RFC 8445) — for WebRTC

### 4.3 Conferencing Bridge (`pbx-confbridge`)
- [ ] Audio mixing (fixed-point, SIMD-optimized)
- [ ] Video SFU (str0m / webrtc crate) — simulcast, SVC
- [ ] DTMF detection (RFC 4733) + in-band (Goertzel)
- [ ] Recording (Opus/WAV/MP3), mute/unmute, admin controls
- [ ] Dynamic participant join/leave, kick, MOH

### 4.4 Music on Hold (`pbx-moh`)
- [ ] File-based (MP3/Ogg/Opus/WAV) with caching
- [ ] Live stream input (HTTP/RTMP/SHOUTcast)
- [ ] Per-class MoH, random/sequential modes

---

## Phase 5 — Call Center / ACD (`pbx-acd`)

- [ ] Queue strategies: ringall, leastrecent, fewestcalls, roundrobin, rrmemory, linear, wrandom
- [ ] Skill-based routing (agent skills + caller requirements)
- [ ] Priority queuing, penalty, maxlen, timeout
- [ ] Agent states: Not In Use, In Use, Busy, Invalid, Unavailable, Ringing, Ring+InUse, On Hold
- [ ] Pause/unpause with reason codes
- [ ] Announcements: position, hold-time, periodic
- [ ] Call recording (per-queue, per-agent, on-demand)
- [ ] Queue callbacks (virtual queue)
- [ ] Real-time queue stats (WebSocket push)

---

## Phase 6 — Voicemail & Messaging (`pbx-voicemail`)

- [ ] IMAP/SQLite/PostgreSQL storage backends
- [ ] Greetings: unavailable, busy, name, temp
- [ ] Message operations: play, delete, save, forward, reply
- [ ] MWI (NOTIFY + SUBSCRIBE, RFC 3842)
- [ ] Email integration (SMTP, attachments)
- [ ] Voicemail-to-text (STT hook via `pbx-ai-bridge`)

---

## Phase 7 — Fax (`pbx-fax`)

- [ ] T.38 UDPTL (RFC 4612) — pass-through + termination
- [ ] T.30 state machine (TX/RX)
- [ ] PDF/TIFF output (via `lopdf` / `tiff`)
- [ ] Inbound routing (DID → email / printer / folder)

---

## Phase 8 — External Interfaces

### 8.1 AMI (Asterisk Manager Interface) — `pbx-ami`
- [ ] TCP/TLS socket, challenge/response auth
- [ ] Action/Event/Response parity
- [ ] Originate, Redirect, Hangup, QueueAdd/Remove, etc.

### 8.2 ARI (Asterisk REST Interface) — `pbx-ari`
- [ ] REST + WebSocket events
- [ ] Channels, Bridges, Recordings, Sounds, Endpoints
- [ ] Swagger/OpenAPI spec

### 8.3 SIP Presence / BLF
- [ ] PUBLISH/NOTIFY (RFC 3856, 3265)
- [ ] Dialog-info+xml (RFC 4235) for BLF
- [ ] PIDF/RPID (RFC 3863, 4480)

### 8.4 Webhooks / Event Bus
- [ ] HTTP(S) callbacks (retries, HMAC signing)
- [ ] CDR/CEL push (JSON, batch)
- [ ] Channel events (Staging, Dialing, Ringing, Up, Hold, Unhold, Hangup)

---

## Phase 9 — Data & Persistence

- [ ] CDR (Call Detail Records) — PostgreSQL, SQLite, CSV, ODBC
- [ ] CEL (Channel Event Logging) — structured, queryable
- [ ] Realtime (ARA) — PostgreSQL/MySQL/SQLite for endpoints, queues, voicemail
- [ ] `func_odbc` / `res_odbc` parity
- [ ] Config migration tool (`extensions.conf` → DSL / DB)

---

## Phase 10 — Observability & Operations

- [ ] Prometheus metrics (all subsystems)
- [ ] OpenTelemetry traces (SIP transactions, media flows)
- [ ] Structured logging (JSON, `tracing`)
- [ ] Health checks (liveness/readiness)
- [ ] Graceful shutdown (drain calls, persist state)
- [ ] CLI (`pbx-ctl`) — `core show channels`, `sip show peers`, `queue show`, `confbridge list`

---

## Phase 11 — Security & Hardening

- [ ] SIP digest auth (MD5, SHA-256, SHA-512-256)
- [ ] TLS 1.3 only, cert auto-reload (ACME/Let's Encrypt)
- [ ] Rate limiting (per IP, per endpoint)
- [ ] Fail2ban integration (log parsing)
- [ ] SRTP key negotiation (DTLS-SRTP, SDES)
- [ ] STIR/SHAKEN (identity headers)

---

## Non-Goals (Explicitly Out of Scope)

- DAHDI / TDM / FXO / FXS / PRI / SS7 / ISDN
- Legacy `chan_sip` (deprecated in Asterisk)
- Analog hardware drivers
- Proprietary codec licenses (G.729 — use Opus)
- Skinny/SCCP, H.323, MGCP, Jingle, XMPP

---

## Crate Map (Proposed)

| Crate | Purpose |
|-------|---------|
| `pbx-core` | Domain models, registry, event bus, UUIDv7 |
| `pbx-sip` | SIP parser, transport, registrar, dialog layer |
| `pbx-media` | RTP/RTCP, SRTP, jitter buffer, codecs |
| `pbx-dialplan` | DSL parser, execution engine, variables, functions |
| `pbx-confbridge` | Audio/video conference bridge |
| `pbx-acd` | Queue engine, agent management |
| `pbx-voicemail` | Voicemail storage, MWI, email |
| `pbx-fax` | T.38, T.30, PDF output |
| `pbx-ami` | AMI server |
| `pbx-ari` | ARI REST + WS server |
| `pbx-api` | Unified REST/gRPC/Webhook control plane |
| `pbx-ai-bridge` | PCM streaming for STT/TTS |
| `pbx-moh` | Music on Hold |
| `pbx-server` | Binary, config, metrics, shutdown |

---

## Execution Discipline

1. **One crate at a time** — compile + test before next
2. **No `.unwrap()` in production paths** — `thiserror` / `anyhow`
3. **Lock-free where possible** — `DashMap`, `mpsc`, atomics
4. **Sans-I/O protocol cores** — deterministic, testable
5. **Integration test per feature** — softphone / SIPp / WebRTC client
6. **Document config + CLI** as implemented

---

## Tracking

- Base commit: `219748b` (Phase 1/2 baseline)
- Target: Asterisk 20+ feature parity (SIP/VoIP subset)
- Language: Rust 1.100+, MSVC on Windows, Linux CI