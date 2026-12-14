# Rusterisk

A modern **Rust** replacement for Asterisk — an IP-PBX & Unified Communications Engine
that is *pure* IP (SIP + WebRTC + RTP/SRTP), with no legacy hardware drivers
(DAHDI/TDM/FXO/FXS). PSTN/GSM connectivity goes through external SIP trunks /
VoIP gateways.

The end goal: **1:1 feature parity with Asterisk (v20+, VoIP/IP subset)** — built
incrementally, crate by crate, compiling and tested at every step.
The detailed roadmap lives in [`ASTERISK_PARITY_ROADMAP.md`](ASTERISK_PARITY_ROADMAP.md).

> **Status:** the Phase 1–2 foundation runs (registrar + B2BUA-lite + RTP relay).
> The `pbx-dialplan`, `pbx-acd`, `pbx-ai-bridge`, `pbx-api`, and `pbx-fax` crates
> exist as compiling modules, but are not fully wired into `pbx-server` yet.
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
└── pbx-server/             # main binary: TOML/env config, graceful shutdown, metrics
```

`pbx-confbridge`, `pbx-voicemail`, `pbx-ami`, `pbx-ari`, and `pbx-moh` are still on
the roadmap (not crates yet) — see `ASTERISK_PARITY_ROADMAP.md`.

## Implementation Status

Source of truth: the current repo contents, not the target roadmap.

| Area | Status | Notes |
|---|---|---|
| Workspace & TOML config | ✅ Working | `pbx-server` reads `config.toml` / `RUSTERISK_CONFIG` |
| SIP REGISTER & OPTIONS | ✅ Working | registrar in `pbx-sip` |
| INVITE / ACK / BYE / CANCEL (B2BUA-lite) | ✅ Working | full dialogs (REFER, PRACK, re-INVITE) not yet |
| RTP relay + SDP rewriting between endpoints | ✅ Working | two softphones can exchange audio |
| WebRTC media (`str0m`) | 🟡 Partial | module exists, full SFU not yet |
| Dialplan (parser + engine) | 🟡 Partial | crate compiles, not wired into the server yet |
| ACD queues / agents / MoH / CDR | 🟡 Partial | crate compiles, not wired into the server yet |
| AI bridge (PCM → STT/TTS) | 🟡 Partial | crate compiles, not wired into the server yet |
| REST / WS / gRPC / webhook API | 🟡 Partial | crate compiles, not wired into the server yet |
| Fax T.38 UDPTL → T.30 | 🟡 Partial | transport + state machine + UDPTL→T.30 wiring exist (see tests S1–S7); image → PDF/TIFF not end-to-end yet |
| Voicemail / AMI / ARI / BLF presence | 🔲 Roadmap | not started |
| SRTP, full ICE, transcoding | 🔲 Roadmap | not started |

✅ = used by the current binary · 🟡 = code exists & compiles, not fully integrated · 🔲 = not implemented

## Requirements

- **Rust** (stable). This repo is developed with Rust 1.100.0 via **FlyEnv**.
- **Windows (MSVC):** Visual Studio 2022 BuildTools with the *Desktop development
  with C++* workload (`Microsoft.VisualStudio.Workload.VCTools`) — the MSVC linker
  is required for native crates such as `str0m`/crypto. Linux is also supported (CI later).
- No heavy processes are needed just to `check`/`test` — `cargo check` is enough.

## Quickstart

```bash
# 1. Clone & enter the folder
git clone <this-repo> Rusterisk
cd Rusterisk

# 2. (Optional) adjust config.toml — defaults bind SIP to 0.0.0.0:5060
#    Override the config path with: RUSTERISK_CONFIG=/path/to/config.toml

# 3. Verify the whole workspace compiles
cargo check --workspace

# 4. Run the server (SIP UDP listener)
cargo run -p pbx-server
```

The server logs `Rusterisk SIP listening` and shuts down gracefully on `Ctrl+C`.
Register two softphones (e.g. Linphone/Zoiper or SIP.js) against the same host,
then call between extensions — audio flows through the RTP relay.

### Configuration (`config.toml`)

```toml
[sip]
bind = "0.0.0.0:5060"

[media]
bind = "0.0.0.0"           # RTP socket bind IP
advertise_ip = "127.0.0.1" # IP written into SDP
```

Without a config file the same defaults apply. A different path can be selected
with `RUSTERISK_CONFIG`.

## Tests

```bash
cargo test -p pbx-fax                       # internal unit tests (T.30, UDPTL, image)
cargo test -p pbx-fax --test t38_reception  # T.38 → T.30 integration scenarios (S1–S7)
cargo check --workspace                     # verify the whole workspace
```

The scenarios in `crates/pbx-fax/tests/t38_reception.rs` cover: HDLC roundtrip,
DIS→DCS + modulation negotiation, TCF→CFR / EOP→MCF / DCN→Idle, multi-page MPS,
panic-free `handle_udptl_packet`, UDPTL loopback, and gateway session registration.

> Windows/MSVC note: `cargo test` for crates pulling in `str0m`/aws-lc
> (`pbx-sip`, `pbx-media`, `pbx-acd`) can fail at the *link* step
> (`link.exe exit 1120`). `cargo check`/`cargo build` still work.
> This is a local toolchain limitation, not a code failure — don't chase it.

## Tech Stack

| Concern | Choice |
|---|---|
| Async runtime | `tokio`, `tokio-util`, `bytes`, `dashmap`, `futures-util` |
| SIP & signaling | hand-written sans-I/O parser/serializer + `uuid` v7 |
| WebRTC & media | `str0m`, `opus`, `hound`, `symphonia` |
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

- Apache License, Version 2.0 ([LICENSE-APACHE](https://www.apache.org/licenses/LICENSE-2.0))
- MIT license ([LICENSE-MIT](https://opensource.org/licenses/MIT))

as declared in the workspace `Cargo.toml`.
