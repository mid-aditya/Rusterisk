# API reference

The console/WebSocket listener (`[ws] enabled`, default `0.0.0.0:8081`) serves
the embedded console, REST endpoints, WebRTC signaling and `/ws` call control.

## Authentication and RBAC

`POST /api/v1/auth/login` with `{"username":"admin","password":"..."}` returns the session below. Accounts configured for MFA must also send `"code"` as a six-digit string. Failed password and MFA checks return the same `401` response.

```json
{
  "token": "<jwt>",
  "token_type": "Bearer",
  "expires_in": 3600,
  "user": { "username": "admin", "name": "Administrator", "role": "admin", "permissions": ["*"] }
}
```

Send the token as `Authorization: Bearer <jwt>`, `X-API-Key: <key>` (API keys
configured in `AuthConfig`), or `?token=<jwt>` on `/ws`.

| Role | Permissions |
|---|---|
| `admin` | `*` |
| `supervisor` | calls/queues/agents read+write, cdrs:read, transcripts:read, webhooks read+write, metrics:read, console:access, phone:use |
| `agent` | calls read+write, queues:read, agents:read, cdrs:read, transcripts:read, console:access, phone:use |
| `viewer` | calls/queues/agents/cdrs/transcripts read, console:access |

Missing/invalid credentials return `401`; insufficient permission returns
`403` with `{"error":"forbidden","permission":"..."}`.

## Console REST endpoints

