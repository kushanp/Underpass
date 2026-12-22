# Start a loopback WireGuard peer, then Underpass in embedded mode.
# The peer answers handshakes and drops the packets inside them.
# Stop wg-peer.exe to exercise the kill switch. The window shows
# "Waiting for VPN" once the last handshake is 180 seconds old.
$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $MyInvocation.MyCommand.Path
$Dir = Join-Path $Root 'wireguard-test'
New-Item -ItemType Directory -Force -Path $Dir | Out-Null
$Conf = Join-Path $Dir 'client.conf'
$Log = Join-Path $Dir 'peer.log'
if (Test-Path $Log) { Remove-Item $Log -Force }

Write-Host 'Building the loopback peer'
cargo build -p underpass-plugin-wireguard --example wg-peer
if ($LASTEXITCODE -ne 0) { throw "wg-peer build failed" }

$Peer = Join-Path $Root 'target\debug\examples\wg-peer.exe'
$running = Get-Process wg-peer -ErrorAction SilentlyContinue
if ($running) {
    Write-Host "Stopping the previous peer ($($running.Id -join ', '))"
    $running | Stop-Process -Force
}

$proc = Start-Process -FilePath $Peer -ArgumentList @('--conf', $Conf) `
    -RedirectStandardOutput $Log -WindowStyle Hidden -PassThru
Set-Content -Path (Join-Path $Dir 'peer.pid') -Value $proc.Id

$deadline = (Get-Date).AddSeconds(20)
$line = ''
do {
    Start-Sleep -Milliseconds 100
    if (Test-Path $Log) {
        $line = (Get-Content $Log -ErrorAction SilentlyContinue | Select-Object -First 1)
    }
} while ($line -notmatch '^listening ' -and (Get-Date) -lt $deadline)
if ($line -notmatch '^listening ') {
    throw "The peer did not start. See $Log"
}

$Exe = Get-ChildItem (Join-Path $Root 'dist\underpass-*-x86_64-pc-windows-msvc\underpass.exe') -ErrorAction SilentlyContinue |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1 -ExpandProperty FullName
if (-not $Exe) { throw "No release build in dist. Run .\build-release.ps1 -SkipChecks -AllowDirty" }
$Torrent = Join-Path $Root 'bbb.torrent'
Write-Host "Peer $line"
Write-Host "Starting Underpass against $Conf"
Start-Process -FilePath $Exe -ArgumentList @('--wireguard-conf', $Conf, $Torrent)
Write-Host "Peer pid $($proc.Id). Stop it with: Stop-Process -Id $($proc.Id)"
