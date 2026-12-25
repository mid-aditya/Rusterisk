# Rusterisk Agent Progress

Sumber kebenaran progress task R-001 s.d. R-1207.
Update terakhir: 2026-12-24

## Catatan Lingkungan Tes (Windows)

Linker test gagal jika `aws-lc-sys` ter-build dengan MinGW gcc dari PATH.
Jalankan dari environment MSVC (`vcvars64.bat`) dengan `CC=cl.exe` dan `CXX=cl.exe`.

## Epic 0 — Fondasi

- [x] **R-001** Perbaiki unit test gagal (CDR, mu-law, VAD) — 2026-12-15
  - Fix: `CdrBatch` index buffer pakai `call_id`; μ-law encode/decode pakai bias `0x84` + invert bit standar G.711; sinyal speech test VAD tidak lagi ter-truncate `as i16` sebelum dikali amplitudo.
  - Bukti: `cargo test --workspace --no-fail-fast` → 62 passed, 0 failed (pbx-acd 13, pbx-ai-bridge 11, pbx-api 1, pbx-dialplan 5, pbx-fax 14+7, pbx-media 6, pbx-sip 5).
- [x] **R-002** Integration test 20 skenario handler SIP permanen — 2026-12-15
  - File: `crates/pbx-sip/tests/sip_handler_scenarios.rs` (20 skenario).
  - Aktif hijau (6/20): REGISTER 200 + Contact, Expires 0 unregister, OPTIONS 200 + Allow, INVITE unknown 404, INVITE known 100 Trying, INVITE diteruskan ke callee.
  - `#[ignore]` baseline merah (14/20, dipetakan ke task perbaikan): 180/200 forward (R-101), rewrite SDP offer/answer (R-101/R-401), ACK/BYE/CANCEL (R-104), INFO/UPDATE/PRACK/re-INVITE/REFER (R-105), re-REGISTER dari alamat lain wajib ditolak (R-202), display name AOR (R-103).
  - Bukti: `cargo test -p pbx-sip --test sip_handler_scenarios` → **6 passed; 0 failed; 14 ignored**. Baseline `-- --ignored` → **0 passed; 14 failed** (sesuai kondisi awal). `cargo test --workspace --no-fail-fast` → **68 passed; 0 failed; 14 ignored** (62 sebelumnya + 6 aktif baru).
- [x] **R-003** CI check/test/clippy/fmt Linux+Windows — 2026-12-15
  - Workflow: `.github/workflows/ci.yml` — matrix `ubuntu-latest` + `windows-latest`, Rust stable + `rustfmt`/`clippy`, cache, `cargo fmt --all -- --check`, `cargo check --workspace`, `cargo clippy --workspace --all-targets`, `cargo test --workspace --no-fail-fast`. Windows menyiapkan MSVC via `ilammy/msvc-dev-cmd@v1` + `CC=cl.exe`/`CXX=cl.exe` (menghindari jebakan MinGW gcc di PATH).
  - Repo diformat dengan `cargo fmt --all` (14 file, perubahan mekanis) agar gerbang fmt hijau.
  - Verifikasi lokal: `cargo fmt --all -- --check` exit 0; `cargo check --workspace` exit 0; `cargo clippy --workspace --all-targets` exit 0 (170 warning, tanpa error); `cargo test --workspace --no-fail-fast` 68 passed, 0 failed, 14 ignored.
  - Catatan: run GitHub Actions remote belum diverifikasi karena perubahan belum di-commit/push.

- [x] **R-004** Koreksi status README — 2026-12-15
  - `README.md`: hapus klaim dua softphone audio dua arah; tandai SIP REGISTER/OPTIONS dan INVITE/ACK/BYE/CANCEL serta RTP relay/SDP rewrite sebagai 🟡 Partial sesuai baseline (6/20 aktif, 14 ignored); quickstart tidak lagi menjanjikan panggilan audio; tambah baseline tes terverifikasi, catatan CI, dan instruksi MSVC PowerShell.
  - Verifikasi: `cargo test --workspace --no-fail-fast` → 68 passed, 0 failed, 14 ignored; `cargo fmt --all -- --check` exit 0; grep memastikan klaim lama ("two softphones can exchange audio", "✅ Working" pada baris INVITE/RTP) sudah hilang.
- [x] **R-005** config.toml.example, LICENSE, Dockerfile — 2026-12-15
  - Tambah `config.toml.example` (schema SIP/media + komentar), `LICENSE` + `LICENSE-MIT` + `LICENSE-APACHE` (dual license sesuai `Cargo.toml`), `Dockerfile` multi-stage (builder `rust:1-bookworm`, runtime `debian:bookworm-slim`, non-root user, `STOPSIGNAL SIGINT`), dan `.dockerignore`.
  - Tambah test `config::tests::example_config_parses` di `crates/pbx-server/src/config.rs`.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test --workspace --no-fail-fast` → 69 passed, 0 failed, 14 ignored.
  - Catatan: `docker build` belum bisa dijalankan di mesin ini (Docker tidak terpasang).

Gerbang Epic 0: CI hijau, semua unit test lolos. (Workflow CI tersedia; run remote menunggu push. Semua unit/integration test aktif lolos: 69 passed, 0 failed, 14 ignored.)

## Epic 1 — SIP Core

- [x] **R-101** Desain ulang dialog B2BUA dua leg terpisah — 2026-12-15
  - `crates/pbx-sip/src/handler.rs`: `CallLeg` punya `peer_key`; caller leg (UAS) dan callee leg (UAC) memakai local tag terpisah; response dicocokkan via From tag UAC lalu diteruskan ke caller dengan rewrite tag From/To, transisi state UAC+UAS, strip Via teratas; SDP offer/answer di-rewrite ke RTP relay (relay di-bind tanpa memegang guard DashMap saat await, `set_peer` untuk kedua sisi); Contact di-rewrite ke alamat B2BUA; in-dialog ACK/BYE/CANCEL/REFER dirutekan ke peer leg.
  - Skenario SIP aktif naik 6/20 → 14/20: skenario 7–13 dan 18 di-unignore.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo clippy -p pbx-sip --all-targets` exit 0; `cargo test --workspace --no-fail-fast` → **77 passed, 0 failed, 6 ignored**; baseline `--ignored` → 0 passed, 6 failed (14–17, 19, 20).
  - Sisa ignored dipetakan ke: R-105 (14–17 INFO/UPDATE/PRACK/re-INVITE), R-202 (19 anti-hijack), R-103 (20 display name).
- [x] **R-102** Transaction layer RFC 3261 + timer + retransmisi — 2026-12-15
  - `crates/pbx-sip/src/transaction.rs`: sans-I/O `TransactionLayer` (key Via branch + sent-by + method; server tx Trying/Proceeding/Completed/Confirmed dengan Timer G/H/I/J; client tx Timer A/B/D/E/F/K; duplikat request diabsorpsi + cached response; duplikat response diabsorpsi; `receive/send/tick/next_deadline`).
  - Integrasi `crates/pbx-server/src/main.rs`: `tokio::select!` antara recv UDP dan deadline timer; handler dibungkus `TransactionLayer`; `Outbound` derive `Debug, Clone`; export API di `pbx-sip/lib.rs`.
  - Tes: 7 unit test di `transaction.rs` + 2 integration test di `tests/transaction_handler.rs` (duplikat REGISTER diabsorpsi dan 200 cached dikirim ulang; retransmisi INVITE Timer A berhenti setelah 180).
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo clippy -p pbx-sip -p pbx-server --all-targets` exit 0; `cargo test --workspace --no-fail-fast` → **86 passed, 0 failed, 6 ignored**.
- [x] **R-103** Parser compact header/display name/multi-contact — 2026-12-15
  - `crates/pbx-sip/src/message.rs`: normalisasi RFC 3261 compact header (`v/f/t/i/l/m/c/dll` dll) dipakai saat parse, lookup `header`/`header_all`, dan `set/add/push_header`; `l:` compact Content-Length ikut dipakai untuk framing body; display name ditangani `extract_uri`/`uri_user`/`parameter` (aware quote & `<...>`); multi-Contact dipecah per top-level comma tanpa memotong koma di display name ter-quote; alias `m`/`Contact` konsisten.
  - Skenario 20 (REGISTER/INVITE dengan display name) di-unignore → 15/20 aktif.
  - Tes: 4 unit test baru di `message::tests` (compact header + body, display name/parameter, multi-contact, alias compact).
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo clippy -p pbx-sip --all-targets` exit 0; `cargo test --workspace --no-fail-fast` → **91 passed, 0 failed, 5 ignored**; baseline `--ignored` → 0 passed, 5 failed (14–17, 19).
- [x] **R-104** REGISTER/OPTIONS/INVITE/100/180/183/200/ACK/BYE/CANCEL+487 — 2026-12-15
  - `TransactionLayer`: auto-ACK final non-2xx INVITE (Via branch sama, CSeq `<n> ACK`, To dari response, Route disalin), termasuk retransmisi final yang tetap di-ACK ulang; response duplikat tetap diabsorpsi.
  - Test baru `crates/pbx-sip/tests/basic_call_flow.rs` (5): 183 forward dengan Require/RSeq, BYE dari callee → 200 + forward ke caller, CANCEL → 200 CANCEL + 487 CSeq INVITE + forward CANCEL, 486 → diteruskan ke caller + ACK otomatis ke callee, REGISTER compact header end-to-end.
  - Unit test tambahan di `transaction::tests` untuk auto-ACK non-2xx + absorb duplicate.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo clippy -p pbx-sip --all-targets` exit 0; `cargo test --workspace --no-fail-fast` → **97 passed, 0 failed, 5 ignored**; baseline `--ignored` → 0 passed, 5 failed (14–17, 19).
- [x] **R-105** re-INVITE, REFER, UPDATE, PRACK/100rel, INFO DTMF terhubung ke dispatcher — 2026-12-15
  - `crates/pbx-sip/src/handler.rs`: `handle()` merutekan INFO/UPDATE/PRACK ke `handle_in_dialog_request`; INVITE dengan dialog existing (resolve tag) dirutekan sebagai re-INVITE ke dispatcher; header `Allow` OPTIONS diperluas; REFER tetap dirutekan; handler in-dialog memakai peer leg + rewrite tag dan dialog_response ber-tag lokal.
  - Skenario 14–17 di-unignore → 19/20 aktif; hanya skenario 19 (anti-hijack) tersisa.
  - Test baru di `tests/basic_call_flow.rs` (5): INFO forward dengan rewrite tag, INFO content-type tak didukung → 415, PRACK tanpa RSeq → 400, UPDATE SDP invalid → 488, re-INVITE tanpa SDP → 488.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo clippy -p pbx-sip --all-targets` exit 0; `cargo test --workspace --no-fail-fast` → **106 passed, 0 failed, 1 ignored**; baseline `--ignored` → 0 passed, 1 failed (19).