| Method | Path | Permission | Notes |
|---|---|---|---|
| GET | `/` | public | Embedded console HTML |
| GET | `/health`, `/ready` | public | Liveness/readiness JSON (`/ready` returns `503 {"status":"draining"}` while draining) |
| POST | `/api/v1/admin/drain` | `config:write` | Start graceful drain: reject new INVITEs/originates (503), keep active calls, exit when drained. `503` when drain control is not wired |
| POST | `/api/v1/auth/login` | public | JWT login |
| GET | `/api/v1/auth/me` | authenticated | Current claims |
| GET | `/api/v1/auth/oidc` | public | Reports whether direct OIDC is enabled |
| GET | `/api/v1/auth/oidc/start` | public | Starts the browser authorization redirect |
| GET | `/api/v1/auth/oidc/callback` | public | Validates the provider response and redirects to the console |
| POST | `/api/v1/auth/oidc/session` | configured console origin + one-time cookie | Exchanges the browser receipt for the normal console JWT |
| GET | `/api/v1/auth/saml` | public | Reports whether direct SAML is enabled |
| GET | `/api/v1/auth/saml/metadata` | public | SP metadata XML for IdP registration |
| GET | `/api/v1/auth/saml/start` | public | Starts the browser SAML AuthnRequest redirect |
| POST | `/api/v1/auth/saml/acs` | correlated browser session + signed IdP response | Accepts the IdP's form POST and redirects back to the console |
| POST | `/api/v1/auth/saml/session` | configured console origin + one-time cookie | Exchanges the browser receipt for the normal console JWT |
| GET | `/api/v1/calls` | `calls:read` | Placeholder list |
| POST | `/api/v1/calls` | `calls:write` | Forwards JSON to `CallController` (defaults to `originate`) |
| GET | `/api/v1/queues` | `queues:read` | Placeholder list |
| GET | `/api/v1/agents` | `agents:read` | Placeholder list |
| GET | `/api/v1/cdrs`, `/api/v1/cel` | `cdrs:read` | Placeholder lists |
| GET | `/api/v1/tenants/:id/cdrs` | `cdrs:read` plus tenant membership or platform access | Latest 100 closed lab calls; `interrupted` identifies a call closed during restart recovery |
| GET | `/api/v1/tenants/:id/billing/balance` | `billing:read` plus tenant membership or platform access | Prepaid balance and postpaid credit exposure |
| GET | `/api/v1/tenants/:id/billing/cdrs` | `billing:read` and `cdrs:read` plus tenant membership or platform access | Closed billed CDRs with retail charges and cursor pagination |
| GET | `/api/v1/tenants/:id/voicemail/:mailbox/messages` | `voicemail:read` plus tenant membership or platform access | Latest 100 non-deleted messages in the tenant mailbox |
| GET | `/api/v1/tenants/:id/voicemail/:mailbox/messages/:message/recording` | `voicemail:read` plus tenant membership or platform access | Tenant recording as `audio/wav`; returns `404` for deleted messages |
| GET | `/api/v1/transcripts` | `transcripts:read` | Stored live+offline transcripts; query `call_id` (call ref or UUID), `final_only=true`, `limit` (1-500) |
| GET | `/api/v1/license` | `config:read` | Current license evaluation JSON (`status`, `edition`, `customer`, `license_id`, `features`, `limits`, `expires_at`, `grace_ends_at`, `days_remaining`, `enforce`, `message`); `503` when license management is not configured |
| GET | `/api/v1/ivr` | `config:read` | Live menu plus newest-first revision history |
| PUT | `/api/v1/ivr` | `config:write` | Publish `{base_version, menu}` and return the updated history |
| POST | `/api/v1/ivr/simulate` | `config:read` | Trace `{menu, digit}` without publishing, playing audio, or placing a call |
| POST | `/api/v1/ivr/rollback` | `config:write` | Restore `{base_version, version}` as a new revision |
| GET/POST | `/api/v1/voicemail/mailboxes` | `voicemail:read` / `voicemail:write` | List mailboxes / create `{id, name, email?}` |
| GET | `/api/v1/voicemail/mailboxes/:mailbox` | `voicemail:read` | Mailbox metadata plus MWI summary |
| GET/PUT/DELETE | `/api/v1/voicemail/mailboxes/:mailbox/greeting` | `voicemail:read` / `voicemail:write` | Download greeting WAV / upload `{wav_base64}` (8 kHz mono WAV) / clear greeting |
| GET | `/api/v1/voicemail/mailboxes/:mailbox/mwi` | `voicemail:read` | MWI summary (`mailbox`, `new_messages`, `saved_messages`, `waiting`, `body`) |
| GET | `/api/v1/voicemail/mailboxes/:mailbox/messages` | `voicemail:read` | List messages; `include_deleted=true` includes soft-deleted rows |
| GET/DELETE | `/api/v1/voicemail/mailboxes/:mailbox/messages/:id` | `voicemail:read` / `voicemail:write` | Message metadata / soft delete (`?permanent=true` removes metadata and WAV) |
| GET | `/api/v1/voicemail/mailboxes/:mailbox/messages/:id/recording` | `voicemail:read` | Download the message WAV |
| POST | `/api/v1/voicemail/mailboxes/:mailbox/messages/:id/play` | `voicemail:write` | Mark the message heard and return metadata plus MWI |
| POST | `/api/v1/voicemail/mailboxes/:mailbox/messages/:id/save` | `voicemail:write` | Mark the message saved and return metadata plus MWI |
| POST | `/api/v1/voicemail/mailboxes/:mailbox/messages/:id/forward` | `voicemail:write` | Copy the message to `{mailbox}` |
| POST | `/api/v1/voicemail/mailboxes/:mailbox/messages/:id/reply` | `voicemail:write` | Create a linked reply from `{mailbox?, transcript?, wav_base64?}` |
| GET/PUT | `/api/v1/config` | `config:read` / `config:write` | Placeholder |
| GET/POST | `/api/v1/webhooks` | `webhooks:read` / `webhooks:write` | Placeholder |
| GET | `/metrics` | `metrics:read` | Prometheus text exposition |
| POST | `/api/v1/webrtc/offer` | `phone:use` | SDP offer → SDP answer |
| DELETE | `/api/v1/webrtc/:peer_id` | `phone:use` | Close WebRTC peer |
| GET | `/ws` | `calls:write` | WebSocket call control |

A menu is `{context, extension, greeting, choices: [{digit, prompt}]}`. `extension`
contains digits, `greeting` and `prompt` are WAV filenames, and `digit` is a single
key (`0` to `9`, `*` or `#`). The simulator accepts `digit: null` to trace the
entrance only. Publish and rollback require the currently active revision ID as
`base_version` (`null` for the first publish); if it has changed, the API returns
`409` instead of overwriting someone else's work. IVR routes require configured
console authentication and return `503` if no IVR store is configured.

Voicemail routes are permission-gated with `voicemail:read` (viewer, agent,
supervisor, admin) and `voicemail:write` (agent, supervisor, admin) and return
`503` when `[voicemail] enabled = false`. Message ids are UUIDs; malformed ids
return `400` and unknown mailboxes/messages `404`. Greetings and replies accept
`wav_base64` containing an 8 kHz mono 16-bit WAV. `play` marks a message heard
and `save` moves it out of the MWI "new" bucket, both returning the updated
message plus the mailbox MWI summary; the MWI summary body matches the SIP
`message-summary` NOTIFY body.

Provisioning routes:

| Method | Path | Authorization | Response |
|---|---|---|---|
| GET | `/provision/:filename` | Device HTTP Basic credentials | One generated profile, with `Cache-Control: no-store` |
| GET | `/api/v1/provisioning/devices` | Console `config:read` | Array of `mac`, `vendor`, `endpoint`, and `filename`, with no credentials |

