# Load test results (R-801)

`pbx-loadtest` drives the real `SipHandler` through a complete call per concurrent
call: INVITE (optional SDP offer) → forwarded INVITE to the registered callee →
200 OK (optional SDP answer) → ACK → BYE → 200 OK/forwarded BYE.

Each level runs `N` calls concurrently (all `N` tasks are spawned together) on a
fresh handler + registrar. Per call we record:

- **setup_ms**: start of INVITE until the forwarded 200 OK reaches the caller.
- **total_ms**: start of INVITE until BYE processing completes (both caller 200
  and forwarded BYE to callee observed).
- **call_throughput_calls_per_sec**: succeeded calls / level wall-clock time.

Modes:

- `media`: SDP offer/answer is negotiated and a real `RtpRelay` is bound per call
  (2 UDP sockets in-process); no RTP packets are sent.
- `signaling`: no SDP relay, signaling path only.

## Reproduce

```powershell
.\scripts\loadtest.ps1 -Calls "100,500,1000,5000" -Mode media -Out docs\loadtest-results\media.json
.\scripts\loadtest.ps1 -Calls "100,500,1000,5000" -Mode signaling -Out docs\loadtest-results\signaling.json
```

Direct binary:

```powershell
cargo run --release -p pbx-loadtest -- --calls 100,500,1000,5000 --mode media --json-out docs\loadtest-results\media.json
```

Linux/macOS: `bash scripts/loadtest.sh "100,500,1000,5000" media docs/loadtest-results/media.json`.

Raw JSON results from the run below are committed in
[`docs/loadtest-results/media.json`](loadtest-results/media.json) and
[`docs/loadtest-results/signaling.json`](loadtest-results/signaling.json)
(`generated_at_unix = 1798369583`).

## Environment (recorded run)

- OS: Microsoft Windows 11 Pro 10.0.26300
- CPU: AMD Ryzen 7 4700U with Radeon Graphics
- RAM: 14,546,232 KB visible
- Toolchain: rustc 1.100.0 (0ef1bc386 2026-11-09), cargo 1.100.0
- Profile: release (`opt-level = 3`, thin LTO, strip)
- Date: 2026-12-24

## Results — media mode

| calls | ok | failed | wall ms | setup p50 | setup p95 | setup p99 | setup max | total p99 | calls/sec |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 100 | 100 | 0 | 12.1 | 0.35 | 3.13 | 3.18 | 3.19 | 3.34 | 8,292 |
| 500 | 500 | 0 | 36.0 | 0.30 | 0.74 | 1.57 | 1.93 | 1.63 | 13,904 |
| 1000 | 1000 | 0 | 78.0 | 0.36 | 0.69 | 0.89 | 1.40 | 1.00 | 12,823 |
| 5000 | 5000 | 0 | 502.5 | 0.43 | 0.73 | 0.99 | 22.43 | 1.10 | 9,950 |

## Results — signaling mode

| calls | ok | failed | wall ms | setup p50 | setup p95 | setup p99 | setup max | total p99 | calls/sec |
|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 100 | 100 | 0 | 3.3 | 0.09 | 0.50 | 0.71 | 0.98 | 0.92 | 30,066 |
| 500 | 500 | 0 | 12.0 | 0.09 | 0.22 | 0.51 | 1.72 | 0.69 | 41,741 |
| 1000 | 1000 | 0 | 23.2 | 0.09 | 0.14 | 0.37 | 0.68 | 0.48 | 43,013 |
| 5000 | 5000 | 0 | 147.0 | 0.13 | 0.19 | 0.51 | 1.40 | 0.70 | 34,006 |

Latency columns are milliseconds. All levels completed with zero failed calls on
both modes, including 5000 concurrent media calls (10,000 relay UDP sockets).

## Limitations / honest notes

- This is an **in-process** harness against `SipHandler`, not an external SIPp /
  UDP network test: no packet loss, NAT, jitter, digest authentication, TLS, or
  real remote endpoints.
- One static callee AOR (`bob`) is registered per level; all callers use
  synthetic loopback addresses. SDP advertises PCMU only and media packets are
  not transmitted (media mode only binds/starts relay sockets/tasks).
- Storage, webhooks, metrics, console/API and capture are not enabled in this
  harness; results reflect signaling/relay core only.
- Results vary by machine, OS port limits, CPU and run order; committed JSON is
  one recorded run, reproducible by running the commands above. 5000 media
  calls need enough ephemeral UDP ports (10k sockets) and a 64-bit OS.
- `failed` counts any call that did not complete all phases; errors are sampled
  (up to 5) in the JSON `error_samples` field.