- [x] **R-106** Forking, Record-Route/Route, loop detection — 2026-12-15
  - `pbx-core::registry`: bindings per AOR (`Vec<Endpoint>`) dengan upsert per Contact; `lookup_all` (evict expired) dan `lookup` kompatibel.
  - `handler.rs`: INVITE paralel ke semua contact (`lookup_all`) dengan Via branch + local tag + `invite_request` per fork; response 1xx diteruskan, 2xx memilih winner + set `peer_key` caller + CANCEL cabang lain (2xx/6xx), kegagalan fork non-final diabsorpsi sampai branch terakhir; `pop_own_route` loose-routing memotong hop sendiri dan mempertahankan Route berikutnya; `Max-Forwards` diturunkan tiap forward; `handle()` menolak Via milik sendiri → 482 Loop Detected dan Max-Forwards 0 → 483 Too Many Hops; Record-Route dipertahankan di request/response; CANCEL memakai `build_cancel_from_invite` per fork.
  - Test baru `tests/forking_routing.rs` (5): fork ke 2 contact dengan tag/branch unik + Max-Forwards 69, 200 winner cancel branch lain + ACK ke winner, Record-Route dua hop di request/response, ACK dengan Route memotong own hop + Max-Forwards 4, loop 482 & 483.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo clippy -p pbx-core -p pbx-sip --all-targets` exit 0; `cargo test --workspace --no-fail-fast` → **111 passed, 0 failed, 1 ignored**; baseline `--ignored` → 0 passed, 1 failed (19).
- [x] **R-107** Registrar expiry multi-contact — 2026-12-15
  - `pbx-core::registry`: `contact_identity` (abaikan display name/parameter, cocokkan URI Contact), `register` upsert per identity, `unregister_contact` per contact, `sweep_expired` global (evict + event bila AOR kosong); `lookup_all`/`lookup` tetap evict contact kedaluwarsa.
  - `handle_register`: proses semua Contact header (termasuk multi-contact parser), `;expires=` per Contact mengalahkan header `Expires`, default 3600, `Expires: 0` per Contact hanya menghapus binding itu, `Expires: 0` tanpa Contact menghapus semua binding, response echo Contact dengan `;expires=`, set `Expires` 0/header/nilai efectif.
  - Tes baru: 4 unit test `pbx-core::registry::tests` (contact identity, sweep expired per contact, unregister contact, refresh in-place) + 3 integration test `crates/pbx-sip/tests/registrar_expiry.rs` (expiry param override + contact expired evicted, Expires:0 per contact lalu semua, refresh contact URI sama tanpa duplikasi fork).
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo clippy -p pbx-core -p pbx-sip --all-targets` exit 0; `cargo test --workspace --no-fail-fast` → **118 passed, 0 failed, 1 ignored**; baseline `--ignored` → 0 passed, 1 failed (19).

Gerbang Epic 1: 20/20 skenario lolos, SIPp dasar lolos, dua softphone LAN panggilan audio dua arah.

## Epic 2 — Auth/Trunk

- [x] **R-201** Model endpoint/AOR/auth/identify — 2026-12-15
  - Rename binding `Endpoint` → `ContactBinding` dan alias `Aor` → `AorId` di `pbx-core`; update `registry`, `events`, `handler` (`pbx-sip`) mengikuti tipe baru.
  - Modul baru `crates/pbx-core/src/accounts.rs`: `Endpoint` (aors/auths/transport/context/caller_id), `Aor` (endpoint/max_contacts/remove_existing/qualify_frequency), `Auth` (username/password/realm/scheme), `AuthScheme` (MD5/SHA-256/SHA-512-256 + token parser), `Identify` (IP exact atau CIDR IPv4/IPv6 + port + transport matcher), `EndpointStore` (validasi add, lookup endpoint/aor/auth/identify, `endpoint_for_aor`, `auths_for_endpoint`, `auth_for_username`, `identify_endpoint`); serde derives + `CoreError::InvalidConfig`.
  - Tes: 4 unit test `accounts::tests` (auth scheme parse/default, identify CIDR/port/transport, store AOR→endpoint+auth, identify resolution).
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo clippy -p pbx-core -p pbx-sip --all-targets` exit 0; `cargo test --workspace --no-fail-fast` → **122 passed, 0 failed, 1 ignored**.
- [x] **R-202** Digest auth MD5+SHA-256 REGISTER/INVITE — 2026-12-16
  - `crates/pbx-sip/src/digest.rs` (baru): parser `Authorization`/challenge Digest, `verify_digest` untuk MD5/SHA-256/SHA-512-256 (termasuk test vector RFC 2617), qop `auth` atau legacy tanpa qop, perbandingan response case-insensitive constant-time.
  - `handler.rs`: `SipHandler::with_accounts(EndpointStore)` (opsional; behavior tanpa akun tidak berubah), lookup endpoint via AOR lalu Identify, challenge `401` + `WWW-Authenticate: Digest realm=..., nonce=..., algorithm=..., qop="auth"` untuk REGISTER dan INVITE awal; nonce store `DashMap` kedaluwarsa 300 detik + `stale=true`; validasi username/realm/uri/algorithm/response; header `Authorization` dibuang sebelum INVITE diteruskan.
  - Tes baru `crates/pbx-sip/tests/digest_auth.rs` (5): MD5 challenge+authorize lalu INVITE diteruskan, password salah ditolak tanpa binding, SHA-256 challenge+response (MD5 ditolak), INVITE caller ber-auth + Authorization di-strip, nonce tak dikenal → 401 `stale=true`. Skenario 19 di-unignore dan disesuaikan memakai endpoint ber-auth: re-REGISTER tanpa auth dari alamat baru → 401, binding lama tetap menerima INVITE; 20/20 skenario aktif.
  - Dependency baru: `md-5 = "0.10"`, `sha2 = "0.10"`, `hex = "0.4"` (workspace + `pbx-sip`).
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --test digest_auth` → 5 passed, 0 failed; `cargo test -p pbx-sip` → 65 passed, 0 failed, 0 ignored; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **131 passed, 0 failed, 0 ignored**; `cargo clippy -p pbx-sip --all-targets` (toolchain GNU terisolasi) selesai tanpa error dan tanpa warning baru.
- [x] **R-203** Tes anti-bajak — 2026-12-16
  - Hardening `crates/pbx-sip/src/handler.rs`: nonce Digest melacak `nc` per `(nonce, cnonce)` sehingga replay ditolak, nonce legacy tanpa qop dihapus setelah dipakai (sekali pakai); response dari alamat sumber tak dikenal diabaikan; request in-dialog (BYE/REFER/INFO/dll) dari alamat sumber berbeda → `403 Forbidden` (ACK diabaikan).
  - Tes baru `crates/pbx-sip/tests/anti_hijack.rs` (9): re-REGISTER tanpa auth tidak mengganti binding, kredensial user lain tidak bisa mendaftarkan AOR lain, Digest terikat method/URI/realm, replay Authorization qop ditolak, increment `nc` dengan nonce sama tetap sah untuk rebind, replay legacy tanpa qop ditolak + `stale=true`, spoof From memakai kredensial user lain ditolak, forged `200 OK` dari sumber asing diabaikan, forged `BYE` dari sumber asing → 403 dan panggilan tetap hidup.
  - README diperbarui: model akun diterima `SipHandler::with_accounts`, digest auth + anti-hijack aktif, baseline 140 test, 20/20 skenario.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --test anti_hijack` → 9 passed, 0 failed; `cargo test -p pbx-sip --no-fail-fast` → 74 passed, 0 failed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **140 passed, 0 failed, 0 ignored**; `cargo clippy -p pbx-sip --all-targets` (toolchain GNU terisolasi) selesai tanpa error dan tanpa warning baru.
- [x] **R-204** Rate limit/ACL/fail2ban — 2026-12-16
  - Modul baru `crates/pbx-sip/src/security.rs`: `AclRule`/`AclAction` allow/deny IPv4/IPv6 CIDR (deny menang; jika ada allow rule, sumber tak cocok ditolak), `SecurityPolicy` token bucket per source IP dan per endpoint/AOR (429 + Retry-After), fail2ban in-process (batas kegagalan per window, durasi ban, reset saat auth sukses), `SecurityEvent::log_line()` format `SECURITY ...` untuk parser fail2ban.
  - Integrasi `handler.rs`: `SipHandler::with_security(SecurityPolicy)` memeriksa request sebelum routing (403 ACL/ban, 429 rate limit; ACK diabaikan); auth failure dengan header Authorization dicatat dan auth sukses me-reset counter; log via tracing target `rusterisk::security`.
  - Config server `[security]` di `crates/pbx-server/src/config.rs` + wiring `main.rs` (acl rules, rate_limit_burst/refill, fail2ban fields); `config.toml.example` dan README diperbarui (termasuk contoh filter/jail fail2ban); `SipError::InvalidSecurityRule` dan export API di `pbx-sip`.
  - Tes: 6 unit test `security::tests` (ACL CIDR/IPv6/deny-wins, token bucket + Retry-After, isolasi IP vs endpoint, ban/expire, reset/window, format log tersanitasi); 4 integration test `crates/pbx-sip/tests/security_policy.rs` (ACL, rate per IP → 429, rate per endpoint lintas IP, fail2ban ban → 403 + format log); 1 test config server `security_config_parses` + update test `config.toml.example`.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --lib security::` → 6 passed; `cargo test -p pbx-sip --test security_policy` → 4 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **151 passed, 0 failed, 0 ignored**; clippy `-p pbx-sip --all-targets` dan `-p pbx-server --all-targets` (toolchain GNU terisolasi) tanpa error dan tanpa warning baru.
- [x] **R-205** Trunk masuk/keluar, caller ID, failover, batas CPS/konkurensi — 2026-12-16
  - Model `pbx-core`: `Trunk` + `TrunkDirection` (inbound/outbound/both) dengan `targets` berurutan, `prefixes`, `caller_id`, `max_cps`, `max_concurrent`; `EndpointStore::add_trunk` (validasi endpoint, target wajib untuk outbound, id duplikat), `trunk`, `trunk_for_endpoint`, `trunk_for_number` (prefix terpanjang, catch-all bila kosong); `Endpoint::with_caller_id`; alias serde `AuthScheme` lower/hyphen.
  - Modul `pbx-sip/src/trunk.rs`: `TrunkLimits` token bucket CPS per trunk + set call aktif per trunk; `reserve` idempotent per call/trunk, `release_call`; cek konkurensi dulu sebelum konsumsi token CPS.
  - `handler.rs`: routing inbound trunk via Identify→endpoint→trunk (caller ID `From`/`P-Asserted-Identity` dipertahankan) dan outbound via prefix bila target tidak terdaftar; rewrite Request-URI ke host:port target; caller ID outbound dari `trunk.caller_id` fallback `endpoint.caller_id` (`From` + `P-Asserted-Identity`); failover sekuensial ke target berikut saat response ≥300 dengan tag/branch baru (relay/SDP ikut di-rewrite bila ada); `trunk_routes` + limit di-release saat CANCEL/BYE/final error/Replaces; CPS ditolak `503` + `Retry-After: 1`, konkurensi `503`.
  - Config server: `[[auth]]`, `[[endpoint]]`, `[[aor]]`, `[[identify]]`, `[[trunk]]` dimuat ke `EndpointStore` lalu `SipHandler::with_accounts`; `config.toml.example` dan README diperbarui (contoh akun/trunk + status).
  - Tes: `crates/pbx-sip/tests/trunk_routing.rs` (6: inbound caller ID + limit, outbound rewrite URI/caller ID + failover, fallback endpoint caller ID, failover habis → error + release konkurensi, blok konkurensi + CANCEL release, CPS → 503 + Retry-After); 3 unit `trunk::tests`; 1 unit model trunk `accounts::tests`; 1 test config server `trunk_and_account_config_parses`.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **162 passed, 0 failed, 0 ignored**; clippy `-p pbx-sip --all-targets` dan `-p pbx-server --all-targets` (toolchain GNU terisolasi) tanpa error dan tanpa warning baru.