## Tenant billing reads

These reads require a console session with `billing:read`. The built-in `admin` role has it through `*`; tenant membership alone does not grant it. A tenant member sees only their own tenant. Platform users also need the required permissions. Missing or inaccessible tenants return `404` once the permission check passes.

- `GET /api/v1/tenants/:id/billing/balance` returns `{ "prepaid": ..., "postpaid": ... }`. An unconfigured account is `null`. Prepaid returns `currency`, `balance_micros`, `reserved_micros`, and `available_micros`. Postpaid returns `currency`, `minor_digits`, `tax_basis_points`, `limit_minor`, `reserved_minor`, `unbilled_micros`, `unbilled_minor`, `unpaid_minor`, `exposure_minor`, and `available_minor`.
- `GET /api/v1/tenants/:id/billing/cdrs?from_ms=1780000000000&until_ms=1780086400000&limit=50` requires `cdrs:read` as well. The end-time range is start-inclusive and end-exclusive. `limit` is 1–100 (default 100). Results are newest first. To fetch another page, add both `before_ended_ms` and `before_id` from `next_cursor` and retain the original range. `next_cursor` is `null` on the last page. Invalid ranges, limits, or cursor combinations are rejected.
- `retail_micros` is the settled charge before invoice tax, or `null` if there is no settled charge yet. `duration` contains `seconds`, `nanos`, and `from_checkpoint` when a billed duration was recorded. The endpoint does not expose carrier costs or margin. Money amounts are decimal strings to preserve exact integers in JSON clients; time and pagination fields are numbers.

These endpoints are read-only. Carrier rate lookup and quote previews keep the existing endpoints below.

## Tenant rate decks

The console stores one deck per tenant and carrier key. Carrier keys are local identifiers (1 to 48 lowercase letters, digits, or hyphens; no leading or trailing hyphen). They do not create trunks or choose routes.

- `GET /api/v1/tenants/:id/rate-decks/:carrier` returns `{ "rates": [...] }`.
- `PUT /api/v1/tenants/:id/rate-decks/:carrier` replaces the entire deck atomically. Only a platform user with `config:write` may replace it. An empty `rates` array clears the rates. Invalid or ambiguous rates return `422` without changing the saved deck. Limits: 4,096 rows and 1 MiB per replacement.
- `POST /api/v1/tenants/:id/rate-decks/:carrier/quote` previews a lookup without making a call or changing the deck. For example: `{ "number": "+6221234", "currency": "IDR", "at": "2026-02-01T00:00:00Z" }`. The response is `{ "rate": null }` when no rate matches, or `{ "rate": { ... } }` with the matched row.

Tenant members may read and quote their own decks. Platform reads require `config:read`. A missing deck or one belonging to a tenant the caller cannot access returns `404`.

Example replacement:

```json
{
  "rates": [
    {
      "prefix": "62",
      "currency": "IDR",
      "micros_per_minute": 500000000,
      "effective_from": "2026-02-01T00:00:00Z",
      "effective_until": null
    }
  ]
}
```

Rates are integers in millionths of the named currency per minute. Lookup picks the longest active prefix for the requested currency, then the most recent effective start at that prefix. The start is inclusive and the end is exclusive. The engine does not convert currencies or fall back to a different currency. Carrier selection is handled separately from rate lookup.

## Tenant routing profiles

`GET` and `PUT /api/v1/tenants/:id/routing-profiles/:profile` read or replace a named profile. Use the same key format as carrier IDs. Members can read their tenant's profiles; only platform users with `config:write` can replace them. Platform reads require `config:read`.

```json
{
  "currency": "IDR",
  "carriers": [
    {
      "id": "carrier-a",
      "priority": 10,
      "rewrite": { "prefix": "62", "replacement": "0062" },
      "headers": [
        { "action": "set", "name": "X-Rusterisk-Route-Tier", "value": "wholesale" }
      ]
    }
  ]
}
```

Every carrier must already have a deck in this tenant. A profile may contain up to eight carriers and 16 header edits per carrier. `rewrite` and `headers` are optional. Header actions are `set` (with `value`) and `remove`, limited to the `X-Rusterisk-Route-*` namespace.

`POST /api/v1/tenants/:id/routing-profiles/:profile/preview` accepts `{ "number": "+6221234", "at": "2026-02-01T00:00:00Z" }`. It returns `candidates` ordered by active rate, priority (lowest first), and carrier key. Each candidate includes `carrier`, `outgoing_number`, `rate`, and `headers`. Rates match the original normalized number, before any carrier rewrite. This endpoint reads the saved decks for the selected tenant; it does not place a call or modify SIP traffic. To use a saved profile for actual INVITEs in the UDP loopback lab, configure the tenant's [routing table](configuration.md#sip_lab_tenant-experimental-loopback-only) and restart the server.

