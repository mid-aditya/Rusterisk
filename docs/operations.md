# Operations — backup, restore, upgrade and troubleshooting

## Backup

Stop the server (or at least avoid writes) before taking a backup. The built-in
backup command supports SQLite storage and copies recordings plus the config
file:

```powershell
.\pbx-server.exe backup --config config.toml --out backups\2026-12-24
```

Docker:

```powershell
docker run --rm `
  -v ${PWD}\deploy\config.toml:/etc/rusterisk/config.toml:ro `
  -v rusterisk-data:/var/lib/rusterisk `
  rusterisk:local backup --out /var/lib/rusterisk/backups/2026-12-24
```

The output directory must be empty or not exist. In-memory SQLite storage
(`sqlite::memory:`) and PostgreSQL URLs are rejected with a clear message.
It contains:

- `manifest.json` — version, timestamp, storage kind, file list and sizes
- `storage.db` — consistent SQLite snapshot (`VACUUM INTO`)
- `recordings/` — copy of `[dialplan] recordings_dir` when configured
- `config.toml` — copy of the config file passed to `--config`

The backup contains secrets (config passwords, SIP credentials, JWT secret).
Store it with restricted permissions. When `[security] field_encryption_key`
(or `RUSTERISK_FIELD_ENCRYPTION_KEY`) is configured, sensitive CDR/CEL/recording/
transcript fields in `storage.db` are ciphertext; restoring requires the same
key (changing the key makes encrypted rows unreadable).

### PostgreSQL

`pbx-server backup` rejects PostgreSQL URLs. Use `pg_dump` and archive the
recordings directory separately:

```powershell
pg_dump --format=custom --file=backups\rusterisk.dump "postgres://rusterisk:secret@localhost/rusterisk"
Compress-Archive -Path recordings -DestinationPath backups\recordings.zip
```

## Restore

Stop the server first, then restore into the configured storage/recordings
locations:

```powershell
.\pbx-server.exe restore --config config.toml --from backups\2026-12-24
```

Docker:

```powershell
docker run --rm `
  -v ${PWD}\deploy\config.toml:/etc/rusterisk/config.toml:ro `
  -v rusterisk-data:/var/lib/rusterisk `
  rusterisk:local restore --from /var/lib/rusterisk/backups/2026-12-24
```

Restore copies `storage.db` over the SQLite file derived from `[storage] url`
and copies `recordings/` into `[dialplan] recordings_dir`. It does not overwrite
`config.toml`; compare the backed-up copy manually if needed.

PostgreSQL restore:

```powershell
pg_restore --clean --if-exists --dbname "postgres://rusterisk:secret@localhost/rusterisk" backups\rusterisk.dump
Expand-Archive -Path backups\recordings.zip -DestinationPath . -Force
```

Verify after restore: start the server, check `/health` and `/ready`, confirm
registered endpoints and recent CDRs in the database, and place a test call.

## Multi-node coordination

