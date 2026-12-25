[CmdletBinding()]
param(
    [string]$Version = "",
    [string]$BinaryPath = "",
    [string]$OutDir = ""
)

$ErrorActionPreference = "Stop"
$ScriptDir = $PSScriptRoot
if (-not $ScriptDir) { $ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path }
if ($ScriptDir.StartsWith('\\?\')) { $ScriptDir = $ScriptDir.Substring(4) }
$Root = Split-Path -Parent $ScriptDir
if (-not $Root) { $Root = (Get-Item -LiteralPath $ScriptDir).Parent.FullName }

if (-not $Version) {
    $match = Select-String -Path (Join-Path $Root "Cargo.toml") -Pattern '^version = "([^"]+)"' | Select-Object -First 1
    if (-not $match) { throw "cannot determine version from Cargo.toml" }
    $Version = $match.Matches[0].Groups[1].Value
}
$Version = $Version.Trim().TrimStart("v")
if (-not $Version) { throw "version is empty" }

if (-not $BinaryPath) { $BinaryPath = Join-Path $Root "target\release\pbx-server.exe" }
if (-not $OutDir) { $OutDir = Join-Path $Root "dist" }
if (-not (Test-Path -LiteralPath $BinaryPath)) { throw "binary not found: $BinaryPath" }

$arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    "AMD64" { "x86_64" }
    "ARM64" { "aarch64" }
    default { "x86_64" }
}
$Platform = "windows-$arch"
$Name = "rusterisk-$Version-$Platform"
$Stage = Join-Path $OutDir $Name
$Archive = Join-Path $OutDir "$Name.zip"

New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
if (Test-Path -LiteralPath $Stage) { Remove-Item -Recurse -Force -LiteralPath $Stage }
New-Item -ItemType Directory -Force -Path $Stage | Out-Null

Copy-Item -LiteralPath $BinaryPath -Destination (Join-Path $Stage "pbx-server.exe")
foreach ($file in @("config.toml.example", "README.md", "LICENSE", "LICENSE-MIT", "LICENSE-APACHE")) {
    Copy-Item -LiteralPath (Join-Path $Root $file) -Destination (Join-Path $Stage $file)
}

if (Test-Path -LiteralPath $Archive) { Remove-Item -Force -LiteralPath $Archive }
$items = Join-Path $Stage "*"
Compress-Archive -Path $items -DestinationPath $Archive -Force

$hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $Archive).Hash.ToLowerInvariant()
$checksumPath = "$Archive.sha256"
Set-Content -LiteralPath $checksumPath -Value "$hash  $(Split-Path -Leaf $Archive)" -Encoding ascii

Remove-Item -Recurse -Force -LiteralPath $Stage
Write-Output "Created $Archive"
Write-Output "Wrote $checksumPath"