## WebSocket call control (`/ws`)

Connect to `ws://host:8081/ws?token=<jwt>`. Send one JSON object per message;
the response echoes `id` when supplied:

```json
{"id":"1","command":"originate","from":"alice","to":"bob"}
{"id":"2","command":"bridge","call_id":"...","target_call_id":"..."}
{"id":"3","command":"transfer","call_id":"...","target":"bob"}
{"id":"4","command":"hold","call_id":"..."}
{"id":"5","command":"unhold","call_id":"..."}
{"id":"6","command":"play","call_id":"...","file":"welcome.wav"}
{"id":"7","command":"record","call_id":"...","file":"call.wav","mode":"stereo"}
```

Response shape: `{"id":"1","ok":true,"call_id":"...","result":{...}}` or
`{"id":"1","ok":false,"error":"..."}`. Server-pushed events use
`{"type":"CallStateChanged",...}`.

Live AI transcripts are pushed to every WebSocket client as:

```json
{"type":"Transcript","call_id":"call-1","session_id":"...","text":"...","is_final":true,"confidence":0.9}
```

`GET /api/v1/transcripts` returns stored rows (newest first unless `call_id` is
given):

```json
{
  "storage_enabled": true,
  "transcripts": [
    {
      "id": "...", "call_id": "...", "session_id": "..." ,
      "source": "live", "source_path": null, "text": "...",
      "is_final": true, "confidence": 0.9, "created_at": 1760000000
    }
  ]
}
```

Rows from offline WAV transcription have `source = "offline"` and
`source_path` set to the recording path.

## WebRTC phone signaling

1. Browser creates an `RTCPeerConnection`, adds the microphone track, creates an
   offer and waits for ICE gathering to complete.
2. `POST /api/v1/webrtc/offer` with `{"sdp":"<offer>"}` returns
   `{"type":"answer","peer_id":"...","sdp":"<answer>"}`.
3. Browser calls `setRemoteDescription({type:"answer", sdp})`.
4. `DELETE /api/v1/webrtc/<peer_id>` closes the peer.

The SFU is ICE-lite with DTLS-SRTP and forwards media between connected SFU
peers. Browser media is not bridged to SIP/ACD legs yet.

## Outbound webhooks

`[webhook]` + `[[webhook.endpoint]]` POST JSON events to configured URLs.
Headers:

- `X-Rusterisk-Event`: event name
- `X-Rusterisk-Delivery`: delivery UUID (same across retries)
- `X-Rusterisk-Timestamp`: unix seconds
- `X-Rusterisk-Signature`: `sha256=<hex>` HMAC-SHA256 over
  `<timestamp>.<raw body>` when the endpoint has a `secret`

Event names: `call_started`, `channel_state_changed` (`staging`, `dialing`,
`ringing`, `up`, `hangup`), `call_ended`, `cdr_generated`, `cdr_batch`,
`custom` (`dtmf_received`, `ai_transcript`, `ai_interrupted`). `ai_transcript`
payload: `{"call_id","session_id","text","is_final","confidence"}`;
`ai_interrupted` payload: `{"call_id","session_id"}`. Failed deliveries retry
with exponential backoff (`retry_attempts`, `retry_backoff_ms`).

## Prometheus metrics

`GET /metrics` on the standalone `[metrics] bind_addr` and on the console
(permission `metrics:read`). Metric names:

- `rusterisk_calls_total`, `rusterisk_calls_active`,
  `rusterisk_calls_terminated_total`, `rusterisk_call_duration_seconds`
- `rusterisk_registrations_total`, `rusterisk_unregistrations_total`,
  `rusterisk_endpoints_registered`
- `rusterisk_dtmf_total`, `rusterisk_recordings_total`,
  `rusterisk_ai_transcripts_total`, `rusterisk_ai_interruptions_total`
- `rusterisk_http_requests_total{method,path,status}`
- `rusterisk_webrtc_offers_total`, `rusterisk_webrtc_offer_errors_total`,
  `rusterisk_webrtc_closes_total`

OpenTelemetry spans (`http.request`, `webrtc.offer`, `sip.message`,
`call.created`, `call.state`, `call.dtmf`, `recording.started`,
`ai.transcript`, `ai.interrupted`, `endpoint.registered`/`unregistered`) are
exported over OTLP/tonic when
`[metrics] enable_otel = true` and `otel_endpoint` is set.
