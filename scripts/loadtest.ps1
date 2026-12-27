param(
    [string]$Calls = "100,500,1000,5000",
    [ValidateSet("media", "signaling")]
    [string]$Mode = "media",
    [string]$Out = "loadtest-results.json"
)

$ErrorActionPreference = "Stop"
cargo run --release -p pbx-loadtest -- --calls $Calls --mode $Mode --json-out $Out
