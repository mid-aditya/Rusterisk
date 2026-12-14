# Rusterisk

Pengganti Asterisk modern berbasis **Rust** — IP-PBX & Unified Communications Engine yang
*murni* IP (SIP + WebRTC + RTP/SRTP), tanpa driver hardware legacy (DAHDI/TDM/FXO/FXS).
Konektivitas PSTN/GSM dilakukan lewat SIP trunk / VoIP gateway eksternal.

Tujuan akhirnya: **paritas fitur 1:1 dengan Asterisk (v20+, subset VoIP/IP)** — dibangun
inkremental, crate per crate, terkompilasi & teruji di setiap langkah.
Rincian roadmap ada di [`ASTERISK_PARITY_ROADMAP.md`](ASTERISK_PARITY_ROADMAP.md).

> **Status:** fondasi Phase 1–2 jalan (registrar + B2BUA-lite + RTP relay).
> Crate `pbx-dialplan`, `pbx-acd`, `pbx-ai-bridge`, `pbx-api`, `pbx-fax` sudah ada
> sebagai modul yang terkompilasi, tapi belum ter-wire penuh ke `pbx-server`.
> Fitur 1:1 Asterisk **belum selesai** — lihat tabel status di bawah.

## Prinsip Arsitektur

1. **Pure IP & Gateway-First** — tidak ada DAHDI/TDM. PSTN lewat SIP trunk eksternal.
2. **Async & zero-copy media** — `tokio` untuk non-blocking I/O, tidak ada thread-per-call,
   RTP diteruskan pakai `bytes::Bytes` tanpa transcoding yang tidak perlu.
3. **Sans-I/O protocol separation** — state machine SIP/SDP/RTP dipisahkan dari socket I/O
   agar deterministik, mudah ditest, dan bebas lock contention.
4. **Programmable control plane** — REST/WebSocket (`axum`), gRPC (`tonic`), dan webhook
   untuk integrasi CRM/aplikasi real-time (bukan dialplan teks statis semata).

Aturan kode yang ditegakkan di seluruh workspace:

- **Zero `.unwrap()` / `.expect()` di production path** — `thiserror` di library crate,
  `anyhow` di `pbx-server`. Paket jaringan yang malformed tidak boleh bikin task panic.
- **Lock hygiene** — tidak pernah menahan `Mutex`/`RwLock` melintasi `.await`.
  Utamakan message passing (`mpsc`), `DashMap`, dan atomics.
- Setiap perubahan diverifikasi dengan `cargo check --workspace` + test crate terkait.

## Struktur Workspace

```
Cargo.toml                  # workspace + shared dependencies
config.toml                 # contoh konfigurasi (bind SIP & media)
crates/
├── pbx-core/               # model domain, registry endpoint, event bus, UUIDv7
├── pbx-sip/                # parser SIP (RFC 3261), transport UDP/WS, registrar, B2BUA-lite
├── pbx-media/              # RTP relay + SDP rewriting, WebRTC (str0m)
├── pbx-dialplan/           # parser & engine dialplan kompatibel extensions.conf
├── pbx-acd/                # queue ACD, routing agent, MoH, batching CDR/CEL
├── pbx-ai-bridge/          # tap audio PCM dua arah untuk STT/TTS & voice AI agent
├── pbx-api/                # control plane REST + WebSocket + gRPC + webhook
├── pbx-fax/                # T.38 UDPTL + T.30 state machine, output PDF/TIFF
└── pbx-server/             # binary utama: config TOML/env, graceful shutdown, metrics
```

`pbx-confbridge`, `pbx-voicemail`, `pbx-ami`, `pbx-ari`, dan `pbx-moh` masih di roadmap
(belum jadi crate) — lihat `ASTERISK_PARITY_ROADMAP.md`.

## Status Implementasi

Sumber kebenaran: isi repo saat ini, bukan target roadmap.

| Area | Status | Catatan |
|---|---|---|
| Workspace & config TOML | ✅ Jalan | `pbx-server` baca `config.toml` / `RUSTERISK_CONFIG` |
| SIP REGISTER & OPTIONS | ✅ Jalan | registrar di `pbx-sip` |
| INVITE / ACK / BYE / CANCEL (B2BUA-lite) | ✅ Jalan | dialog penuh (REFER, PRACK, re-INVITE) belum |
| RTP relay + SDP rewriting antar endpoint | ✅ Jalan | dua softphone bisa tukar audio |
| WebRTC media (`str0m`) | 🟡 Parsial | modul ada, SFU penuh belum |
| Dialplan (parser + engine) | 🟡 Parsial | crate terkompilasi, belum ter-wire ke server |
| ACD queue / agent / MoH / CDR | 🟡 Parsial | crate terkompilasi, belum ter-wire ke server |
| AI bridge (PCM → STT/TTS) | 🟡 Parsial | crate terkompilasi, belum ter-wire ke server |
| REST / WS / gRPC / webhook API | 🟡 Parsial | crate terkompilasi, belum ter-wire ke server |
| Fax T.38 UDPTL → T.30 | 🟡 Parsial | transport + state machine + wiring UDPTL→T.30 ada (lihat test S1–S7); image → PDF/TIFF belum end-to-end |
| Voicemail / AMI / ARI / presence BLF | 🔲 Roadmap | belum dikerjakan |
| SRTP, ICE penuh, transcoding | 🔲 Roadmap | belum dikerjakan |