Enable `[cluster]` with a shared `[storage] url` (SQLite file or PostgreSQL).
Each node upserts `cluster_nodes` (node_id, address, role, last_seen) every
`heartbeat_secs`; `node_timeout_secs` defines when a heartbeat is stale. Endpoint
and call locator rows live in `cluster_locations` (updated by `StorageWriter`
from registration/dialog events for the node's `node_id`). Call handoff uses
`cluster_transfers` (`pending` → `accepted` → `completed`; accepting moves the
`call` locator to the target node). A shared `cdr-writer` lease in
`cluster_leases` elects one CDR single-writer: with `cdr_single_writer = true`,
nodes without the lease still write CEL/registrations/dialogs but skip CDR rows.

This is coordination metadata, not a full SIP cluster: live dialogs/RTP media,
cross-node INVITE routing and call handoff execution are not migrated; run
nodes active/passive and expect a short CDR gap during lease failover.

## Restart recovery

When `[storage] url` is configured, `pbx-server` persists registrar contacts
(`registrations`) and SIP dialog leg snapshots (`dialogs`). On startup:

- unexpired contacts are restored into the registrar (expired rows are pruned;
  a 30 s sweep task also evicts expired contacts at runtime);
- active dialog legs are restored into `SipHandler`, so an in-dialog BYE after
  restart is answered with 200 OK and forwarded to the peer, and persisted rows
  are removed.

Limitations: RTP relays/media, SDP/re-INVITE details, queue/AI/transfer state and
in-flight call media are not restored; a restarted call cannot resume audio and
stale dialogs remain if the remote party never sends BYE. PostgreSQL storage
shares the same SQL path but is untested live here.

## Packet capture (SIP + RTP)

Enable per-call pcap capture in `config.toml`:

```toml
[capture]
enabled = true
dir = "captures"
include_sip = true
include_rtp = true
```

Each `Call-ID` produces one `<sanitized-call-id>-<hash>.pcap` in `dir`
(`LINKTYPE_RAW`, IPv4/IPv6 + UDP synthetic headers). SIP inbound/outbound
messages are recorded in the server loop, RTP/RTCP ingress packets at the relay
sockets are recorded when a relay is bound for that `Call-ID`. Files are
flushed per packet and closed on `CallState::Terminated`. Open with Wireshark or
`tshark -r captures/<file>.pcap`. SIP over TCP/TLS/WS is still recorded with
synthetic UDP framing; capture files are not part of `pbx-server backup`.

## Offline transcription

Transcribe a recorded WAV after the call:

```powershell
.\pbx-server.exe transcribe --config config.toml --file recordings\call.wav --call-id call-123
```

The text is printed to stdout; when `[storage] url` is configured a
`transcripts` row is stored with `source = "offline"`, `source_path` and
`is_final = true`. Query stored live and offline rows with
`GET /api/v1/transcripts?call_id=call-123` (permission `transcripts:read`).
With the current stub STT provider the returned text is `Mock transcript`; the
audio pipeline (WAV decode → mono 8 kHz → resample 16 kHz → `recognize_once`)
is real and ready for a real provider.

## Upgrade

### Zero-downtime rolling upgrade (cluster with shared storage)

Requires `[cluster] enabled = true` and a shared `[storage] url` (SQLite file
on shared storage or PostgreSQL) plus a front router/DNS/SIP proxy that sends
new calls to the current active node.

1. Take a backup (above).
2. Start the replacement node (`node-b`) with the new binary and a different
   `[cluster] node_id`, `[cluster] address` and SIP/console bind addresses;
   it restores registrations/dialogs from storage (R-802). It takes the
   `cdr-writer` lease as soon as the old node releases it.
3. Point new traffic (router/DNS/proxy) at `node-b`.
4. Drain `node-a`:
   - `POST /api/v1/admin/drain` with an admin token / API key (`config:write`), or
   - `Ctrl+C` / `SIGTERM` on the old process.
5. `node-a` then: returns `503 {"status":"draining"}` from `/ready`, rejects
   new initial INVITEs and control originates with `503` + `Retry-After`,
   marks `cluster_nodes.role = "draining"`, keeps REGISTER/OPTIONS and all
   in-dialog requests working until its active dialogs finish (bounded by
   `[upgrade] drain_timeout_secs`), then exits and releases the `cdr-writer`
   lease immediately.
6. Stop `node-a` (it exits by itself after drain), verify `/health`, `/ready`,
   `/metrics`, console login, and one test call on `node-b`.

### Graceful single-node upgrade

1. Take a backup (above).
2. Trigger drain: `POST /api/v1/admin/drain` or `Ctrl+C` (`SIGTERM` on Linux;
   containers receive `SIGINT` via `STOPSIGNAL SIGINT`).
3. The server rejects new calls with `503` while existing calls finish, then
   exits (`[upgrade] drain_timeout_secs`, default 60 s).
4. Replace the binary or pull the new image (`ghcr.io/<repo>:<tag>`).
5. Start the server; migrations run automatically at startup and persisted
   registrations/dialogs are restored.
6. Verify `/health`, `/ready`, `/metrics`, console login, and one test call.

Limitations: a single node cannot accept new calls while the old process still
owns the SIP port, so single-node upgrades have a short handover window (no
dropped in-progress calls, but no new calls during handover). Live RTP media,
SDP state and queue/AI/transfer sessions are not migrated between nodes; calls
that outlive the drain timeout exit with their dialogs persisted so the next
process can still answer in-dialog BYE. The HTTP drain endpoint requires
`[ws] enabled`; `Ctrl+C`/`SIGTERM` drains work without it. Cluster node
marking, `/ready` reporting and immediate CDR lease release apply when
`[cluster] enabled` and `[ws] enabled` respectively.

## Licensing (offline signed tokens)

Licenses are Ed25519-signed JSON claims verified locally with the vendor public
key in `[license] public_key`; no network call is ever made. Token format:
`RSK1.<base64url(payload)>.<base64url(signature)>` where the signature covers
`RSK1.<base64url(payload)>`. Claims carry `license_id`, `customer`, `edition`,
`issued_at`, optional `not_before`/`expires_at` (omit `expires_at` for
perpetual), `features` and `limits` (`max_concurrent_calls`, `max_endpoints`,
`max_tenants`).

### Vendor workflow (keep the private key offline)

```powershell
# 1. Generate an Ed25519 vendor keypair (private_key = 32-byte seed hex)
.\pbx-server.exe license keygen --out vendor-key.json

# 2. Sign a license (or set $env:RUSTERISK_LICENSE_PRIVATE_KEY instead of --key)
.\pbx-server.exe license sign --key <private_key_hex> --customer "Acme Corp" `
  --edition pro --days 365 --features ai,call_recording --max-calls 100 `
  --out acme.license
```

### Customer workflow

```powershell
# config.toml: [license] public_key = "<public_key_hex>", file = "license.token"

# Verify a token before installing (offline; reads public_key from config or --public-key)
.\pbx-server.exe license verify --config config.toml --file acme.license

# Install the token at [license] file (or --out) after signature verification
.\pbx-server.exe license activate --config config.toml --file acme.license

# Show the current evaluation without starting the server (read-only)
.\pbx-server.exe license status --config config.toml
```

The console exposes the same evaluation at `GET /api/v1/license`
(permission `config:read`).

### Trial, grace and enforcement

- Without a token, the first server start records the trial start in
  `[license] state_path` (default `license-state.json`). State is `trial` for
  `trial_days` (default 30; `0` disables trial), then `grace` for `grace_days`
  (default 7), then `expired`.
- With a valid token, `licensed` until `expires_at` (or forever when omitted /
  perpetual), then `grace` for `grace_days`, then `expired`. A bad signature,
  wrong `public_key`, malformed token or `not_before` in the future reports
  `invalid`.
- With `enforce = true`, new initial INVITEs and control `originate` calls are
  rejected `403` for `expired`/`invalid` and `503` + `Retry-After: 1` when
  `limits.max_concurrent_calls` is reached. Existing dialogs, REGISTER/OPTIONS
  and in-dialog requests keep working, and the server keeps running so an
  operator can activate a new token.
- Startup logs the evaluation (status, edition, customer, license ID, days
  remaining, token source) and warns on grace/expired/invalid status.

Limitations: enforcement covers only new call admission and the concurrent-call
limit; `features`/`max_endpoints`/`max_tenants` are reported but not enforced
(they are for upcoming Commerce/Wholesale tasks), token revocation/online
activation and license rotation tooling are not implemented, the private key
must be managed by the vendor, and trial state is a plain file so a determined
operator can reset it locally.

## L2 acceptance checklist

Use a disposable PBX instance and a test extension. Do not change production DHCP or reset a deployed phone for this check.

1. **Trial to licensed.** Leave `[license] token` and `file` unset for the trial. Start the PBX, check `status = trial` through `GET /api/v1/license` as a console administrator, and restart to confirm the trial expiry does not move. A configured but missing token file prevents startup. Install a signed token with `pbx-server license activate --config config.toml --file incoming.license --out license.token`, then set `[license] file = "license.token"` and restart. Expect `status = licensed` and the expected license ID.
2. **IVR editor.** Configure `[dialplan] ivr_state_path` and `sound_dir` as described in [Configuration](configuration.md#dialplan). Sign in, create an IVR menu on the test extension, and simulate a configured key before publishing. Check that simulation leaves the active revision unchanged. Publish, make and publish a second change, then restore the first revision. Check that rollback adds a new active revision with the original menu. For a call-path check, dial the test extension from a client that sends DTMF via SIP INFO and verify the greeting and key prompt.
3. **IP phone at boot.** Follow the [provisioning configuration](configuration.md#provisioning) for one supported model and firmware on a lab network. Set the HTTPS provisioning URL (or supply it via the lab network's vendor-supported discovery mechanism) and enroll the device-specific HTTP Basic credential separately. Do not enter the SIP account manually. Reboot and verify that the phone fetches its assigned profile (`200` in proxy logs, without logging credentials or the body), imports the SIP line, and registers the expected AOR (`REGISTER` gets `200 OK` after the Digest challenge). Record the model, firmware, and how the phone obtained the provisioning URL. A repeat fetch after reboot is useful, but start with an unconfigured SIP line to prove the profile was applied.

Rusterisk serves profiles; it does not run a DHCP discovery service. A profile download or a simulated SIP registration alone does not prove that a physical phone discovered and applied the profile at boot.

The [Yealink lab kit](labs/yealink/README.md) includes PBX and HTTPS proxy templates and a record sheet for a physical boot test.

## Voicemail Pro (MWI, transcription, email)

Enable `[voicemail] enabled = true` and declare owner mailboxes in
`[[voicemail.mailbox]]` (`id`, `name`, optional `email`), then route calls with
the dialplan application `Voicemail(mailbox)` (for example
`exten => 100,1,Voicemail(1000)`). The server answers locally, plays the
mailbox greeting WAV when one has been uploaded through the console API
followed by a short beep, and records caller RTP audio into 8 kHz mono PCM
capped by `max_message_secs` (default 180). Caller hangup finalizes and saves
the message; DTMF `1` or `#` via SIP INFO saves and stops, `2` discards and
re-records after a new beep, and `3` or `*` discards. Empty recordings are not
saved.

Storage lives under `dir` (default `voicemail`): `voicemail.json` is the mailbox
and message index (written through a temp file and rename), greetings are in
`greetings/<mailbox>.wav`, and recordings are in `<mailbox>/<message-id>.wav`.
Keep this directory writable and include it in backups together with config and
other storage.

MWI follows RFC 3842 `message-summary`: clients `SUBSCRIBE` to the mailbox URI
with `Event: message-summary` (out-of-dialog) and receive `200 OK` plus an
immediate `NOTIFY` carrying `Content-Type: application/simple-message-summary`
with `Messages-Waiting` and `Voice-Message: <new>/<saved> (0/0)`. Subsequent
save/delete/record changes trigger NOTIFY to active subscribers; refreshing or
unsubscribing (`Expires: 0`) updates or terminates the subscription and sends
a `terminated` NOTIFY. Unsupported events get `489`, unknown mailboxes `404`,
and OPTIONS advertises `SUBSCRIBE, NOTIFY`.

When a message is saved, the server worker transcribes the WAV with the STT
settings from `[ai]` (`stt_provider`, `stt_api_key`, `stt_endpoint`,
`stt_model`, `language`; currently the local stub returns `Mock transcript`),
stores the transcript on the message, and when `[storage] url` is configured
writes a final `transcripts` row with `source = "voicemail"` and
`source_path` pointing at the WAV. If the mailbox has an `email` address, a
multipart email with the transcript and the WAV attachment is sent over SMTP
(`smtp_host`, `smtp_port`, `smtp_from`, optional `smtp_username` /
`smtp_password` using AUTH PLAIN); subject/body templates support `{mailbox}`,
`{caller}`, `{received_at}`, `{duration_ms}`, `{transcript}` and
`{message_id}` and are configured via `email_subject` / `email_body`.
Successful delivery sets `email_sent` on the message.

Limitations: SMTP is plain TCP only (no STARTTLS/SMTPS or server auth methods
other than AUTH PLAIN), delivery is attempted once in-process without a durable
retry queue, transcription runs per saved message after the call ends, DTMF is
accepted only through SIP INFO (not RFC 4733 telephone-events or in-band
tones), and MWI subscriptions are in-memory only (lost on restart).

## Branded voicemail email (DKIM and SPF)

1. Provision a dedicated 2048-bit or stronger RSA DKIM key in PKCS#1 PEM format. Install the private key with restricted service-account permissions. Set `[voicemail].smtp_from` and `[voicemail.branding]`; only the public key goes into DNS.
2. Publish a DKIM TXT record at `<selector>._domainkey.<From-domain>`. Set `v=DKIM1; k=rsa; p=<base64 DER public key>`. For OpenSSL, derive the DNS value with `openssl rsa -in voicemail-dkim.pem -pubout -outform DER | openssl base64 -A`. Do not put the PEM, private key, or line breaks inside `p=`. If your DNS provider requires splitting a long value, use multiple strings in the same TXT record.
3. Publish one SPF TXT record on the actual SMTP envelope sender domain. Authorize the relay's public egress IPs or use the relay provider's SPF `include`. For example, `v=spf1 ip4:192.0.2.20 -all` illustrates the syntax only: replace the documentation address and include all legitimate senders. Merge with an existing SPF policy; a second SPF record causes permanent evaluation errors. Do not use `+all` or authorize the PBX's private address. If the relay rewrites `MAIL FROM`, configure and verify its custom envelope domain instead.
4. Send a voicemail to a real test mailbox. Inspect `Authentication-Results` for `dkim=pass` with the expected `header.d` and `spf=pass` with the expected `smtp.mailfrom`. Keep the relay from rewriting signed headers or modifying the MIME body after signing. Rusterisk does not publish DNS records or report SPF/DKIM success on behalf of a recipient.

The application sends to the trusted local relay over loopback. Configure the relay to handle external TLS, retries, and bounces. To rotate a key, publish a new selector first, then update the configured selector/key and restart the server. Leave the old public record in place while messages signed with the old key can still be in transit.

## Observability

- Logs: `[logging] format = "json"` emits structured JSON lines with `level`
  and `fields`; `level` controls verbosity.
- Metrics: `[metrics] enabled = true` serves `GET /metrics` on `bind_addr`
  (default `0.0.0.0:9090`) and on the console `/metrics` route.
- Traces: set `[metrics] enable_otel = true` and `otel_endpoint` to export OTLP
  spans to a collector.
- Health: `GET /health` (liveness) and `GET /ready` (readiness) on the console
  listener.

## Troubleshooting

| Symptom | Check |
|---|---|
| SIP not reachable | UDP/TCP 5060 published, firewall allows it, `[sip] bind` correct |
| One-way or no audio | `[media] advertise_ip` reachable by both sides; RTP ports `20000-20100/udp` open; NAT traversal (`rport`, symmetric RTP) enabled by default |
| REGISTER 401 | `[[auth]]` credentials, endpoint `auths`, `realm`, digest scheme |
| INVITE 404 | dialplan `path`, endpoint `context`, extension pattern |
| Console 401/403 | `ws.jwt_secret` set, user exists, role has required permission |
| Console unreachable | `[ws] enabled = true`, port `8081` published |
| Metrics empty | `[metrics] enabled = true`; scrape `:9090/metrics` or console `/metrics` with `metrics:read` |
| TLS handshake fails | `tls_cert`/`tls_key` readable by the `rusterisk` user; certificate reload is automatic |
| Repeated auth failures | Check `SECURITY ...` log lines and fail2ban settings |
| SQLite restore not applied | Server must be stopped; `[storage] url` must point to the SQLite file path |
| Backup fails on Postgres | Use `pg_dump`/`pg_restore` as shown above |

## Security notes

- Change `ws.jwt_secret`, user passwords, SIP passwords and webhook secrets
  before exposing the server.
- Console user passwords are currently stored in `config.toml` as plaintext.
- Restrict the console (`8081`), metrics (`9090`) and TURN ports to trusted
  networks; the standalone `/metrics` listener has no authentication.
- Use TLS (`tls_bind`, `wss_bind`) and SRTP for untrusted networks.
- Keep backups private; they include credentials and call recordings.
