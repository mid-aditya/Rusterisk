# Configuration reference

`pbx-server` reads TOML from `RUSTERISK_CONFIG` (default `./config.toml`).
Without a file the built-in defaults apply. `config.toml.example` contains a
commented copy of every section.

## CLI

```text
pbx-server [--help | -h] [--version | -V]
pbx-server backup --out <dir> [--config <path>]
pbx-server restore --from <dir> [--config <path>]
```

`--config` overrides `RUSTERISK_CONFIG` for backup/restore.

## `[sip]`

| Key | Default | Description |
|---|---|---|
| `bind` | `0.0.0.0:5060` | UDP SIP listener (required) |
| `tcp_bind` | none | Optional TCP SIP listener |
| `tls_bind` | none | Optional TLS SIP listener |
| `ws_bind` | none | Optional SIP-over-WebSocket listener (RFC 7118) |
| `wss_bind` | none | Optional secure WebSocket listener (uses TLS cert/key) |
| `tls_cert` / `tls_key` | none | PEM certificate and private key (PKCS#8/PKCS#1/EC) |
| `tls_reload_secs` | `60` | Certificate hot-reload interval |

## `[media]`

| Key | Default | Description |
|---|---|---|
| `bind` | `0.0.0.0` | Local IP for RTP relay sockets |
| `advertise_ip` | `127.0.0.1` | IP written into SDP for the relay |

## `[logging]`

| Key | Default | Description |
|---|---|---|
| `format` | `text` | `text` or `json` (structured JSON lines) |
| `level` | `info` | `trace`, `debug`, `info`, `warn`, `error` |

## `[metrics]`

| Key | Default | Description |
|---|---|---|
| `enabled` | `false` | Install the Prometheus recorder and metrics pump |
| `bind_addr` | `0.0.0.0:9090` | Standalone `GET /metrics` listener when enabled |
| `enable_otel` | `false` | Enable OTLP trace export |
| `otel_endpoint` | none | OTLP/tonic endpoint (required when `enable_otel = true`) |

The console also exposes `/metrics` (RBAC permission `metrics:read`) when a
metrics exporter is configured.

## `[capture]`

| Key | Default | Description |
|---|---|---|
| `enabled` | `false` | Enable per-call pcap capture |
| `dir` | `captures` | Output directory for capture files |
| `include_sip` | `true` | Record inbound/outbound SIP datagrams by `Call-ID` |
| `include_rtp` | `true` | Attach pcap sinks to RTP relays to record RTP/RTCP ingress |

Each `Call-ID` gets one file `<sanitized-call-id>-<hash>.pcap` in classic pcap
format with `LINKTYPE_RAW` (101): records contain synthetic IPv4/IPv6 + UDP
headers plus the captured payload (SIP messages or decrypted RTP/RTCP packets).
Writers are flushed per packet and closed when the call reaches the Terminated
state; late packets append to the same file. Capture files are not included in
`pbx-server backup`; archive the capture directory separately if needed.

## `[cluster]`

| Key | Default | Description |
|---|---|---|
| `enabled` | `false` | Enable cluster membership/locator/transfer coordination (requires `[storage] url`) |
| `node_id` | `node-1` | Unique node identifier |
| `address` | `127.0.0.1:5060` | Signaling address advertised in the `cluster_nodes` table |
| `role` | `active` | Free-form role label (`active` / `standby`) |
| `heartbeat_secs` | `5` | Node heartbeat interval |
| `node_timeout_secs` | `15` | Age after which a node row is considered inactive |
| `lease_ttl_secs` | `10` | CDR single-writer lease TTL (renewed at half TTL) |
| `cdr_single_writer` | `true` | Gate CDR writes to the holder of the `cdr-writer` lease |

With cluster enabled, `pbx-server` upserts its node row, sends heartbeats, tries
to acquire/renew the `cdr-writer` lease, and `StorageWriter` updates
`cluster_locations` for endpoint registrations and call dialogs. `Store` exposes
`save_registration`/`cluster_*` methods for nodes, locations, transfer requests
(`pending` → `accepted` → `completed`, moving the `call` locator on accept) and
leases (`acquire_cluster_lease`/`cluster_lease_holder`/`release_cluster_lease`).
When `cdr_single_writer` is active, only the lease holder writes `cdr` rows;
other nodes still persist CEL/registrations/dialogs. Nodes should be run
active/passive because live SIP dialogs and RTP media are not transferred
between nodes.

During a graceful drain the node row `role` is set to `draining` (kept on by
heartbeats) and the `cdr-writer` lease is released immediately at exit so the
replacement node does not have to wait for the lease TTL.

## `[upgrade]`

| Key | Default | Description |
|---|---|---|
| `drain_timeout_secs` | `60` | Maximum time to wait for active calls to finish during a drain |

A drain starts on `Ctrl+C`/`SIGTERM` or `POST /api/v1/admin/drain`
(`config:write`, see `docs/api.md`). While draining: new initial INVITEs and
control `originate` calls are rejected with `503` + `Retry-After`, `/ready`
returns `503 {"status":"draining"}`, REGISTER/OPTIONS and in-dialog requests
(BYE/ACK/re-INVITE/INFO/...) continue normally, and the process exits as soon
as no dialog legs remain or the timeout elapses. In cluster mode the node is
marked `draining` and the CDR lease is released on exit.

## `[license]`

| Key | Default | Description |
|---|---|---|
| `public_key` | none | Hex-encoded 32-byte Ed25519 vendor public key used to verify offline tokens |
| `token` | none | Inline signed token `RSK1.<payload>.<signature>` (takes precedence over `file`) |
| `file` | none | Path to a token file (written by `pbx-server license activate`) |
| `trial_days` | `30` | Trial duration counted from the first start when no license is installed (`0` disables trial) |
| `grace_days` | `7` | Extra days allowed after trial or license expiry (status `grace`, enforced calls still allowed) |
| `enforce` | `true` | Enforce expiry/invalid license and signed `limits.max_concurrent_calls` on new calls |
| `state_path` | `license-state.json` | File recording the first trial start time |

Evaluation statuses: `licensed` (valid signed claims), `trial` (no license, within
`trial_days` of the recorded start), `grace` (trial or license expiry within
`grace_days`), `expired` (past grace), `invalid` (malformed/bad signature/wrong
key/`not_before` in the future). With `enforce = true`, new initial INVITEs and
control originates are rejected `403` for `expired`/`invalid` and `503` +
`Retry-After: 1` when `limits.max_concurrent_calls` is reached; existing
dialogs, REGISTER/OPTIONS and in-dialog requests keep working. Installation,
signing and verification are offline (see `docs/operations.md`).

## `[ai]`

| Key | Default | Description |
|---|---|---|
| `enabled` | `false` | Build `AiBridge` and expose the `AI(...)` dialplan application |
| `stt_provider` | `local` | `local`/`whisper`/`vosk`, `google`, `aws`, `azure`, `deepgram`, `assemblyai`, `custom` |
| `stt_api_key` / `stt_endpoint` / `stt_model` | none | Provider credentials/endpoint/model |
| `tts_provider` | `local` | `local`, `piper`, `coqui`, `google`, `aws`, `azure`, `elevenlabs`, `custom` |
| `tts_api_key` / `tts_endpoint` / `tts_voice` | none | Provider credentials/endpoint/voice |
| `language` | `en-US` | STT/TTS language |
| `greeting` | none | Default greeting when `AI(...)` has no `say=` |
| `listen` | `true` | Tap caller RTP audio into STT when the dialplan allows it |
| `vad_enabled` | `true` | Forward only speech-like frames to STT |

Dialplan application: `AI(say=Hello, listen=on, language=en-US, voice=alloy)`.
The caller is answered locally, the greeting is synthesized and played through
the RTP relay, caller audio is decoded to 8 kHz PCM and streamed to STT, and
transcripts are published as `Event::AiTranscript` (`ai_transcript` webhooks +
`rusterisk_ai_transcripts_total`). `AI(Welcome)` treats `Welcome` as the
greeting; `listen=off` disables the audio tap. Providers are currently
deterministic stubs (mock transcript and synthetic tone) until real engines are
implemented.

Barge-in: caller speech (VAD) while TTS is playing emits `SessionEvent::TtsInterrupted`;
the handler stops TTS playback immediately and publishes `Event::AiInterrupted`
(`ai_interrupted` webhook + `rusterisk_ai_interruptions_total`).

Transfer: `AI(..., transfer=<registered AOR>, transfer_on=<keyword>)` starts a
server-side blind transfer when a final transcript contains the keyword (any
final transcript when `transfer_on` is omitted). The AI session ends, an INVITE
is sent to the registered target with a PCMU/PCMA offer on the relay's callee
side, and on 2xx the relay is bridged/transcoded between caller and target. The
target must be registered in the registrar (AOR).

Transcripts:
- Live: every `Event::AiTranscript` is persisted to the `transcripts` table
  (`source = "live"`, `session_id`, `text`, `is_final`, `confidence`) when
  `[storage] url` is configured, broadcast as a WebSocket `Transcript` event,
  and queryable via `GET /api/v1/transcripts`.
- Offline: `pbx-server transcribe --config config.toml --file <wav>
  [--call-id <ref>]` decodes the recording to 16 kHz PCM, runs STT
  `recognize_once`, persists a row with `source = "offline"` and `source_path`,
  and prints the transcript text to stdout. When `--call-id` is omitted the WAV
  file stem is used as call reference.

## `[security]`

| Key | Default | Description |
|---|---|---|
| `acl` | `[]` | Rules like `"allow 10.0.0.0/8"` / `"deny 203.0.113.0/24"`; deny wins |
| `rate_limit_burst` | none | Token bucket burst per source IP and per endpoint |
| `rate_limit_refill_per_second` | none | Token refill rate (required with burst) |
| `fail2ban_max_failures` | none | Auth failures before an in-process ban |
| `fail2ban_window_secs` | `300` | Failure counting window |
| `fail2ban_ban_secs` | `600` | Ban duration |
| `field_encryption_key` | none | AES-256-GCM key secret for sensitive persisted fields (`RUSTERISK_FIELD_ENCRYPTION_KEY` overrides) |

Security events are logged as `SECURITY ...` lines (target
`rusterisk::security`) for external fail2ban filters.

### Sensitive field encryption

When `field_encryption_key` (or `RUSTERISK_FIELD_ENCRYPTION_KEY`) is set, the
storage layer encrypts sensitive fields before writing and decrypts them on
read; existing plaintext rows remain readable (backward compatible):

- CDR: `from`, `to`, `from_name`, `to_name`, `recording_path`, and all
  `metadata` values.
- CEL: `channel`, `application_data`, and all `extra` values.
- Recordings: `path`.
- Transcripts: `text` and `source_path`.

Values are stored as `enc:v1:<base64(nonce||ciphertext+tag)>` using AES-256-GCM
with a SHA-256-derived key from the configured secret and the field name as
associated data. The same key is used by `pbx-server transcribe` for offline
transcripts. Backups contain ciphertext, so restore with the same key; changing
or losing the key makes encrypted rows unreadable.

## `[webrtc]` and `[turn]`

| Key | Default | Description |
|---|---|---|
| `webrtc.enabled` | `false` | Bind and start the str0m WebRTC SFU |
| `webrtc.bind_ip` | `0.0.0.0` | SFU UDP bind IP |
| `turn.enabled` | `false` | Start the minimal STUN/TURN relay |
| `turn.bind_ip` | `0.0.0.0` | TURN bind IP |
| `turn.port` | `3478` | TURN port |

## `[dialplan]`

| Key | Default | Description |
|---|---|---|
| `path` | none | `extensions.conf`-compatible dialplan file |
| `default_context` | `default` | Context used when the endpoint has none |
| `sound_dir` | none | Directory for `Playback`/`Background` WAV files |
| `recordings_dir` | none | Directory for `Record(...)` WAV files |
| `ivr_state_path` | none | JSON history for the visual IVR menu. Its parent directory must exist and be writable by the server. |

Supported applications: `Dial(SIP/...)`, `Answer`, `Playback`, `Background`,
`Record`, `Queue`, `Voicemail(mailbox)`, `Hangup(cause)`, `Goto`, `GotoIf`,
`ExecIf`, `Gosub`, `Return`, `Set`, `NoOp`, `Wait`. Patterns support `_X.`, `_NXXNXXXXXX`,
`_+1X.`, character sets and `.` wildcards.

To manage an IVR menu, set `ivr_state_path` and `sound_dir`, enable the web console, and configure console authentication. Use the IVR editor to map an exact context and numeric extension to a greeting and optional keypad prompts. Put the WAV files in `sound_dir` before simulating or publishing. Use filenames such as `welcome.wav` and `hours.wav` (no paths, spaces or uppercase `.WAV`; 2 MiB per file).

A published menu takes precedence over the file-based dialplan for its exact context and extension. Explicit routing webhook decisions still take precedence over the menu. Publishing or rolling back affects new calls only. The menu accepts SIP INFO DTMF; it does not accept RTP telephone-events or in-band tones, transfer calls, or open submenus. An unmapped key leaves playback unchanged.

The server retains the latest 32 publishes and restores. A rollback creates a new revision and reloads the referenced WAV files. History tracks the menu definition, not copies of WAV files. Back up the history file and WAV files together, and do not share the history file between server processes.

## `[voicemail]`

| Key | Default | Description |
|---|---|---|
| `enabled` | `false` | Build `VoicemailStore`, enable `Voicemail(mailbox)` dialplan routing, MWI SUBSCRIBE/NOTIFY and console API |
| `dir` | `voicemail` | Data directory for `voicemail.json`, greetings and message WAV files |
| `max_message_secs` | `180` | Maximum recorded message length |
| `smtp_host` | `127.0.0.1` | SMTP server for voicemail notification email |
| `smtp_port` | `25` | SMTP server port |
| `smtp_username` | none | Optional SMTP username (AUTH PLAIN when set) |
| `smtp_password` | none | Optional SMTP password |
| `smtp_from` | `voicemail@localhost` | Visible From address; also the default envelope sender |
| `email_subject` | built-in template | Optional subject template; placeholders `{mailbox}`, `{caller}`, `{received_at}`, `{duration_ms}`, `{transcript}`, `{message_id}` |
| `email_body` | built-in template | Optional body template with the same placeholders |
| `[voicemail.branding]` | none | Signed voicemail mail: `from_name`, `dkim_selector`, `dkim_key_path`, optional `reply_to` and `envelope_from` |
| `[[voicemail.mailbox]]` | — | Mailbox entries with `id`, `name`, optional `email`; synced into the store at startup (existing greetings are preserved) |

Mailbox ids are 1-64 characters of `[A-Za-z0-9._-]` without `..` because they
become directory names. `Voicemail(mailbox)` answers with a greeting WAV plus
beep, records caller audio, and saves on DTMF `1`/`#` via SIP INFO or hangup
(`2` re-records, `3`/`*` discards). Saved messages are transcribed with the
`[ai]` STT settings, persisted to `transcripts` when `[storage] url` is set,
emailed to the mailbox owner when `email` is present, and announced via RFC
3842 `message-summary` NOTIFY. SMTP is plain TCP with optional AUTH PLAIN; see
`docs/operations.md` for details and limitations.

With branding enabled, use a literal loopback `smtp_host` (`127.0.0.1` or `::1`) for a trusted relay and set `smtp_from` to an address in your sending domain. `envelope_from`, if set, must use the exact same domain as `smtp_from`. Rusterisk uses that domain as DKIM `d=` and signs the formatted message before SMTP delivery. Supply a 2048–4096-bit RSA private key in PKCS#1 PEM format (`BEGIN RSA PRIVATE KEY`) readable only by the service. Restart after changing the key or selector. See [mail DNS setup](operations.md#branded-voicemail-email-dkim-and-spf) for the public DNS records.

## `[router]`

| Key | Default | Description |
|---|---|---|
| `url` | none | HTTP routing webhook consulted before the dialplan |
| `timeout_ms` | `2000` | Webhook timeout |

Request: `POST {"call_id","from","to","context"}`. Response actions: `dial`,
`playback`, `hangup`, `dialplan`, `continue` (or HTTP 204). Errors fall back to
the dialplan.

## `[ws]`

| Key | Default | Description |
|---|---|---|
| `enabled` | `false` | Serve the embedded console and `/ws` control on `bind_addr` |
| `bind_addr` | `0.0.0.0:8081` | Console/WebSocket listener |
| `jwt_secret` | none | Required with console authentication. Use at least 32 random bytes with OIDC or SAML |
| `jwt_expiry_secs` | `3600` | JWT lifetime |
| `audit_log_path` | none | Append-only JSON Lines file for console audit events |
| `[[ws.user]]` | — | `username`, `password`, `name`, `role` (`admin`, `supervisor`, `agent`, `viewer`) |
| `[ws.ldap]` | none | Direct LDAP authentication. Set `url` to `ldaps://host[:port]` |
| `[[ws.ldap.user]]` | — | Explicit `username`, `bind_dn`, `role`, and optional `name` |
| `[ws.mfa]` | none | Optional TOTP. Set `state_path` to a private, persistent SQLite file |
| `[[ws.mfa.user]]` | — | Existing local or LDAP `username`, and `secret_env` naming its Base32 seed environment variable |
| `[ws.oidc]` | none | Direct OIDC: `issuer`, `client_id`, `client_secret_env`, `redirect_uri`, optional `required_acr` |
| `[[ws.oidc.user]]` | — | Exact provider `subject`, display `name`, and console `role` |
| `[ws.saml]` | none | Direct SAML: `entity_id`, HTTPS `acs_url`, `idp_metadata_path`, `replay_path`, optional `required_authn_context` |
| `[[ws.saml.user]]` | — | Exact persistent `name_id`, display `name`, and console `role` |

The audit log records login outcomes, access denials for known console routes, and the HTTP status of requests to known REST routes that use `POST`, `PUT`, `PATCH`, or `DELETE`. Records include a UTC timestamp, action, HTTP method, route category, status, and the authenticated subject when known. Failed login attempts do not record the submitted username. Headers, query strings, and request bodies are not recorded. WebSocket commands are not covered.

Use a log path in a private directory, one file per server process. The server refuses to start the enabled console if it cannot open the configured file. Once running, it warns on write errors without changing API outcomes. Monitor disk usage and rotate the file with the service stopped; the server does not rotate files itself. The file is not tamper-evident and records are not individually synced to disk.

The console/API runs without authentication only when local accounts, LDAP, OIDC, and SAML are all unconfigured.

For LDAP, add an entry for each account you want to grant console access. The `username` is the exact console login, `bind_dn` is the account DN (or UPN for Active Directory), and `role` is one of `admin`, `supervisor`, `agent`, or `viewer`. Console usernames must not be duplicated between LDAP and local accounts. Rusterisk verifies the password with a direct bind to the configured server; it does not search the directory, follow referrals, or derive permissions from groups. If the bind fails, Rusterisk does not try a local password for that account. The existing console JWT lifetime applies after a successful bind.

Install the issuing CA in the server's OS trust store and use the LDAP server's certificate hostname. There is no plaintext LDAP or TLS verification override. Serve the console over HTTPS using a trusted TLS terminator; LDAPS protects the connection from Rusterisk to LDAP, not the connection from the browser to Rusterisk.

For each MFA account, provision a different random Base32 seed of at least 20 decoded bytes through the service environment. Enroll the same seed in an authenticator using TOTP with SHA-1, six digits, and a 30-second period. Use a synchronized server clock: Rusterisk accepts only the current time step. The console accepts a code with the password and does not offer email codes, self-enrollment, or recovery codes.

Five well-formed code attempts are allowed per account per minute after password verification. The SQLite file stores only counters and the last accepted step, not seeds or codes. Keep it across restarts; do not delete or share it across cluster nodes. Replay protection is local to each database, so alternate console nodes with separate databases are not supported for strict replay prevention. API keys and sessions already issued are not retroactively subject to MFA. Rotate the console JWT signing secret if enabling MFA must invalidate previously issued tokens.

For OIDC, register a confidential web client with your provider. Use Authorization Code with S256 PKCE, client-secret HTTP Basic authentication, RS256 ID tokens, and query-mode callbacks. Register the exact HTTPS callback `https://<console-host>/api/v1/auth/oidc/callback`. Configure the HTTPS issuer URL, not the discovery document URL, and put the client secret in the service environment. The console fetches discovery and signing keys at startup; restart after provider signing-key rotation. The reverse proxy should not log callback query strings.

Map each allowed account by its exact immutable `sub` claim; email and provider groups do not grant access. OIDC accounts use an `oidc:` subject prefix and do not use the local TOTP configuration. To require provider MFA, set `required_acr` to an exact assurance value that the provider documents and enforces for MFA. Rusterisk requests and checks that value; without it, Rusterisk does not require MFA for OIDC. The browser must reach the same console instance throughout the handshake and one-time session exchange. Console sign-out does not sign out the identity provider.

For direct SAML, obtain a single-IdP metadata XML file from a trusted administrator and place it in `idp_metadata_path`. Register the SP `entity_id` and exact HTTPS ACS URL (path `/api/v1/auth/saml/acs`) at your IdP, or import the SP descriptor served at `/api/v1/auth/saml/metadata`. Configure the IdP to accept an unsigned HTTP-Redirect AuthnRequest that originates in the console, and return a signed Response containing a signed, unencrypted bearer Assertion over HTTP-POST. SAML verifies those signatures against the configured IdP signing certificates and checks issuer, destination, audience, timestamps, and request correlation. Unsolicited IdP-initiated sign-in and SAML Single Logout are not supported.

Configure a persistent NameID and map it explicitly in `[[ws.saml.user]]`; provider attributes do not grant roles. Accounts use the reserved `saml:` subject prefix. Optional `required_authn_context` is an exact class value the provider must enforce (for example, an IdP-specific MFA policy); local TOTP does not apply to SAML accounts. Use a private directory for the persistent SQLite `replay_path`. The console instance that starts the SAML request must also receive the callback and session exchange. Reload the server after updating IdP metadata or rotating signing certificates, and do not log SAML form bodies at the reverse proxy.

## `[[sip_lab_tenant]]` (experimental, loopback only)

Use distinct UDP listeners to exercise same-extension tenant routing in one PBX process. Each `id` must already exist in the authenticated `[tenancy]` console. Bind addresses must be loopback with distinct, explicit ports. Each account has a numeric extension and its own password from an environment variable. Set a different password of at least 16 non-whitespace characters for every lab account. SIP Digest uses SHA-256 and a separate realm per tenant.

```toml
[[sip_lab_tenant]]
id = "lab-a"
bind = "127.0.0.1:5160"

[[sip_lab_tenant.account]]
extension = "1001"
password_env = "LAB_A_1001_PASSWORD"

[[sip_lab_tenant]]
id = "lab-b"
bind = "127.0.0.1:5260"

[[sip_lab_tenant.account]]
extension = "1001"
password_env = "LAB_B_1001_PASSWORD"
```

For optional tenant-wide INVITE limits, add `limits = { max_cps = 5, max_concurrent = 10 }` directly under the UDP tenant's `[[sip_lab_tenant]]` entry, before its account tables. Either limit may be omitted. `max_cps` limits authenticated initial INVITEs in a rolling one-second window (1–10000), even if no destination matches; `max_concurrent` counts live calls, including unanswered ones. A concurrent-limit rejection does not consume an entry in the CPS window. A billing resume or carrier retry is not a new tenant call. Both limits return `503` with `Retry-After: 1` and do not block registration or requests inside an existing dialog. These limits are per listener, reset on restart, and do not replace the shared license limit or affect global trunks.

For audio, add a `media = { sip_peer = "127.0.0.1:15160", rtp_peer = "127.0.0.1:16160" }` entry under each participating account. Use distinct, fixed UDP endpoints per account, with the same loopback IP for its SIP and RTP. The lab accepts only initial, single-stream `RTP/AVP` PCMU (`0`) offers and successful answers with `a=rtcp-mux` at the registered address. ICE, NAT latching, early media and in-dialog renegotiation are not supported.

The listener selects the tenant before SIP parsing. Transactions and active dialogs stay separate from the global registry and call control. The tenant database journals UDP contacts and call events; run only one SIP writer against a database. A restart restores unexpired UDP contacts for the same tenant and listener when the accounts and fixed-peer rules still allow them. TLS clients must reconnect and register again. Journaled calls left open are closed at recovery with `interrupted: true`, not resumed. `GET /api/v1/tenants/{id}/cdrs` returns up to 100 closed records and requires `cdrs:read` plus tenant membership or platform access. The journal is asynchronous: events that have not reached storage at the time of a crash cannot be recovered.

For tenant voicemail, set `voicemail_dir` and `voicemail_extensions = ["700"]` in the tenant section. Use directories that do not overlap each other or global voicemail. Voicemail extensions must not also be SIP accounts. Callers need a configured media peer; they can leave a recording and hang up. Tenant members with `voicemail:read` can use `GET /api/v1/tenants/{id}/voicemail/{mailbox}/messages` and `GET /api/v1/tenants/{id}/voicemail/{mailbox}/messages/{message}/recording`. These are read-only views; tenant mail delivery, transcription, and MWI are not enabled.

An enforced license concurrency limit is shared across the tenant listeners and the default SIP handler in the same process. Calls with the same SIP Call-ID in different tenants count separately. This is not a cross-node quota. Do not expose the loopback listeners or use them for production traffic. External trunks are not enabled.

A tenant can instead opt into the **private TLS signaling pilot** by adding `tls = { cert = "server.pem", key = "server-key.pem", peers = ["192.168.50.20"] }` to its `[[sip_lab_tenant]]` block and binding to a private IP and explicit TCP port. The bind IP and each peer must be loopback, RFC 1918, or IPv6 ULA. Use a certificate the SIP client trusts and permit only authorized endpoints at the network boundary. The listener rejects other IPs before the handshake, allows up to 32 simultaneous connections (including handshakes), and caps each SIP frame at 64 KiB. It still requires SIP Digest for registration and initial calls. It sends only over the original TLS connection and never falls back to UDP. With no `media` entries, the pilot accepts bodyless signaling only. To require encrypted audio, configure `media` on every account in the tenant. Both addresses must be in the TLS IP allowlist. `sip_peer` is the actual client TCP source IP and port, not the server address; use clients that can bind a fixed source port. The initial offer and successful answer must use one PCMU `RTP/SAVP` stream with `a=rtcp-mux` and one canonical `AES_CM_128_HMAC_SHA1_80` SDES attribute (no extra parameters). Plain RTP offers and answers are rejected; the relay uses separate send and receive keys. NAT, TLS voicemail, early media, and renegotiation are unsupported. This remains a private-network pilot.

For outbound routing in the UDP lab, save the tenant's rate decks and named profile through the [console API](api.md#tenant-routing-profiles), then add this table under that tenant's `[[sip_lab_tenant]]` block:

```toml
[sip_lab_tenant.routing]
profile = "wholesale"
targets = { carrier-a = "127.0.0.1:15610", carrier-b = "127.0.0.1:15620" }
```

Map every carrier in the profile to exactly one distinct loopback IP and explicit UDP port of the same address family as the tenant listener. Targets must not overlap the default SIP listener, another lab listener, or another configured lab peer. The server takes a snapshot of the saved profile and rate decks at startup; restart to pick up edits. Registered local destinations take precedence. For an unmatched bodyless INVITE, the lab tries the cheapest active rate first and applies that carrier's number rewrite and allowed header edits. An explicit SIP `5xx` or an outbound INVITE that reaches its 32-second deadline without a final response can advance to the next carrier. If the last eligible attempt times out, the lab returns `504`. Late responses to an expired attempt are dropped, not forwarded to the caller. The lab does not tear down a late answered leg on the carrier side. There is no global trunk fallback or support for SDP/media, TLS carrier routing, or external trunks on this path.

For optional per-carrier limits, add a table under the same routing configuration:

```toml
[sip_lab_tenant.routing.carrier_limits]
carrier-a = { max_cps = 5, max_concurrent = 2 }
carrier-b = { max_concurrent = 1 }
```

Each key must name a carrier in this tenant's target map. The limits count outbound attempts, not inbound INVITEs or UDP retransmissions. A new attempt on failover counts against the next carrier's CPS and occupies its slot while it is ringing or connected. A final failure, timeout, CANCEL, BYE, or billing cutoff releases the slot without refunding the CPS attempt. Carriers at their limits are skipped in the existing LCR order; when all are blocked on initial selection, the listener returns `503`. State is local to the listener and resets on restart. Global trunk limits are unchanged.

To enable the optional circuit breaker, add a table under the same routing configuration:

```toml
[sip_lab_tenant.routing.breaker]
sample_window = 20
min_samples = 10
cooldown_secs = 30
max_failure_percent = 30
# min_asr_percent = 50
# min_acd_secs = 10
```

Set at least one threshold. `sample_window` is the maximum number of recent observations per carrier per metric (1–1024); `min_samples` must be between 1 and that limit. The breaker opens when the percentage of attempts ending in `5xx` or a local INVITE timeout exceeds `max_failure_percent` (0–99), when ASR falls below `min_asr_percent` (1–100), or when average duration of ended answered calls falls below `min_acd_secs` (1–86400). ASR uses answered attempts over attempts completed by a final response (including busy) or a local timeout. Unfinished or cancelled attempts do not enter that denominator. Start with `max_failure_percent` alone if call mix makes ASR or duration unreliable as health signals.

The lab skips open carriers on the first attempt and on retry. After `cooldown_secs` (1–3600), the next eligible call can probe the carrier. A final response other than `5xx` closes the breaker. A `5xx`, INVITE timeout, or cancellation during a probe restarts the cooldown. If all matching carriers are blocked, the lab returns `503`. Breaker state is local to the tenant listener and resets on restart.

For prepaid test credit on the ranked UDP listener, add a separate retail deck under the same routing configuration:

```toml
[sip_lab_tenant.routing.prepaid]
currency = "USD"
credit_reference = "74c69348-41af-4215-ba60-fc95f5afc0f9"
credit_micros = 60000
rates = [{ prefix = "1", currency = "USD", micros_per_minute = 60000, effective_from = "1970-01-01T00:00:00Z" }]
```

Use a fresh UUID for each lab top-up. A restart with the same UUID and amount does not add credit again. The account and its retail rates use one currency; use positive rates and integer micro-units. Changing the retail deck does not change charges for an already reserved call. Credit and pricing come from the trusted local configuration, not SIP headers. No payment provider or real-money top-up is configured.

The listener reserves credit before sending the first carrier INVITE and reuses that reservation during failover. It charges answered time only. An unanswered call releases its reservation; an answered call receives BYE on both legs when its authorized duration runs out. New outbound calls without enough credit return `402`; registered local calls are unaffected. After a restart, the listener charges only the last saved usage checkpoint of an interrupted call. The reservation reference is the tenant CDR ID. Timing and recovery are for the loopback signaling lab, not production billing or media.

For postpaid instead of prepaid, configure a tax-inclusive credit limit in the billing minor unit:

```toml
[sip_lab_tenant.routing.postpaid]
currency = "USD"
minor_digits = 2
limit_minor = 10000
tax_basis_points = 0
rates = [{ prefix = "1", currency = "USD", micros_per_minute = 60000, effective_from = "1970-01-01T00:00:00Z" }]
```

With `minor_digits = 2`, `limit_minor = 10000` is USD 100.00. The tax rate is exclusive and explicit, in basis points (`0` is 0%; `1000` is 10%). Choose only one billing mode per tenant listener. Postpaid reserves against the gross credit limit before carrier egress, pins the matched retail rate for the call, and uses the same SIP cutoff and `402` behavior as prepaid. Settled usage is linked to the closed tenant CDR; interrupted calls use the last durable usage checkpoint. The account currency and tax policy cannot be changed through this lab configuration once provisioned. Monthly invoice issuance and full settlement are internal APIs, not public HTTP or payment integrations. These are test invoices, not production tax documents.

For reconciliation, the internal `Tenancy::wholesale_margin_report` reads closed billed CDRs for one tenant and a UTC end-time range. It calculates wholesale cost from the answering carrier's pinned rate and the duration used at settlement. Retail amounts exclude invoice tax. The report marks checkpoint-based durations and leaves missing or mismatched cost data out of reconciled totals. It rejects a range with more calls than the requested limit (up to 1,000), so a partial result cannot look like a complete total. No HTTP report endpoint is exposed.

To check a built binary without changing your active configuration, run `python scripts/smoke-tenant-lab.py target/debug/pbx-server.exe` (use `target/debug/pbx-server` on Linux). The smoke test uses a disposable database and loopback ports. It checks tenant-scoped CDR recovery, restored UDP registrations, cross-tenant read denial, carrier routing from saved rate decks, reuse of carrier slots after CANCEL, prepaid and postpaid cutoff, and recovery from saved usage checkpoints.

To run the full Wholesale L3 lab gate, use `cargo test --offline -p pbx-server --test wholesale_lab -- --ignored --nocapture`. On Windows with MSVC, run it from a VS 2022 Build Tools developer shell with `CC=cl.exe` and `CXX=cl.exe`. The test needs Python 3 (`python` on Windows, `python3` elsewhere; set `PYTHON` to override) and local UDP/HTTP sockets. The Windows MSVC run passed with two lab tenants and two simulated carriers: it verified least-cost routing and `503` failover, prepaid cutoff, and reconciliation of postpaid invoice items, subtotal, tax, and total in USD cents against CDRs from the Cargo-built server. It does not validate production trunks or payments.

## `[provisioning]`

The optional endpoint inventory serves one SIP line per phone. Configure `sip_host` (hostname or IPv4), `sip_port` (default `5060`), and `transport` (`udp`, `tcp`, or `tls`; default `udp`). These are the SIP settings delivered to the phone, not the HTTPS provisioning listener. Match the target endpoint and the PBX transport listener. Use SIP TLS when the device and deployment support it.

Add `[[provisioning.device]]` with `mac`, `vendor`, `endpoint`, `token_env`, and optional `label`. Each device must point to a different non-trunk SIP endpoint with one AOR and one auth entry. Rusterisk does not provision trunk credentials. Set the named service environment variable to a different random token for each phone, at least 32 URL-safe characters. Restart after changing inventory, tokens, or SIP credentials.

Use `[ws] enabled = true` with `bind_addr = "127.0.0.1:8081"` (or an IPv6 loopback address), and expose `/provision/` through an HTTPS reverse proxy. The server refuses a non-loopback console bind with provisioning enabled. The proxy must forward `Authorization` but must not log it or cache profiles. The phone uses HTTP Basic with the twelve hexadecimal MAC digits as the username and its provisioning token as the password. Keep SIP passwords and provisioning tokens separate. Do not expose the backend over plain HTTP to phones.

| Vendor mode | Filename under `/provision/` | Notes |
|---|---|---|
| `yealink` | `<mac>.cfg` | SIP T-series-style text profile |
| `fanvil` | `<mac>.cfg` | X-series-style XML profile |
| `grandstream` | `cfg<mac>.xml` | Grandstream XML with account 1 P-values |
| `cisco_mpp` | `<mac>.xml` | Cisco MPP `flat-profile`; set the Profile Rule to the exact URL |

Use the exact file URL when the phone supports it, or the base `/provision/` URL when the phone automatically appends the matching filename. Use firmware that supports HTTPS, Basic credentials, and the selected profile format. The inventory API lists assignments, not credentials. This does not perform DHCP discovery, install firmware, reset phones, or support Cisco Enterprise/CUCM firmware.

## `[webhook]` and `[[webhook.endpoint]]`

| Key | Default | Description |
|---|---|---|
| `retry_attempts` | `3` | Retries after the first failed delivery |
| `timeout_secs` | `5` | Per-request timeout |
| `retry_backoff_ms` | `250` | Base exponential backoff |
| `cdr_batch_size` | `10` | CDRs buffered before a `cdr_batch` event |
| `cdr_batch_interval_secs` | `5` | Periodic CDR batch flush |

Endpoint fields: `id`, `url`, `events` (empty or `"*"` = all), `secret`
(optional HMAC key), `enabled`.

## `[storage]`

| Key | Default | Description |
|---|---|---|
| `url` | none | `sqlite://...` / `:memory:` / `*.db` or `postgres://...` |

Startup runs idempotent migrations for `endpoints`, `cdr`, `cel`, `recordings`,
`transcripts`, `registrations`, `dialogs`, `cluster_nodes`, `cluster_locations`,
`cluster_transfers` and `cluster_leases`.
Stored endpoints are loaded into `EndpointStore` (overriding config IDs and
registering their AORs). CDR/CEL/recording/transcript rows are written from the
core event bus.

Registrar contacts are persisted in `registrations` on `EndpointRegistered` and
removed on `EndpointContactRemoved` / `EndpointUnregistered`; at startup
unexpired contacts are restored into `Registry` and expired rows are pruned
(a 30-second sweep task also evicts expired contacts at runtime). Active SIP
dialog legs are persisted in `dialogs` (`DialogUpdated` / `DialogRemoved` events)
and restored into `SipHandler` at startup, allowing in-dialog BYE after restart
to be answered/forwarded and cleaned from storage. RTP relays, SDP negotiation
state, queue/AI/transfer state are not restored.

## Accounts and trunks

```toml
[[auth]]
id = "auth-alice"
username = "alice"
password = "alice-secret"
realm = "*"          # default "*"
scheme = "md5"       # md5 | sha-256 | sha-512-256

[[endpoint]]
id = "ep-alice"
aors = ["alice"]
auths = ["auth-alice"]
transport = "udp"    # optional: udp | tcp | tls | ws
context = "internal"
caller_id = "<sip:alice@pbx.example>"
codecs = ["ulaw", "opus"]

[[aor]]
id = "alice"
endpoint = "ep-alice"
max_contacts = 5
remove_existing = false
qualify_frequency = 30

[[identify]]
id = "id-carrier"
endpoint = "ep-carrier"
ip = "203.0.113.0/24"
port = 5060
transport = "udp"

[[trunk]]
id = "carrier"
endpoint = "ep-carrier"
direction = "both"   # inbound | outbound | both
targets = ["203.0.113.10:5060", "203.0.113.11:5060"]
prefixes = ["1", "+62"]
caller_id = "<sip:+15550000000@pbx.example>"
max_cps = 5
max_concurrent = 20
```

## ACD queues and agents

```toml
[[queue]]
name = "support"
strategy = "round_robin"  # round_robin | least_recent | skill_based | priority | ring_all
max_size = 50
timeout_secs = 300
music_on_hold = "default"
recording_enabled = false
priority = 0

[[agent]]
name = "Alice"
extension = "1001"        # registered AOR
queues = ["support"]
skills = ["support"]
max_concurrent_calls = 1
wrap_up_time_secs = 30
```

Dialplan `Queue(support)` selects the next available agent round-robin (sorted
by extension), rings the agent's AOR, and bridges media on answer.