✅ = dipakai binary saat ini · 🟡 = kode ada & kompil, belum diintegrasikan penuh · 🔲 = belum ada

## Persyaratan

- **Rust** (stable). Repo ini dikembangkan dengan Rust 1.100.0 lewat **FlyEnv**.
- **Windows (MSVC):** Visual Studio 2022 BuildTools dengan workload *Desktop development
  with C++* (`Microsoft.VisualStudio.Workload.VCTools`) — linker MSVC wajib untuk crate
  native seperti `str0m`/crypto. Linux juga didukung (CI nantinya).
- Tidak perlu proses berat apa pun untuk sekadar `check`/`test` — jangan jalankan
  `flutter clean`-equivalent di sini; cukup `cargo check`.

## Mulai Cepat

```bash
# 1. Klon & masuk folder
git clone <repo-ini> Rusterisk
cd Rusterisk

# 2. (Opsional) sesuaikan config.toml — default bind SIP 0.0.0.0:5060
#    Override path config lewat env: RUSTERISK_CONFIG=/path/ke/config.toml

# 3. Verifikasi workspace terkompilasi
cargo check --workspace

# 4. Jalankan server (SIP UDP listener)
cargo run -p pbx-server
```

Server mencatat log `Rusterisk SIP listening` dan berhenti rapi dengan `Ctrl+C`
(graceful shutdown). Daftarkan dua softphone (mis. Linphone/Zoiper atau SIP.js)
ke host yang sama, lalu panggil antar-extension — audio mengalir lewat RTP relay.

### Konfigurasi (`config.toml`)

```toml
[sip]
bind = "0.0.0.0:5060"

[media]
bind = "0.0.0.0"          # IP bind socket RTP
advertise_ip = "127.0.0.1" # IP yang ditulis ke SDP
```

Tanpa file config, default yang sama dipakai. Path lain bisa dipilih dengan
`RUSTERISK_CONFIG`.

## Test

```bash
cargo test -p pbx-fax                       # unit test internal (T.30, UDPTL, image)
cargo test -p pbx-fax --test t38_reception  # skenario integrasi T.38 → T.30 (S1–S7)
cargo check --workspace                     # verifikasi seluruh workspace
```

Skenario `crates/pbx-fax/tests/t38_reception.rs` mencakup: HDLC roundtrip,
DIS→DCS + negosiasi modulasi, TCF→CFR / EOP→MCF / DCN→Idle, MPS multi-page,
`handle_udptl_packet` anti-panic, UDPTL loopback, dan registrasi sesi di gateway.

> Catatan Windows/MSVC: `cargo test` pada crate yang menarik `str0m`/aws-lc
> (`pbx-sip`, `pbx-media`, `pbx-acd`) bisa gagal di tahap *link*
> (`link.exe exit 1120`). `cargo check`/`cargo build` tetap jalan.
> Ini keterbatasan toolchain lokal, bukan kegagalan kode — jangan dikejar.

## Tech Stack

| Kebutuhan | Pilihan |
|---|---|
| Async runtime | `tokio`, `tokio-util`, `bytes`, `dashmap`, `futures-util` |
| SIP & signaling | parser/serializer sendiri (sans-I/O) + `uuid` v7 |
| WebRTC & media | `str0m`, `opus`, `hound`, `symphonia` |
| API & serialisasi | `axum`, `tonic`/`prost`, `serde`, `serde_json`, `toml` |
| Penyimpanan | `sqlx` (PostgreSQL/SQLite) untuk CDR & state |
| Observability | `tracing`, `tracing-subscriber`, `prometheus`, OpenTelemetry |
| Fax | `tiff`, `image`, `printpdf` |

## Non-Goals

Sengaja **tidak** dikerjakan (di luar subset IP Asterisk):

- DAHDI / TDM / FXO / FXS / PRI / SS7 / ISDN, driver analog apa pun
- `chan_sip` legacy (sudah deprecated di Asterisk)
- Codec berlisensi (G.729 — pakai Opus), Skinny/SCCP, H.323, MGCP, Jingle, XMPP

## Roadmap

Urutan pengerjaan detail (Phase 3 dialplan & dialog, Phase 4 media/codec,
Phase 5 ACD, Phase 6 voicemail, Phase 7 fax, Phase 8 AMI/ARI/presence,
Phase 9 CDR/persistence, Phase 10 observability, Phase 11 security)
ada di [`ASTERISK_PARITY_ROADMAP.md`](ASTERISK_PARITY_ROADMAP.md).
Dikerjakan per crate, satu task satu commit, dikonfirmasi sebelum lanjut ke phase berikutnya.

## Lisensi

Dual-licensed di bawah salah satu dari:

- Apache License, Version 2.0 ([LICENSE-APACHE](https://www.apache.org/licenses/LICENSE-2.0))
- MIT license ([LICENSE-MIT](https://opensource.org/licenses/MIT))

sesuai `license` di `Cargo.toml` workspace.
