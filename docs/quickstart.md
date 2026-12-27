# Quickstart — Docker to first call

This walkthrough takes a clean machine with Docker to two registered softphones
and a working call between them. It assumes the repository is checked out and
you have two SIP softphones (Linphone, Zoiper, MicroSIP, or a WebRTC browser).

## 1. Build the image

```powershell
docker build -t rusterisk:local .
```

The image builds `pbx-server` with `--locked` and runs as the non-root
`rusterisk` user on `debian:bookworm-slim`.

## 2. Create a deployment directory

```powershell
New-Item -ItemType Directory -Force deploy | Out-Null
```

`deploy\config.toml`:

```toml
[sip]
bind = "0.0.0.0:5060"

[media]
bind = "0.0.0.0"
# Set this to the host IP reachable by your softphones (LAN IP or public IP).
advertise_ip = "127.0.0.1"

[logging]
format = "text"
level = "info"

[metrics]
enabled = true
bind_addr = "0.0.0.0:9090"

[ai]
enabled = true
stt_provider = "local"
tts_provider = "local"
language = "en-US"
greeting = "Hello from Rusterisk"
listen = true

[dialplan]
path = "/etc/rusterisk/extensions.conf"
default_context = "internal"
recordings_dir = "/var/lib/rusterisk/recordings"

[storage]
url = "sqlite:///var/lib/rusterisk/rusterisk.db"

[ws]
enabled = true
bind_addr = "0.0.0.0:8081"
jwt_secret = "change-this-secret"
jwt_expiry_secs = 3600

[[ws.user]]
username = "admin"
password = "change-this-password"
name = "Administrator"
role = "admin"

[[auth]]
id = "auth-alice"
username = "alice"
password = "alice-secret"
realm = "*"
scheme = "md5"

[[auth]]
id = "auth-bob"
username = "bob"
password = "bob-secret"
realm = "*"
scheme = "md5"

[[endpoint]]
id = "ep-alice"
aors = ["alice"]
auths = ["auth-alice"]
context = "internal"
codecs = ["ulaw", "opus"]

[[endpoint]]
id = "ep-bob"
aors = ["bob"]
auths = ["auth-bob"]
context = "internal"
codecs = ["ulaw", "opus"]

[[aor]]
id = "alice"
endpoint = "ep-alice"

[[aor]]
id = "bob"
endpoint = "ep-bob"
```

`deploy\extensions.conf`:

```ini
[internal]
exten => 100,1,Dial(SIP/alice,30)
exten => 101,1,Dial(SIP/bob,30)
exten => 900,1,AI(say=Hello from Rusterisk, listen=on)
exten => 901,1,AI(say=Hello, listen=on, transfer=bob, transfer_on=Mock transcript)
```

## 3. Run the container

```powershell
docker run --rm --name rusterisk `
  -p 5060:5060/udp -p 5060:5060/tcp `
  -p 8081:8081 -p 9090:9090 `
  -v ${PWD}\deploy\config.toml:/etc/rusterisk/config.toml:ro `
  -v ${PWD}\deploy\extensions.conf:/etc/rusterisk/extensions.conf:ro `
  -v rusterisk-data:/var/lib/rusterisk `
  rusterisk:local
```

You should see `Rusterisk SIP listening`, `storage enabled`,
`WebSocket/console server enabled`, and `Prometheus metrics listener started`.

## 4. Register two softphones

Configure both softphones with:

| Setting | Value |
|---|---|
| SIP server / domain | host IP (or `127.0.0.1` for local testing) |
| SIP port | `5060` UDP |
| Account 1 | username `alice`, password `alice-secret` |
| Account 2 | username `bob`, password `bob-secret` |

The server challenges REGISTER with Digest auth (MD5 by default).

## 5. Make the first call

Dial `101` from the `alice` softphone. The server forwards the INVITE to the
registered `bob` contact and relays RTP between the two legs. Answer on `bob`;
audio should flow both ways.

Dial `900` to exercise the AI bridge: the call is answered locally, a synthetic
TTS greeting is played (stub provider), and caller audio is tapped into the
stub STT which emits a mock transcript event (`ai_transcript` webhook / metric).
Speaking while the greeting plays barges in and stops TTS (`ai_interrupted`).
Dial `901` and speak to trigger the keyword-based transfer: the AI emits a final
mock transcript containing `Mock transcript`, then the server INVITEs `bob` and
bridges the caller's media to it.

## 6. Verify the console, metrics and CDR

- Console: open `http://localhost:8081/`, sign in with `admin` /
  `change-this-password`. The WebRTC phone panel can negotiate an audio session
  with the SFU; the WebSocket panel can send call-control JSON and receives
  live `Transcript` events from AI calls.
- Transcripts: live segments are stored in the `transcripts` table and exposed
  at `GET /api/v1/transcripts?call_id=<call ref>`. Offline transcription of a
  recording runs via `pbx-server transcribe --file <wav>` (see
  [operations.md](operations.md)).
- Metrics: open `http://localhost:9090/metrics` (or `GET /metrics` on the
  console with an admin token). Look for `rusterisk_calls_total` and
  `rusterisk_calls_active`.
- Field encryption: set `[security] field_encryption_key = "..."` (or
  `RUSTERISK_FIELD_ENCRYPTION_KEY`) to encrypt sensitive CDR/CEL/recording/
  transcript fields in storage; keep the key stable across restarts/restores.
- Capture: set `[capture] enabled = true` (and mount `captures/` to a volume)
  to get one `.pcap` per `Call-ID` containing SIP + RTP/RTCP; open it in
  Wireshark (see [operations.md](operations.md)).
- CDR: the SQLite database lives in the `rusterisk-data` volume at
  `/var/lib/rusterisk/rusterisk.db` (tables `endpoints`, `cdr`, `cel`,
  `recordings`, `transcripts`, `registrations`, `dialogs`). Use `pbx-server backup` (see [operations.md](operations.md))
  to snapshot it.

## Troubleshooting

- **No audio**: set `[media] advertise_ip` to the IP the softphones can reach
  and make sure the RTP port range (`20000-20100/udp`) is reachable.
- **401 on REGISTER**: check the `[[auth]]` username/password and that the
  endpoint lists the auth id in `auths`.
- **404 on call**: the dialplan context must match the endpoint `context`
  (`internal` above) and the extension must exist.
- **Console 401/403**: verify `ws.jwt_secret` is set and the user role has the
  required permission (see [api.md](api.md)).
- **TLS/WebSocket**: publish `5061/tcp`, `8080/tcp`, `8443/tcp` and mount
  `tls_cert`/`tls_key`; certificates reload automatically.
