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
| `smtp_from` | `voicemail@localhost` | Envelope/header sender address |
| `email_subject` | built-in template | Optional subject template; placeholders `{mailbox}`, `{caller}`, `{received_at}`, `{duration_ms}`, `{transcript}`, `{message_id}` |
| `email_body` | built-in template | Optional body template with the same placeholders |
| `[[voicemail.mailbox]]` | — | Mailbox entries with `id`, `name`, optional `email`; synced into the store at startup (existing greetings are preserved) |

Mailbox ids are 1-64 characters of `[A-Za-z0-9._-]` without `..` because they
become directory names. `Voicemail(mailbox)` answers with a greeting WAV plus
beep, records caller audio, and saves on DTMF `1`/`#` via SIP INFO or hangup
(`2` re-records, `3`/`*` discards). Saved messages are transcribed with the
`[ai]` STT settings, persisted to `transcripts` when `[storage] url` is set,
emailed to the mailbox owner when `email` is present, and announced via RFC
3842 `message-summary` NOTIFY. SMTP is plain TCP with optional AUTH PLAIN; see
`docs/operations.md` for details and limitations.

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
| `jwt_secret` | none | Required when `[[ws.user]]` entries exist |
| `jwt_expiry_secs` | `3600` | JWT lifetime |
| `audit_log_path` | none | Append-only JSON Lines file for console audit events |
| `[[ws.user]]` | — | `username`, `password`, `name`, `role` (`admin`, `supervisor`, `agent`, `viewer`) |

The audit log records login outcomes, access denials for known console routes, and the HTTP status of requests to known REST routes that use `POST`, `PUT`, `PATCH`, or `DELETE`. Records include a UTC timestamp, action, HTTP method, route category, status, and the authenticated subject when known. Failed login attempts do not record the submitted username. Headers, query strings, and request bodies are not recorded. WebSocket commands are not covered.

Use a log path in a private directory, one file per server process. The server refuses to start the enabled console if it cannot open the configured file. Once running, it warns on write errors without changing API outcomes. Monitor disk usage and rotate the file with the service stopped; the server does not rotate files itself. The file is not tamper-evident and records are not individually synced to disk.

With no `[[ws.user]]` entries the console/API runs without authentication.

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