Gerbang Epic 2: trunk sungguhan masuk+keluar berhasil, anti-bajak hijau.

## Epic 3 — Transport/NAT

- [x] **R-301** TCP+TLS+ACME — 2026-12-16
  - `pbx-sip/src/transport.rs`: `split_sip_messages` (framing CRLFCRLF + Content-Length/compact `l`, partial/multiple pesan, error length invalid); `TransportHub` dengan listener UDP/TCP/TLS, map koneksi per `(Transport, peer)`, pembacaan stream per koneksi, balasan lewat koneksi TCP/TLS atau fallback UDP, task reload TLS periodik.
  - `pbx-sip/src/tls.rs`: loader PEM cert/key (PKCS#8/PKCS#1/EC) dengan rustls 0.23 provider ring; `ReloadableTlsAcceptor` hot-reload berdasarkan stamp ukuran+mtime file, reload saat accept dan interval; kompatibel dengan output ACME eksternal (certbot/lego), built-in ACME client belum.
  - `handler.rs`: `handle_transport` dan `handle_with_media_on` transport-aware (Via token UDP/TCP/TLS, `ContactBinding.transport`, Identify per transport, forward INVITE mengikuti transport callee); API lama tetap default UDP.
  - `pbx-server`: `[sip]` `tcp_bind`, `tls_bind`, `tls_cert`, `tls_key`, `tls_reload_secs`; `main` memakai `TransportHub` + `InboundMessage`; `config.toml.example` dan README diperbarui (termasuk catatan ACME hot-reload).
  - Dependency: `rustls 0.23` (ring/std/tls12), `tokio-rustls 0.26` (ring/tls12), `rustls-pemfile 1`, dev-dep `rcgen 0.14`.
  - Tes: 2 unit `transport::tests` (framing partial/compact/invalid); 4 integration `crates/pbx-sip/tests/transport_tls.rs` (UDP hub roundtrip, reload certificate, TCP REGISTER + INVITE forward via koneksi TCP, TLS handshake + REGISTER + INVITE forward via TLS); 1 test config server `tls_transport_config_parses`.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --test transport_tls` → 4 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **169 passed, 0 failed, 0 ignored**; clippy `-p pbx-sip --all-targets` dan `-p pbx-server --all-targets` (toolchain GNU terisolasi) tanpa error dan tanpa warning baru.
- [x] **R-302** WS/WSS + WebRTC str0m ter-wire — 2026-12-16
  - `pbx-sip/src/transport.rs`: `TransportHubConfig` + listener `ws_bind`/`wss_bind` (WSS memakai cert/key TLS yang sama), handshake `accept_async` (WS) / TLS→`accept_async` (WSS), `spawn_ws_connection` framing satu frame WebSocket = satu pesan SIP (Text/Binary) dan balasan `Message::Binary` lewat map koneksi `(Transport::Ws, peer)`; reload TLS tetap jalan.
  - `pbx-server`: `[sip]` `ws_bind`/`wss_bind` + `[webrtc] enabled/bind_ip`; main bind/start `WebRtcSfu` dan log event; `config.toml.example` + README diperbarui.
  - `pbx-media/src/webrtc.rs`: `WebRtcSfu::accept_offer` memakai str0m `SdpOffer::from_sdp_string` + `Rtc::sdp_api().accept_offer` untuk menghasilkan SDP answer (ICE-lite), simpan peer, emit `PeerJoined`.
  - Handler existing `Transport::Ws` aware (Via token WS, `ContactBinding.transport`, Identify transport); forward INVITE ke callee WS/WSS lewat koneksi WS.
  - Tes: 2 integration `crates/pbx-sip/tests/ws_transport.rs` (WS REGISTER + INVITE forward, WSS TLS+WS handshake + REGISTER + INVITE forward); 1 unit `pbx-media::webrtc::tests::accept_offer_returns_answer_accepted_by_offerer`; 1 config test `webrtc_config_parses` (+ asserts default/example).
  - Catatan jujur: bridge SDP/media SIP↔WebRTC penuh, ICE trickle, dan forwarding video SFU belum; lifecycle SFU di server sudah ter-wire.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --test ws_transport` → 2 passed; `cargo test -p pbx-media` → 7 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **173 passed, 0 failed, 0 ignored**; clippy `pbx-sip`, `pbx-media`, `pbx-server` tanpa error dan tanpa warning baru.
- [x] **R-303** NAT rport/symmetric RTP/STUN/TURN — 2026-12-16
  - `handler.rs`: `apply_via_nat` + post-process semua response di `handle_transport`; Via mendapat `received=<source IP>` saat source berbeda/rport, `rport=<source port>` bila diminta, branch dipertahankan; response forwarded ke peer memakai alamat tujuan (`Outbound.addr`).
  - `pbx-media/src/lib.rs`: `RtpRelay` latching sumber symmetric RTP (RTP valid dari source baru menggantikan peer/SDP addr stale), tahan error UDP transient, balas STUN Binding Request pada socket relay.
  - Modul baru `pbx-media/src/stun.rs`: codec Binding Request/Response + XOR-MAPPED-ADDRESS IPv4/IPv6; `pbx-media/src/turn.rs`: `TurnServer` basic unauth (Allocate/CreatePermission/Refresh/Send indication → Data indication via relay socket, STUN binding).
  - `pbx-server`: `[turn] enabled/bind_ip/port` + lifecycle startup; `config.toml.example` dan README diperbarui.
  - Tes: 3 integration `crates/pbx-sip/tests/nat_traversal.rs`; 2 unit STUN; 1 unit TURN allocate/permission/send/data relay; 1 unit symmetric RTP latching + STUN; 1 config test `turn_config_parses`.
  - Catatan jujur: TURN belum autentikasi long-term/channel binding; ICE/TURN client penuh belum terintegrasi.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **181 passed, 0 failed, 0 ignored**; clippy `pbx-media`, `pbx-sip`, `pbx-server` tanpa error dan tanpa warning baru.
- [x] **R-304** SRTP SDES + DTLS-SRTP — 2026-12-16
  - `crates/pbx-media/src/srtp.rs`: SRTP/SRTCP AES-CM-128 (HMAC-SHA1-80/32) dan AEAD AES-128/256-GCM (RFC 3711/7714) dengan key derivation, ROC/rollover, replay window 64 paket, autentikasi tag; parser/serializer `a=crypto` SDES + helper SDP; `DtlsSrtpEndpoint` di atas dimpl (`str0m-rust-crypto`) menghasilkan keying material DTLS-SRTP dan `SrtpContext` yang interoperabel antar client/server.
  - `crates/pbx-media/src/lib.rs`: `RtpRelay::set_srtp(caller, callee)` + enkripsi/dekripsi SRTP per leg (termasuk SRTCP) dan menyimpan `caller_crypto`/`callee_crypto`; jalur RTP polos tetap berjalan tanpa SRTP.
  - `crates/pbx-sip/src/handler.rs`: offer SDP dengan `a=crypto` diparse, callee leg mendapat key baru, answer callee me-restore baris crypto caller, pengaturan relay dilakukan sebelum offer/answer diteruskan; failover trunk ikut menulis ulang crypto callee.
  - Dependency workspace: `str0m-proto` (feature `dtls`), `str0m-rust-crypto`, `base64`, `getrandom`.
  - Tes: 4 unit baru `pbx-media::srtp` (SDES parse/rewrite, SRTP replay/tamper, SRTCP, handshake DTLS-SRTP + RTP dua arah), 1 unit relay SRTP dua leg berbeda kunci, 1 integration `crates/pbx-sip/tests/srtp_sdes.rs` (rewrite key offer/answer + relay SRTP dua arah).
  - Catatan jujur: verifikasi capture Wireshark belum; SDES hanya AES_CM_128; DTLS-SRTP wrapper belum diintegrasikan ke signaling SIP (handler masih SDES; WebRTC memakai str0m sendiri); SRTP rekey/MKI multi-key belum.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --test srtp_sdes` → 1 passed; `cargo test --workspace --no-fail-fast` (MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **187 passed, 0 failed, 0 ignored**; clippy `pbx-media`, `pbx-sip` tanpa error dan tanpa warning baru.

Gerbang Epic 3: softphone belakang NAT audio dua arah; WebRTC browser jalan.

## Epic 4 — Media

- [x] **R-401** SDP multi m-line + rewrite relay + RTCP — 2026-12-17
  - `crates/pbx-media/src/sdp.rs` (baru): parser `SdpSession` multi `m=` (kind/port/protocol/formats, `c` per m-line, `a=rtcp`, `a=rtcp-mux`, `a=crypto`), `MediaEndpoint` + `media_endpoints()`/`audio_addr()`, `rewrite_streams()` menulis ulang semua m-line aktif ke relay port per stream, `a=rtcp` dengan alamat advertise, dan override `a=crypto` per m-line; media port 0 (rejected) dipertahankan.
  - `crates/pbx-media/src/rtcp.rs` (baru): encode/parse RTCP compound SR/RR/BYE (report block 24 byte termasuk SSRC, cumulative lost signed 24-bit, BYE reason) + `looks_like_rtcp` dengan validasi panjang; PT lain diteruskan sebagai `Other`.
  - `crates/pbx-media/src/lib.rs`: `RtpRelay` refactor ke `Vec<RelayStream>` — `bind_streams(ip, n)` satu pasang socket caller/callee + task latching/STUN/SRTP per stream, API `*_at(index, ..)` (API lama tetap delegasi ke stream 0), abort semua task saat drop; forwarder RTCP memakai validator `rtcp::looks_like_rtcp`.
  - `crates/pbx-sip/src/handler.rs`: offer/answer/trunk-failover memakai `SdpSession::rewrite_streams`; relay di-bind sesuai jumlah m-line offer, peer per endpoint media, key SDES baru per m-line bercrypto, jawaban me-restore crypto caller per stream; helper single-stream lama (`rewrite_sdp`/`sdp_audio_addr`/`apply_sdes_to_sdp`) tidak dipakai handler lagi.
  - Tes: 3 unit `pbx-media::sdp`, 3 unit `pbx-media::rtcp`, 2 unit relay (`multi_stream_relay_forwards_each_media_stream_independently`, `relay_forwards_rtcp_with_protocol_validation`), 1 integration `crates/pbx-sip/tests/sdp_multiline.rs` (offer audio+video → dua relay stream beda port, `a=rtcp` di-rewrite, crypto per stream, answer restore key caller, SRTP audio dua arah + RTP video terpisah).
  - Catatan jujur: RTCP generation dari statistik relay (SR/RR otomatis), XR/NACK/PLI, dan re-INVITE yang menambah m-line melebihi jumlah stream awal belum; `rewrite_sdp`/`sdp_audio_addr` lama masih ada sebagai API publik untuk kompatibilitas.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-media` → 24 passed; `cargo test -p pbx-sip --test sdp_multiline --test srtp_sdes` → 2 passed; `cargo test --workspace --no-fail-fast` (MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **190 passed, 0 failed, 0 ignored**; `cargo clippy -p pbx-media -p pbx-sip --all-targets` (MSVC) tanpa error dan tanpa warning baru pada file yang diubah.
- [x] **R-402** Codec PCMU/PCMA/Opus/G.722 + transcoding — 2026-12-22
  - `crates/pbx-media/src/codec.rs` (baru): `Codec` (PCMU/PCMA/G722/Opus, encoding name ↔ codec, PT statis/dinamis, RTP clock vs PCM rate, ukuran frame 20 ms), G.711 µ-law/A-law encode/decode (algoritma Sun, bias `0x84`, clip, segmen A-law), `Resampler` linear streaming dengan fase kontinu lintas frame, `OpusState` (libopus 48 kHz mono 20 ms, encode/decode), `Transcoder` (decode → resample → encode, state resampler/Opus/G.722 per arah), `RtpTranscoder` (header RTP dengan CSRC/extension, strip padding, rewrite payload type + payload, mapping timestamp antar clock 8k↔48k, paket non-PT seperti DTMF/CN diteruskan utuh).
  - `crates/pbx-media/src/lib.rs`: `RelayStream` menyimpan `caller_transcoder`/`callee_transcoder`; `RtpRelay::set_codecs_at(index, caller, callee)`/`set_codecs` membangun dua arah `RtpTranscoder` (None bila codec+PT identik); task relay menerapkan transcode setelah dekripsi SRTP dan sebelum enkripsi SRTP, RTCP tetap diteruskan apa adanya, error transcode → drop + log debug.
  - `crates/pbx-media/src/sdp.rs`: `CodecFormat` (PT/encoding/clock/channels + `rtpmap_line`/`is_dynamic`), `SdpMedia::codec_formats()` (parse `a=rtpmap:` + fallback PT statis), `SdpSession::rewrite_streams_with_formats(...)` (m-line format override, buang `a=rtpmap`/`a=fmtp` lama, emit rtpmap untuk PT dinamis); `rewrite_streams` lama jadi delegasi.
  - `crates/pbx-core/src/accounts.rs`: `Endpoint.codecs: Vec<String>` (serde default) + validasi nama kosong di `add_endpoint`.
  - `crates/pbx-sip/src/negotiation.rs` (baru): `StreamPlan`, `codecs_from_names`/`endpoint_codecs` (map nama→codec, dedupe, abaikan tak dikenal), `choose_codec` (codec pertama dari `m=` yang didukung), `plan_for_offer`, `chosen_from_answer`, `offer_overrides`, `format_for_payload`.
  - `crates/pbx-sip/src/handler.rs`: `CallLeg.codecs` (plan per stream); jalur offer memilih codec caller + daftar codec endpoint callee/trunk (`callee_codec_preference`) lalu mem-rewrite INVITE ke callee; jalur answer memanggil `apply_codec_plan` (relay `set_codecs_at` + override format jawaban ke PT caller); failover trunk ikut memakai plan yang sama dan mewariskan plan ke leg baru.
  - Config/README: `[[endpoint]] codecs = ["ulaw", "opus"]` di `config.toml.example`; README (status codec, perintah tes, baseline 220); test config server `trunk_and_account_config_parses` diperluas ke `codecs`.
  - Tes: 5 unit `negotiation::tests` (mapping nama/urutan, plan offer, tanpa preferensi, format statis/dinamis, pilih dari answer + PT caller), 7 unit `sdp` (termasuk override format + buang rtpmap/fmtp lama, parsing `codec_formats`), 2 integration `crates/pbx-sip/tests/codec_negotiation.rs` (endpoint `opus` + caller PCMU: offer ke callee `RTP/AVP 111` + `a=rtpmap:111 opus/48000`, jawaban ke caller kembali PT 0 tanpa opus, RTP PCMU→Opus dan Opus→PCMU benar-benar ditranscode; endpoint tanpa `codecs` → offer/answer dan media passthrough).
  - Catatan jujur: Opus diterminasi 48 kHz mono (stream stereo dari klien bisa gagal decode lalu di-drop); m-line video tidak ikut dinegosiasikan/ditranscode; re-INVITE menghitung ulang plan tapi belum menguji perubahan codec mid-call; trunk failover memakai plan dari leg caller (belum ada preferensi per target).
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --test codec_negotiation` → 2 passed; `cargo test -p pbx-media --no-fail-fast` → 38 lib + 3 integration passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **220 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal tetap tidak bisa dijalankan (target dir berisi artefak campuran toolchain: dep MSVC vs clippy driver GNU → `E0461`/`E0514`; toolchain MSVC 1.100.1 + `--target-dir` terpisah gagal di build script `opusic-sys`). Clippy menunggu run CI (`windows-latest`, toolchain MSVC).
- [x] **R-403** DTMF 4733/INFO/in-band — 2026-12-22
  - `crates/pbx-media/src/dtmf.rs` (baru): `DtmfDigit` (event code ↔ karakter ↔ pasangan frekuensi baris/kolom), `TelephoneEvent` encode/decode payload RFC 4733 (event, E bit, volume, duration 16-bit), `duration_units(ms)`, dan `InbandDetector` Goertzel 4+4 frekuensi pada blok 20 ms dengan gate energi, rasio nada minimum, dominance 6 dB antar kandidat pada grup yang sama, serta `Started`/`Ended(digit, duration_ms)`.
  - `crates/pbx-media/src/sdp.rs`: `CodecFormat.fmtp` + `with_fmtp`/`fmtp_line`; `rewrite_streams_with_formats` kini ikut menulis `a=fmtp` untuk format override (dipakai telephone-event `0-16`).
  - `crates/pbx-media/src/codec.rs`: `RtpTranscoder::set_dtmf(in, out)` + rewrite payload type telephone-event saat PT antar leg berbeda (payload tidak disentuh).
  - `crates/pbx-media/src/lib.rs`: `RtpRelay::set_dtmf_at(index, caller_pt, callee_pt)` (simpan PT + update kedua arah transcoder), `send_dtmf_at(index, to_caller, digit, duration_ms)` mengirim burst RFC 4733 (paket 20 ms, seq/ts/ssrc berlanjut per arah, paket terakhir E bit, dilindungi SRTP bila leg memakai SRTP), `send_dtmf` untuk stream 0.
  - `crates/pbx-sip/src/negotiation.rs`: `StreamPlan.caller_dtmf/callee_dtmf`, `telephone_event_format`/`telephone_event_pt`, `answered_dtmf_pt`; offer ke callee menambahkan `telephone-event` (PT 101 + `a=rtpmap` + `a=fmtp:101 0-16`) bila caller menawarkannya, dan jawaban ke caller memakai PT telephone-event milik caller.
  - `crates/pbx-sip/src/dtmf.rs` (baru): `DtmfInfo` + `parse_info_dtmf` untuk `application/dtmf-relay` (`Signal=` angka kode event atau karakter, `Duration=`) dan `application/dtmf` (satu digit).
  - `crates/pbx-sip/src/handler.rs`: `apply_codec_plan` memasang `relay.set_dtmf_at` dari plan jawaban; jalur answer menulis `callee_dtmf` ke plan di leg caller; `handle_info` memakai parser baru, tetap mengirim `DtmfReceived`, dan menerjemahkan INFO→RFC 4733 (`relay.send_dtmf_at`) ke leg lawan arah bila leg itu menegosiasikan telephone-event — INFO hanya diteruskan bila terjemahan tidak memungkinkan.
  - Tes: 4 unit `pbx-media::dtmf` (payload referensi RFC 4733 `[5,0x0A,0x06,0x40]`/E bit, mapping digit/frekuensi, deteksi urutan in-band dua digit, penolakan nada tunggal & dua baris ambigu), 1 unit SDP fmtp/format override, 2 integration `crates/pbx-media/tests/dtmf_relay.rs` (burst ke leg tujuan dengan E bit + durasi, rewrite PT telephone-event 101→102), 2 unit `pbx-sip::dtmf` (body `application/dtmf-relay` dan `application/dtmf`), 1 unit `negotiation` telephone-event mirror, 3 integration `crates/pbx-sip/tests/dtmf_bridge.rs` (negosiasi `111 101` → jawaban `0 101`, INFO caller dibridging ke RTP callee dan tidak diteruskan, INFO callee dibridging ke caller, INFO tetap diteruskan saat telephone-event tidak dinegosiasikan).
  - Catatan jujur: detektor in-band belum di-wire ke IVR/ACD (belum ada konsumen); bridging memakai stream 0 (audio) saja; INFO DTMF tidak membawa `Volume=` ke `DtmfReceived` (diisi `None`); tidak ada agregasi digit atau retransmisi bila paket DTMF hilang.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --test dtmf_bridge --test codec_negotiation` → 5 passed; `cargo test -p pbx-media` → 42 lib + 3 codec_relay + 2 dtmf_relay passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **232 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.
- [x] **R-404** Jitter buffer + PLC — 2026-12-22
  - `crates/pbx-media/src/jitter.rs` (baru): `JitterConfig` (clock, packet_ms, min/max depth, max latency), `JitterBuffer` sans-I/O dengan extended sequence (aman wraparound 16-bit), `BTreeMap` per paket, penolakan duplikat/paket telat, batas `max_depth` (overflow tertua dibuang), estimasi jitter interarrival ala RFC 3550 (`jitter += (|D| - jitter)/16`), `target_depth()` adaptif (`ceil(jitter_ms/packet_ms) + 1` dengan clamp min/max), `pop_due(now, limit)` yang mengeluarkan `JitterEvent::Packet` berurutan atau `Lost` saat celah melebihi target depth atau menunggu > `max_latency`, plus `JitterStats` (received/emitted/lost/late/duplicates/overflow).
  - `crates/pbx-media/src/codec.rs`: `Transcoder.last_pcm` + `Transcoder::conceal()` (Opus memakai PLC native libopus lewat decode payload kosong; G.711/G.722 mengulang frame terakhir dengan gain 0.6; sebelum paket pertama → frame senyap), refactor `encode_frame` dipakai bersama `transcode`/`conceal`; `RtpTranscoder::conceal(sequence, timestamp, ssrc)` menghasilkan paket RTP pengganti lengkap (PT outbound, timestamp hasil mapping clock) dan `None` bila kedua leg memakai codec sama.
  - `crates/pbx-media/src/lib.rs`: `RelayStream` menyimpan `caller_jitter`/`callee_jitter` + dua handle task playout; `RtpRelay::set_jitter_at(index, config)`/`set_jitter` mengaktifkan buffer dua arah dan men-spawn task playout `packet_ms` (interval, `MissedTickBehavior::Delay`); task relay menerima RTP terdekripsi dan mendorongnya ke buffer (RTCP tetap langsung), task playout mengeluarkan paket berurutan, transcode, lindungi SRTP, kirim, dan untuk `Lost` memanggil `RtpTranscoder::conceal` dengan timestamp lanjutan (`clock * packet_ms / 1000`) dan SSRC terakhir; semua task playout di-abort saat drop. Jitter default mati sehingga perilaku relay lama tidak berubah.
  - Tes: 6 unit `jitter::tests` (urutan keluar, loss setelah latency, duplikat/telat, target depth adaptif, batas max depth, wraparound sequence), 5 unit PLC di `codec::tests` (decay 0.6 pada G.711, senyap sebelum paket pertama, PLC Opus bisa didekode balik 960 sampel, header `RtpTranscoder::conceal` dengan timestamp ter-mapping 2 080, `None` saat codec sama), 2 integration `crates/pbx-media/tests/jitter_relay.rs` (playout mengurutkan ulang paket 1/3/2 menjadi 1/2/3; paket hilang di-conceal saat transcoding → callee menerima seq 1, 2 (Opus hasil PLC), 3).
  - Catatan jujur: jitter belum diekspos ke config server (`set_jitter` hanya API); PLC hanya jalan bila stream melakukan transcoding (dua leg codec berbeda) karena pass-through tidak punya state codec; task playout mengeluarkan maksimal 8 paket per tick; belum ada metrik/statistik jitter yang diekspos keluar.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-media --no-fail-fast` → **53 lib** + 3 codec_relay + 2 dtmf_relay + 2 jitter_relay passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **245 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.
- [x] **R-405** IVR Playback/Background + MoH — 2026-12-22
  - `crates/pbx-media/src/playback.rs` (baru): `AudioClip` (decode WAV 8/16/24/32-bit int dan 32-bit float via hound, downmix stereo→mono, resample ke 8 kHz pakai `Resampler`, `with_gain`, `duration_ms`), `Playlist` (kumpulan clip + mode loop; loop = sumber MoH), `PlaybackSource` (`next_frame`/`next_frame_of` 20 ms, frame ekor di-pad nol, `is_finished`, `reset`), konstanta `FRAME_SAMPLES`/`FRAME_MS`.
  - `crates/pbx-media/src/codec.rs`: `PcmEncoder` (encode PCM ke PCMU/PCMA/G.722/Opus) untuk playback/announcement; state Opus/G.722 per encoder.
  - `crates/pbx-media/src/lib.rs`: `PlaybackHandle` (`stop()` untuk interrupt/Background, `is_finished()`); `RtpRelay::play_at(index, to_caller, source, payload)`/`play` — task 20 ms yang membaca frame playlist, resample 8 kHz → PCM rate codec, encode, susun header RTP (PT/seq/ts/ssrc), lindungi SRTP leg tujuan, kirim ke peer; berhenti saat playlist habis atau `stop()`.
  - `crates/pbx-acd/src/moh.rs`: `MohPlayer` sekarang memuat file WAV (dan direktori `*.wav` terurut) lewat `AudioClip`, memutar berurutan/loop dengan state di `Mutex` (menghapus `static mut` tone generator), `reset()` baru; `MusicOnHold::generate_audio` tetap menerapkan volume per kelas.
  - Dependency: `hound` ditambahkan ke `pbx-media` (sudah ada di workspace dan `pbx-acd`).
  - Tes: 5 unit `pbx-media::playback` (WAV 16 kHz stereo → mono 8 kHz + durasi, tolak WAV invalid/kosong, frame ekor di-pad lalu selesai, playlist loop, gain), 2 integration `crates/pbx-media/tests/playback_relay.rs` (playlist 80 ms → 4 paket PCMU dengan payload benar lalu task selesai; playback loop dihentikan `PlaybackHandle::stop` tanpa paket lanjutan), 1 tes `pbx-acd` (WAV sementara diputar berulang tanpa senyap).
  - Catatan jujur: playback belum dipicu dialplan/IVR (`R-501`), hanya API relay + crate; `Background` = playback + `stop()` (belum ada auto-stop dari DTMF karena belum ada pemicu); MoH baru mendukung WAV (MP3/Ogg/Opus belum — `symphonia` belum dipakai), mode random belum diimplementasi; `Stream`/`LiveInput` tetap senyap.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-media -p pbx-acd --no-fail-fast` → pbx-media 58 lib + 3 codec_relay + 2 dtmf_relay + 2 jitter_relay + 2 playback_relay, pbx-acd 14 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **253 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.
- [x] **R-406** Recording — 2026-12-22
  - `crates/pbx-media/src/recording.rs` (baru): `RecordingMode` (Mono/Stereo), `Direction`, `CallRecorder` (hound WAV 8 kHz 16-bit; buffer per leg, flush berpasangan, mono = rata-rata kedua leg, stereo = caller kiri/callee kanan, sisi lebih pendek di-pad saat `finish()`), `RecordingSlot` (decoder per leg via `PcmDecoder`, abaikan payload type non-media seperti telephone-event/CN, decode → 8 kHz).
  - `crates/pbx-media/src/codec.rs`: `PcmDecoder` (PCMU/PCMA/G.722/Opus → 8 kHz dengan `Resampler`) dan `rtp_payload()` (strip CSRC/extension/padding) untuk konsumen rekaman.
  - `crates/pbx-media/src/lib.rs`: `RelayStream.recording`; kedua task relay mendorong RTP terdekripsi ke `RecordingSlot` sesuai arah (dilakukan sebelum jitter/transcode, RTCP diabaikan); `RtpRelay::record_at(index, path, mode, caller, callee)`/`record` memulai rekaman dan mengembalikan `RecordingHandle` (`stop()` take+finalize, `is_active()`); rekaman sebelumnya difinalisasi bila diganti; `Drop for RtpRelay` memfinalisasi WAV yang masih aktif.
  - Tes: 3 unit `recording::tests` (stereo caller kiri/callee kanan, mono mix + padding sisi pendek, slot mengabaikan PT DTMF dan hanya menghitung 160 sampel), 1 integration `crates/pbx-media/tests/recording_relay.rs` (caller PCMU + callee Opus dikirim ke relay → WAV stereo 8 kHz berisi audio kedua leg, `stop()` menutup file).
  - Catatan jujur: rekaman hanya dipicu API relay (belum dari dialplan/queue sebagai per-R-501/ACD); decode ulang per leg memakai decoder terpisah (biaya CPU tambahan saat rekaman aktif); format hanya WAV PCM 16-bit (belum Opus/MP3 atau kompresi), belum ada metadata CDR terkait file rekaman.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-media --no-fail-fast` → **61 lib** + 3 codec_relay + 2 dtmf_relay + 2 jitter_relay + 2 playback_relay + 1 recording_relay passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **257 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.
- [x] **R-407** Conference bridge audio — 2026-12-22
  - `crates/pbx-media/src/conference.rs` (baru): `Mixer` sans-I/O (`join` sampai `max_participants`, `leave`, `push` frame per peserta dengan padding/trim + energi, `mix()` menjumlahkan frame peserta lain dengan gain lalu clamp `i16`, `set_mute`, `set_volume`, `active_speaker`), `MixedFrame`, `MixerConfig`.
  - `ConferenceBridge` async: satu socket/port per room, task `select!` antara `recv_from` dan tick 20 ms; peserta auto-join berdasarkan alamat sumber (dibatasi `BridgeConfig::max_participants`), `PcmDecoder`/`PcmEncoder` per peserta dengan codec room, loop mixing meng-encode hasil mix dan mengirim ke tiap peserta (seq/ts/ssrc per peserta, ts naik `clock * 20 ms`), API `addr()` untuk SDP, `participant_count`, `active_speaker`, `mute`, `stop`.
  - Tes: 5 unit `conference::tests` (mix 3 peserta tanpa echo, saturasi + mute, batas peserta/leave, active speaker + gain, padding/trim frame) dan 1 integration `crates/pbx-media/tests/conference_bridge.rs` (3 socket PCMU level 4 000/8 000/12 000 → tiap peserta menerima jumlah dua peserta lain dalam toleransi 20%).
  - Catatan jujur: room belum di-join dari SIP/dialplan (belum ada routing nomor konferensi), satu codec per room (peserta wajib bicara codec room), peserta tidak timeout/keluar otomatis, tanpa RTCP/NACK, video SFU belum; crate `pbx-confbridge` terpisah belum dibuat (implementasi ada di `pbx-media`).
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-media --no-fail-fast` → **66 lib** + 3 codec_relay + 1 conference_bridge + 2 dtmf_relay + 2 jitter_relay + 2 playback_relay + 1 recording_relay passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **263 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.

Gerbang Epic 4: Opus-PCMU transcode bersih, IVR DTMF jalan, recording terputar, konferensi 3 pihak jalan.

## Epic 5 — Routing/Kontrol

- [x] **R-501** Wire dialplan — 2026-12-23
  - `crates/pbx-dialplan/src/lib.rs`: parser ditambah `same =>`, prioritas `n` berurutan (bukan marker `u32::MAX`), `GotoIf`/`ExecIf` sintaks Asterisk (`cond?true:false`) dengan perbandingan `$[...]`, dan matcher pola Asterisk (`X`/`Z`/`N`/`.`/`[set]`, urut spesifisitas, literal seperti `_+1X.` aman); `regex` dihapus dari dependency crate. Engine: substitusi `${EXTEN}`/`${CONTEXT}`/`${CALLERID(num)}`/`${CALLERID(name)}`/`${CHANNEL}`/`${UNIQUEID}`/variabel `Set`, `DialplanEngine::run(context, exten) -> CallFlow` dengan `DialplanAction` (`Dial` tech/dest/timeout/options, `Record`, `Answer`, `Playback`/`Background`, `Hangup(cause)`, `Queue`, `Voicemail`), target `Goto`/`GotoIf` ikut disubstitusi.
  - `crates/pbx-sip/src/handler.rs`: `SipHandler::with_dialplan(Dialplan)` + `with_dialplan_options(DialplanOptions { default_context, sound_dir, recordings_dir })`; INVITE memilih konteks (`Endpoint.context` → identify → `default_context`), menjalankan flow: `Dial(SIP/PJSIP)` merutekan ke destination hasil dialplan dan menulis ulang Request-URI kalau callee, `Hangup(cause)` dipetakan (17→486, 18/19→480, 21→403, default 404), `Answer`+`Playback` dijawab lokal 200 OK dengan SDP relay + playback WAV (memakai kunci SDES caller bila ada), `PlaybackHandle` dihentikan saat BYE/CANCEL, `Record(file)` memulai rekaman WAV dua leg saat callee menjawab; tanpa dialplan perilaku lama tetap.
  - `crates/pbx-media/src/lib.rs`: perbaikan socket pengiriman playback/DTMF (`to_caller` memakai socket caller, `to_callee` memakai socket callee) agar sumber paket cocok dengan alamat yang diiklankan di SDP.
  - `crates/pbx-server`: `[dialplan] path/default_context/sound_dir/recordings_dir` + memuat file `extensions.conf` saat startup (log jumlah context) dan mendaftarkannya ke handler; `config.toml.example` dan README diperbarui.
  - Tes: 6 unit baru `pbx-dialplan` (prioritas `n`/`same`, pattern, spesifisitas, substitusi variabel, `GotoIf` true/false, `Background`/`Record`); 4 integration `crates/pbx-sip/tests/dialplan_routing.rs` (Dial reroute + rewrite Request-URI, `Hangup(17)`→486 dan ext tidak ada→404, IVR 200 + 4 paket PCMU lalu BYE, `Record` menghasilkan WAV berisi audio caller); 1 unit config `dialplan_config_parses`.
  - Catatan jujur: hanya teknologi `SIP`/`PJSIP` yang didukung di `Dial` (lain → 503); pre-dial `Playback` sebelum `Dial` tidak dijalankan (Dial diprioritaskan); `Queue`/`Voicemail` belum tersambung (503); playback non-loop dan tidak auto-hangup setelah file selesai; label `GotoIf` belum didukung; `include` belum dipakai saat pencarian context; rekaman hanya stream 0 mono WAV.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-dialplan` → 11 passed; `cargo test -p pbx-sip --test dialplan_routing` → 4 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **274 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.

- [x] **R-502** HTTP Router webhook — 2026-12-23
  - `crates/pbx-sip/src/router.rs` (baru): `WebhookRouter`/`WebhookRouterConfig` (URL + timeout, `reqwest` client `.no_proxy()`), `RouteWebhookRequest { call_id, from, to, context }`, `RouteWebhookResponse` ter-tag `action` (`dial` destination/record, `playback` files/record, `hangup` code/reason/cause, `dialplan`, `continue`), `RouterError` (request/status/decode); 204/body kosong dianggap `continue`.
  - `crates/pbx-sip/src/handler.rs`: `SipHandler::with_webhook_router`; `handle_with_media_on` (jalur async server) melakukan `precheck_webhook` untuk INVITE awal: lewati Replaces/re-INVITE, jangan panggil webhook bila endpoint ber-auth tanpa `Authorization`, jalankan precheck security sekali (refactor `check_security_request` + `handle_transport_inner_checked(..., skip_security)`), panggil webhook dengan metadata call/context, simpan rute sementara di `pending_routes` lalu `handle_invite` memakainya sebelum dialplan; respons dipetakan ke rute `Dial`/`Local`/`Reject`; error HTTP/timeout/JSON invalid/destination kosong di-log lalu fallback ke dialplan (`continue`/`dialplan`/204 juga fallback); `DialplanRoute::Reject.reason` jadi `String` agar reason webhook dipakai; `pending_routes` dibersihkan setelah request diproses.
  - `crates/pbx-server`: `[router] url/timeout_ms` di config + wiring `WebhookRouter` saat startup; `config.toml.example`, README, dan `crates/pbx-sip/src/lib.rs` (export router) diperbarui.
  - Tes: 2 unit `pbx-sip::router` (parse semua action + serialisasi request), 1 unit handler (mapping cause→486, dial kosong→fallback, playback/dialplan/continue), 6 integration `crates/pbx-sip/tests/routing_webhook.rs` (dial mengalahkan dialplan + payload tervalidasi, hangup 486 tanpa forward, HTTP 500 fallback, `continue` fallback, timeout fallback, playback dijawab lokal 200), 1 unit config `router_webhook_config_parses`.
  - Catatan jujur: webhook hanya jalan di `handle_with_media_on` (jalur server; `handle()`/`handle_transport()` sinkron tidak memanggilnya); tidak ada autentikasi/HMAC untuk request masuk (menunggu R-505 untuk event keluar); webhook dipanggil sebelum validasi digest sebenarnya bila `Authorization` ada; tidak ada retry/caching; decision `record` dipakai tapi timeout dial dari webhook belum ada di skema; rute webhook diutamakan di atas dialplan.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --test routing_webhook` → 6 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **284 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.

- [x] **R-503** WebSocket control originate/bridge/transfer/hold/play/record — 2026-12-23
  - `crates/pbx-sip/src/handler/control.rs` (baru): method kontrol di `SipHandler` — `control_originate` (bind RTP relay, offer SDP PCMU, INVITE UAC ke endpoint terdaftar via registry), `control_bridge` (cross-wire `caller_peer` dua relay), `control_hold`/unhold (`re-INVITE` dengan SDP `a=inactive`/`a=sendrecv`, `local_cseq` naik, pending transaction), `control_transfer` (REFER `Refer-Sub: false` + `Refer-To`), `control_play` (WAV via `locate_audio_file` + `RtpRelay::play_at`), `control_record` (WAV mono/stereo via `record_at`); handler `handle_response` sekarang mengonsumsi respons pending control (ACK untuk re-INVITE, konsumsi REFER 202/error, update `remote_sdp`), menangani respons call control satu-leg (`peer_key` kosong: update state, set `callee_peer` dari SDP jawaban, kirim ACK), dan `CallControlError`/`OriginateOutcome` diekspor.
  - `crates/pbx-media/src/lib.rs`: ekstraksi PTT recording dipindah sebelum pengecekan `destination` sehingga call satu-leg tanpa caller peer tetap merekam audio masuk.
  - `crates/pbx-api/src/control.rs` (baru): `CallController` menerima JSON `originate`/`bridge`/`transfer`/`hold`/`unhold`/`play`/`record` (alias `id`/`command`/`action`/`type`), meneruskan outbound SIP ke channel `mpsc`, `ControlResponse` + `ControlError`.
  - `crates/pbx-api/src/ws.rs`: placeholder diganti server axum `/ws` (`WsServer::new/with_controller`, `start`, `serve_listener`) yang mengirim respons JSON per perintah dan broadcast `WsEvent`; `lib.rs` menyesuaikan `WsServer::new(config)` dan ekspor controller.
  - `crates/pbx-server`: `[ws] enabled/bind_addr`, wiring `CallController` + channel outbound ke `TransportHub` di main loop; `config.toml.example`, README, `Cargo.toml` (`pbx-api`, `futures-util`) diperbarui.
  - Tes: 2 unit `pbx-sip::handler::control` (rewrite arah SDP, parse Contact respons) + 2 unit `pbx-api::control` (envelope/alias, validasi request), 4 integration `crates/pbx-api/tests/ws_control.rs` (originate → 200/ACK → play 4 paket PCMU → record WAV berisi audio lalu BYE; bridge dua originated call dua arah; hold/unhold re-INVITE + ACK + REFER 202; perintah invalid/unknown), 1 unit config `ws_control_config_parses`.
  - Catatan jujur: server WebSocket belum memakai auth/JWT (auth/metrics di scaffold lama), `max_connections`/`ping_interval_secs` belum dipakai; originate hanya endpoint terdaftar via registry (bukan trunk), offer PCMU tanpa negosiasi codec/SRTP; bridge menyambungkan sisi caller media (paling tepat untuk call hasil originate; call B2BUA biasa bisa mix); transfer mengirim REFER keluar ke leg, bukan mengganti leg di server; hold memilih leg caller/fallback callee; record belum punya perintah stop terpisah (finalisasi saat relay drop/BYE); pending control transaction belum timeout; tanpa perintah hangup.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-api --test ws_control` → 4 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **293 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.

- [x] **R-504** Wire ACD dasar — 2026-12-24
  - `crates/pbx-acd`: `AcEngine::queue_by_name`/`select_agent`, `CallQueue::dequeue_call` (dequeue call spesifik saat agent menjawab), `Router::next_round_robin_agent` mengurutkan agent available by extension/name agar rotasi deterministik, `RouteStrategy` serde snake_case + `Default`; export `QueuedCall`/`AgentConfig`.
  - `crates/pbx-sip/src/handler.rs`: `DialplanRoute::Queue` dari `DialplanAction::Queue`; `SipHandler::with_acd(Arc<AcEngine>)`; INVITE `Queue(name)` → enqueue `QueuedCall`, pilih agent round-robin, set agent `Ringing`, teruskan INVITE ke AOR agent (leg callee membawa `QueueLegInfo`); respons 2xx → agent `OnCall` + `dequeue_call`; respons ≥300, BYE, CANCEL → agent dilepas ke `Available` + call dihapus dari antrean (abandoned saat pra-jawab); tanpa agent/antrean penuh → 503; field `queue` ditambahkan di semua konstruksi `CallLeg`.
  - `crates/pbx-server`: `[[queue]]`/`[[agent]]` di config, `build_acd` membangun `AcEngine` (queue + agent state `Available`), di-wire ke handler; `config.toml.example` dan README diperbarui (status ACD/dialplan, perintah tes, baseline 297).
  - Tes: 3 integration `crates/pbx-sip/tests/acd_queue.rs` (tiga panggilan berurutan ke queue `support` dirutekan 1001→1002→1001 dengan 200 OK + RTP relayed ke agent, state agent Ringing→OnCall→Available; tidak ada agent → 503 tanpa call tertinggal; agent 486 → caller 486, agent Available, antrean kosong); 1 unit config `acd_config_parses`.
  - Catatan jujur: hanya satu percobaan agent per panggilan (tanpa failover ke agent berikutnya), pemanggil tidak ditahan dengan MoH/announcement saat antre, tanpa timer wrap-up/timeout antrean, strategi selain round-robin belum di-wire, `recording_enabled` queue belum dipicu, dan agent hanya dipilih lewat registry by extension.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-sip --test acd_queue` → 3 passed; `cargo test -p pbx-server` → 10 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **297 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.

- [x] **R-505** Webhook event/CDR retry+HMAC — 2026-12-24
  - `crates/pbx-api/src/webhook.rs`: delivery nyata JSON POST ke endpoint enabled dengan filter event (`*`/nama), retry exponential backoff (`retry_attempts`, `retry_backoff_ms`, `timeout_secs`), header `X-Rusterisk-Event/Delivery/Timestamp/Signature`; HMAC-SHA256 manual via sha2 (`sign_payload`/`verify_signature`, format `sha256=<hex>` atas `<timestamp>.<body>`) dengan verifikasi vektor RFC 4231; `deliver_event` mengembalikan `WebhookDelivery` per endpoint, `trigger` log hasil; event `ChannelStateChanged` dan `CdrBatch` ditambah + serde `type` snake_case; `event_name()` untuk filter/header; export tipe/helper baru.
  - `crates/pbx-server/src/webhook_bus.rs` (baru): `WebhookDispatcher` memetakan event core: `CallCreated` → `call_started`, `CallStateChanged` → `channel_state_changed` (`staging`/`dialing`/`ringing`/`up`/`hangup`), `Established` mencatat `answered`, `Terminated` → `call_ended` + `cdr_generated` (CDR JSON in-memory: `call_id`/`from`/`to`/`direction`/`started_at`/`answered_at`/`ended_at`/`duration_secs`/`talk_secs`/`reason`) dan buffer `cdr_batch` (flush saat `cdr_batch_size` atau interval), `DtmfReceived` → `custom` `dtmf_received`; `spawn_event_pump` berlangganan event bus + ticker flush.
  - `crates/pbx-server`: `[webhook] retry_attempts/timeout_secs/retry_backoff_ms/cdr_batch_size/cdr_batch_interval_secs` + `[[webhook.endpoint]] id/url/events/secret/enabled` di config dan wiring `WebhookManager` + pump di `main.rs`; `config.toml.example` dan README diperbarui (status, perintah tes, baseline 310).
  - Tes: 7 unit `pbx-api::webhook` (vektor HMAC RFC 4231, signature timestamp/body/tamper, nama event ↔ serde type, filter exact/wildcard, retry 2x gagal lalu sukses + verifikasi signature + delivery id sama, filter saat `trigger`, budget retry habis → gagal `attempts=2`); 5 unit `pbx-server::webhook_bus` (mapping lifecycle + CDR fields, batch saat buffer penuh, `flush_cdr_batch`, DTMF custom, pump end-to-end event bus → HTTP collector menerima `call_started`/`channel_state_changed:up`/`hangup`/`call_ended`/`cdr_generated`); 1 unit config `webhook_config_parses`.
  - Catatan jujur: CDR dibangun in-memory dari event bus (belum persist ke SQLite/PostgreSQL, belum CEL push), outbox delivery belum durable (retry hanya in-process, hilang saat restart), pengiriman per event di-spawn independen (urutan antar event tidak dijamin ketat), belum ada verifikasi replay/window timestamp di sisi penerima atau rotasi secret, dan endpoint REST webhook masih placeholder.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-api` → 10 lib + 4 ws_control passed; `cargo test -p pbx-server` → 16 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **310 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.

Gerbang Epic 5: routing webhook dipatuhi, queue dua agen bergantian benar.

## Epic 6 — Persistence/Operasional (penutup L1)

- [x] **R-601** SQLite+PostgreSQL endpoint/CDR/CEL/recording — 2026-12-24
  - `crates/pbx-acd/src/store.rs` (baru): `Backend::from_url` (`sqlite:`/`:memory:`/`*.db` vs `postgres://`/`postgresql://`), `Store::connect` (pool SQLite/Pg; SQLite in-memory satu koneksi) + `migrate` (DDL idempoten untuk tabel `endpoints`, `cdr`, `cel`, `recordings` + index), `upsert_endpoint`/`endpoints`, `save_cdr`/`cdrs_for_call`/`cdrs_for_call_ref`, `save_cel`/`cel_for_call`/`cel_for_call_ref`, `save_recording`/`recordings_for_call`/`recordings_for_call_ref`; kolom urut `timestamp`/`event_time`/`started_at` disimpan nanodetik; `call_uuid` UUIDv5 deterministik dari SIP Call-ID; payload CDR/CEL sebagai JSON di kolom `data` dengan kolom kunci terindeks; `StoreError`.
  - `crates/pbx-core`: `EndpointStore::upsert_endpoint`; event baru `Event::RecordingStarted { call_id, path, mode }`; `Cdr`/`CelEvent` derive `PartialEq`.
  - `crates/pbx-sip`: `start_recording` (dialplan `Record`) dan `control_record` (WS) mengirim `Event::RecordingStarted` saat rekaman WAV mulai.
  - `crates/pbx-server/src/storage_bus.rs` (baru): `StorageWriter` memetakan event core → CDR (`Start`/`Answer`/`End` dengan `duration_secs`/`talk_time_secs`/`NormalClearing`, metadata `call_ref`), CEL (`ChannelCreate`/`Update`/`Progress`/`Ring`/`Answer`/`Hangup` + state, `DTMF` dengan extra digit/duration/volume), `RecordingStarted` → `RecordingRecord`; `load_endpoints` memuat endpoint DB ke `EndpointStore` (override config id sama, auto-register AOR); `spawn_storage_pump` berlangganan event bus.
  - `crates/pbx-server`: `[storage] url` di config + pembuatan store/migrasi + load endpoint + pump di `main.rs`; `config.toml.example`, README, dan progress diperbarui.
  - Tes: 6 unit `pbx-acd::store` (deteksi backend URL, `call_uuid` deterministik, migrasi idempoten + endpoint roundtrip/upsert, CDR roundtrip semua field + urutan timestamp + query by call_ref, CEL roundtrip, recording roundtrip + update); 4 unit `pbx-server::storage_bus` (lifecycle → CDR/CEL, DTMF + recording metadata, pump end-to-end dari Registry, `load_endpoints` override endpoint config + map AOR); 1 unit config `storage_config_parses`.
  - Catatan jujur: jalur PostgreSQL (DDL/query `$1..$n`, pool) sudah diimplementasi dan dipilih dari URL tetapi belum dites live karena tidak ada server PostgreSQL di mesin ini; CDR/CEL disimpan sebagai JSON payload + kolom kunci (belum kolom relasional penuh), belum ada API query CEL terpisah/REST, CSV/ODBC/ARA penuh (queue/voicemail) belum, durasi rekaman belum di-update setelah capture selesai, dan `CdrBatch` masih belum memakai store.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-acd` → 20 passed; `cargo test -p pbx-server` → 21 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **321 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.
- [x] **R-602** Web console RBAC + WebRTC phone — 2026-12-24
  - `crates/pbx-api/src/auth.rs`: `Role` (admin/supervisor/agent/viewer → permission sets termasuk `*`), `UserConfig`, `Claims::allows`, `AuthManager::login` (token + claims, perbandingan password constant-time), `authenticate` (JWT Bearer/query token, `X-API-Key`), `create_role_token`, `AuthError`; `AuthConfig.users`; export `Role`/`UserConfig`/`ApiKeyConfig`/`AuthError`.
  - `crates/pbx-api/src/console.rs` + `assets/console.html` (baru): listener axum yang sama dengan `/ws` menyajikan console `GET /` (login JWT, panel WebRTC phone, WS control, tombol API), `POST /api/v1/auth/login`, `GET /api/v1/auth/me`, `POST /api/v1/webrtc/offer`, `DELETE /api/v1/webrtc/:peer_id`, placeholder RBAC `/api/v1/{calls,queues,agents,cdrs,cel,config,webhooks}` + `/metrics`; middleware RBAC memetakan method+path → permission (`calls:read/write`, `queues:*`, `agents:*`, `cdrs:read`, `webhooks:*`, `config:*`, `metrics:read`, `phone:use`, `/ws` `calls:write`), menerima Bearer/`?token=`/`X-API-Key`, balas 401/403 JSON; `POST /api/v1/calls` meneruskan originate ke `CallController` (default command originate).
  - `crates/pbx-api/src/ws.rs`: `WsServer::with_auth(Arc<AuthManager>)` + `with_webrtc(Arc<WebRtcSfu>)`; state membawa auth/webrtc/controller; `new`/`with_controller` tetap tanpa auth untuk kompatibilitas.
  - `crates/pbx-media/src/webrtc.rs`: peers `Arc<Mutex<HashMap<..>>>`, method akses `&self`, `accept_audio_offer`; event loop `start()` berbagi peers (peer bisa masuk setelah start), break saat `Output::Timeout` (sebelumnya busy-loop saat start dipanggil), forward media antar peer; `Drop` tetap stop.
  - `crates/pbx-server`: `[ws] jwt_secret/jwt_expiry_secs` + `[[ws.user]] username/password/name/role` (`jwt_secret` wajib jika ada user, validasi role); `webrtc_sfu` hidup sebagai `Arc` dipakai bersama console + forwarder event SFU; `WsServer` diberi auth + sfu; `config.toml.example`/README/progress diperbarui.
  - Tes: 5 unit `pbx-api` (role/permission sets, login/token, authenticate JWT/query/API key, permission map method+resource, public path/token extraction) + 4 integration `crates/pbx-api/tests/console_rbac.rs` (console HTML/login/me/401; RBAC read/write viewer/agent/admin + API key; WS tanpa token/viewer ditolak, agent connect+command; WebRTC offer anonymous 401/viewer 403/agent 200 + offerer str0m menerima answer + invalid 400 + DELETE menghapus peer); 1 unit `pbx-media::webrtc::accepts_audio_offer_while_event_loop_runs`; 1 config `ws_console_rbac_config_parses`.
  - Catatan jujur: endpoint list REST di console masih placeholder (hanya `POST /calls` yang originate lewat `CallController`); media WebRTC browser belum dibridge ke leg SIP/ACD; password user tersimpan plaintext di config (belum hash/LDAP/OIDC/MFA); token disimpan in-memory di JS (reload = logout); console `GET /` tidak dilayani jika `[ws] enabled=false`; belum ada rate limit khusus login/REST.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-api --test console_rbac` → 4 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **332 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.
- [x] **R-603** Prometheus/OpenTelemetry/log JSON — 2026-12-24
  - `crates/pbx-api/src/metrics.rs`: `MetricsExporter` memakai `PrometheusBuilder::build_recorder()` + `PrometheusHandle` dengan `OnceLock` global recorder; `render()`/`gather()` teks Prometheus; `router()` (`GET /metrics`) dan `serve_http(bind)` standalone listener; `MetricsConfig` dipertahankan.
  - `crates/pbx-api/src/telemetry.rs` (baru): `Telemetry::init(enable, endpoint)` membangun OTLP/tonic `SpanExporter` + `TracerProvider` (batch + runtime Tokio), set global tracer provider, validasi endpoint wajib; `record_span(name, attrs)` membuat/menutup span lewat global tracer (no-op bila tidak aktif); `shutdown()`; export `Telemetry`.
  - `crates/pbx-api`: `WsState`/`WsServer::with_metrics`; console `/metrics` merender handle (fallback teks bila exporter tidak aktif); middleware menambah counter `rusterisk_http_requests_total{method,path,status}` (path dinormalisasi low-cardinality) + span `http.request`; WebRTC offer/close menambah counter `rusterisk_webrtc_offers_total`/`_offer_errors_total`/`_closes_total` + span `webrtc.offer`.
  - `crates/pbx-server/src/logging.rs` (baru): `LogFormat` text/json, `parse_level`, `init_logging` memilih `tracing-subscriber` fmt text atau json (max level); `main` memuat config sebelum init logging.
  - `crates/pbx-server/src/observability.rs` (baru): `spawn_metrics_pump` berlangganan event bus → counter/gauge/histogram calls/active/terminated/duration/registrations/unregistrations/endpoints/dtmf/recordings + span `call.created`/`call.state`/`endpoint.*`/`call.dtmf`/`recording.started`; span `sip.message` per pesan di loop transport.
  - `crates/pbx-server`: `[logging] format/level` + `[metrics] enabled/bind_addr/enable_otel/otel_endpoint` config; `MetricsExporter` dibuat saat enabled + listener standalone, `Telemetry::init`, metrics pump, `WsServer::with_metrics`, `telemetry.shutdown()` saat graceful exit; `config.toml.example`/README/progress diperbarui.
  - Tes: 2 unit `pbx-api::metrics` (render counter/gauge + alias `gather`; listener HTTP standalone menyajikan `text/plain`), 1 unit `pbx-api::telemetry` (disabled no-op; endpoint wajib/blank ditolak), 1 unit `console::metric_path`; assertion metrics body di `console_rbac` (counter HTTP muncul + path `/api/v1/calls`); 2 unit `pbx-server::logging` (parse format/level; subscriber JSON menghasilkan line dengan `level`/`fields`), 1 unit `observability` (pump mencatat calls/registrations/dtmf/terminated/duration ke render Prometheus), 1 config `logging_and_metrics_config_parse`.
  - Catatan jujur: export OTLP belum diverifikasi ke collector hidup (hanya builder + provider diinisialisasi; span diuji no-op saat disabled); instrumentasi trace masih minimal (span per pesan SIP/event, belum propagasi context per transaksi/media flow); metrik queue/agent/webhook/DB belum diinstruments; JSON log belum punya config per-module/pretty; `/metrics` standalone tidak ber-auth (hanya bind address admin).
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-api --lib` → 19 passed; `cargo test -p pbx-server` → 26 passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **340 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.
- [x] **R-604** Docker + binary release Linux/Windows — 2026-12-24
  - `Dockerfile`: builder `rust:1-bookworm` (build-essential/cmake/pkg-config/libssl-dev/libopus-dev/clang), `COPY Cargo.toml Cargo.lock`, `cargo build --release --locked -p pbx-server` dengan BuildKit cache mount registry+target, salin binary ke `/tmp`; runtime `debian:bookworm-slim` (ca-certificates/libssl3/libopus0), user non-root `rusterisk` uid 10001, config `/etc/rusterisk/config.toml` dari `config.toml.example`, `RUSTERISK_CONFIG`, expose port SIP/TLS/WS/WSS/console/metrics/TURN/RTP, `VOLUME /var/lib/rusterisk`, `STOPSIGNAL SIGINT`, label OCI + `ARG RUSTERISK_VERSION`.
  - `.dockerignore`: tambah `dist/`, `scripts/`, `*.zip`, `*.tar.gz`, `*.sha256` (Cargo.lock tetap masuk context).
  - `scripts/package-release.ps1` + `scripts/package-release.sh`: packaging lokal `rusterisk-<version>-<platform>.zip` (Windows) / `.tar.gz` (Linux/macOS) berisi binary `pbx-server(.exe)`, `config.toml.example`, README, LICENSE*; default version dari `Cargo.toml`, strip prefix `v`; menulis `<archive>.sha256`; argumen version/binary/out-dir untuk test.
  - `.github/workflows/release.yml`: trigger tag `v*` + `workflow_dispatch`; matrix ubuntu-latest + windows-latest (MSVC env `CC/CXX=cl.exe`), install deps Linux, `cargo build --release --locked -p pbx-server`, smoke `--version`, package via script, upload artifact, publish GitHub release (`softprops/action-gh-release@v2`) untuk tag; job docker buildx build/push ke `ghcr.io/<repo>` (tag ref, sha, latest untuk tag) dengan cache GHA.
  - `crates/pbx-server/src/cli.rs` + `main.rs`: `--version/-V` (`rusterisk <version>`), `--help/-h`, argumen tak dikenal exit 2; `Cargo.toml` `[profile.release]` opt-level 3, thin LTO, codegen-units 1, strip.
  - Tes: 2 unit `cli` (parse flag/help precedence/unknown; version line); 2 integration `crates/pbx-server/tests/release_packaging.rs` (Dockerfile/release.yml/.dockerignore memuat locked build, cross-platform matrix, artifact/release/docker steps; menjalankan script packaging dengan dummy binary + version 9.9.9 → archive + checksum SHA-256 valid).
  - Catatan jujur: `docker build` tidak dijalankan di mesin ini (tidak ada Docker daemon) dan workflow GitHub Actions belum dijalankan remote; script `.sh` tidak dieksekusi lokal di Windows (hanya diuji lewat CI Linux nanti); image belum multi-arch (hanya platform runner) dan belum ada signing/notarization/SBOM.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-server --test release_packaging` → 2 passed; `cargo run -q -p pbx-server -- --version` → `rusterisk 0.1.0`; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **344 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.
- [x] **R-605** Dokumentasi + backup/restore — 2026-12-24
  - `docs/quickstart.md`: Docker build/run, config minimal dua endpoint + dialplan, registrasi softphone, panggilan pertama, verifikasi console/metrics/CDR, troubleshooting.
  - `docs/configuration.md`: referensi semua section config (`sip`, `media`, `logging`, `metrics`, `security`, `webrtc`, `turn`, `dialplan`, `router`, `ws`, `webhook`, `storage`, akun/trunk, queue/agent) + CLI.
  - `docs/api.md`: auth/RBAC role-permission, endpoint REST console, WS control JSON, WebRTC offer/close, webhook header/HMAC/event, metrics/OTel.
  - `docs/operations.md`: backup/restore SQLite + recordings + config, PostgreSQL `pg_dump`/`pg_restore`, upgrade, observability, troubleshooting, security notes.
  - `crates/pbx-acd/src/store.rs`: `sqlite_file_path` (parse URL SQLite), `Store::backup_sqlite_to` (`VACUUM INTO '<path>'`), `Store::close()`, `StoreError::Unsupported`, plus `Store::connect` kini `create_if_missing(true)`.
  - `crates/pbx-server/src/backup.rs` (baru): `create_backup` (validasi out dir kosong, snapshot SQLite, salin recordings rekursif, salin config, tulis `manifest.json` dengan versi/timestamp/files), `restore_backup` (baca manifest, salin DB ke path dari `[storage] url`, salin recordings ke `[dialplan] recordings_dir`), error jelas untuk PostgreSQL.
  - `crates/pbx-server/src/cli.rs` + `main.rs` + `config.rs`: subcommand `backup --out <dir> [--config]` dan `restore --from <dir> [--config]`, `Config::load_from`, helper `load_cli_config`; help text diperbarui.
  - Tes: 2 unit `pbx-acd::store` (`sqlite_urls_map_to_file_paths`, `sqlite_backup_creates_readable_copy`); 1 unit `cli` (`parses_backup_and_restore_subcommands`); 2 unit `backup` (round-trip backup/restore SQLite+recordings+config dengan verifikasi endpoint dari DB hasil restore; tolak out dir non-empty dan PostgreSQL).
  - Catatan jujur: backup/restore PostgreSQL tidak otomatis (dokumentasi `pg_dump`/`pg_restore`); backup storage SQLite `:memory:` ditolak (VACUUM INTO dari in-memory tidak menghasilkan file); restore tidak menimpa `config.toml` dan harus saat server berhenti; backup tidak mengompresi/checksum; quickstart Docker belum diuji end-to-end di mesin ini (tidak ada Docker daemon) sehingga gerbang L1 belum terverifikasi nyata.
  - Bukti: `cargo fmt --all -- --check` exit 0; `cargo test -p pbx-acd` → 22 passed; `cargo test -p pbx-server` → 31 unit + 2 integration passed; `cargo test --workspace --no-fail-fast` (env MSVC `vcvars64.bat`, `CC=cl.exe`, `CXX=cl.exe`) → **349 passed, 0 failed, 0 ignored**.
  - Catatan jujur (lingkungan): `cargo clippy` lokal masih tidak bisa dijalankan (artefak target dir campuran toolchain); menunggu CI `windows-latest`.

Gerbang L1: Docker dari nol sampai panggilan pertama < 15 menit hanya mengikuti dokumentasi.

## Epic 7 — AI/Analitik

- [ ] **R-701** Wire AI bridge STT/TTS
- [ ] **R-702** AI peserta panggilan barge-in/transfer
- [ ] **R-703** Transkrip offline+live
- [ ] **R-704** Capture SIP+RTP per panggilan
- [ ] **R-705** Enkripsi field sensitif

Gerbang Epic 7: AI menjawab, bisa diinterupsi, transkrip tersimpan.

## Epic 8 — Skala/HA

- [ ] **R-801** Load test 100/500/1000/5000 panggilan
- [ ] **R-802** Persistensi registrar/dialog + pemulihan restart
- [ ] **R-803** Multi-node locator/transfer/CDR single-writer
- [ ] **R-804** Zero-downtime upgrade

Gerbang Epic 8: hasil load test bisa direproduksi pihak lain.

## Epic 9 — Commerce (L2)

- [ ] **R-901** Platform lisensi/trial/grace/offline signed
- [ ] **R-902** IVR visual editor + simulasi + versi/rollback
- [ ] **R-903** Voicemail Pro + MWI + transkrip + email
- [ ] **R-904** LDAP/SAML/OIDC/MFA + audit log
- [ ] **R-905** Endpoint manager auto-provisioning Yealink/Fanvil/Grandstream/Cisco
- [ ] **R-906** Branded mail DKIM/SPF
- [ ] **R-907** Tenant dasar + RBAC console

Gerbang L2: trial teraktivasi lisensi, IVR editor jalan, IP phone ter-provision otomatis.

## Epic 10 — Wholesale (L3)

- [ ] **R-1001** Multi-tenant isolasi penuh
- [ ] **R-1002** Rate deck prefix terpanjang/effective date/multi-currency
- [ ] **R-1003** Routing profile + LCR + number rewriting + header manipulation
- [ ] **R-1004** Circuit breaker ASR/ACD + failover
- [ ] **R-1005** Billing prepaid real-time + suspend
- [ ] **R-1006** Postpaid credit limit + invoicing + pajak
- [ ] **R-1007** Batas CPS/konkurensi per tenant/trunk
- [ ] **R-1008** Laporan margin + rekonsiliasi
- [ ] **R-1009** API wholesale saldo/CDR/rate

Gerbang L3: dua tenant dua carrier, LCR benar, prepaid berhenti tepat saat saldo habis, invoice cocok CDR sampai sen terakhir.

## Epic 11 — Contact Center (L4)

- [ ] **R-1101** Agen + state + wrap-up + reason
- [ ] **R-1102** Skill group routing
- [ ] **R-1103** Strategi ACD lengkap + overflow
- [ ] **R-1104** Supervisor listen/whisper/barge
- [ ] **R-1105** Wallboard SLA/ASA/abandon
- [ ] **R-1106** Screen-pop
- [ ] **R-1107** Callback + outbound campaign
- [ ] **R-1108** QA recording + CSAT
- [ ] **R-1109** Laporan AHT/FCR/occupancy

Gerbang L4: simulasi 10 agen 3 skill 100 panggilan, SLA dan laporan cocok data mentah, whisper tidak terdengar pelanggan.

## Epic 12 — Diferensiasi Asterisk (L5, setelah Epic 5)

- [ ] **R-1201** Kompatibilitas extensions.conf
- [ ] **R-1202** AMI
- [ ] **R-1203** ARI
- [ ] **R-1204** Voicemail/MWI Asterisk
- [ ] **R-1205** ConfBridge
- [ ] **R-1206** Presence/BLF
- [ ] **R-1207** Fax T.38/T.30 sampai PDF/TIFF + routing DID

Gerbang L5: dialplan Asterisk contoh jalan tanpa diubah, klien AMI/ARI standar bisa mengendalikan panggilan.
