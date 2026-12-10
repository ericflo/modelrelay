# ModelRelay — Install modelrelay-worker as a Windows Service
#
# Prerequisites:
#   - Download modelrelay-worker-windows-amd64.exe from a GitHub release
#   - Place it somewhere permanent (e.g. C:\ModelRelay\modelrelay-worker.exe)
#   - Install NSSM (https://nssm.cc) or WinSW — modelrelay-worker is a standard
#     console executable rather than a native Win32 SCM service binary, so a
#     service wrapper such as NSSM is required to avoid SCM Error 1053 on start.
#   - Run this script as Administrator
#
# Usage:
#   .\install-windows-service-worker.ps1
#
# The script installs a Windows Service named "ModelRelayWorker" via NSSM that
# starts automatically on boot. After installation, configure your environment
# variables (PROXY_URL, MODELRELAY_API_KEY, BACKEND_URL, MODELS) and start the
# service. MODELRELAY_API_KEY is an API key of your account, from the
# dashboard's API Keys tab.
#
# To run multiple workers on the same machine, copy this script, change
# $ServiceName to something unique (e.g. "ModelRelayWorkerGPU1"), and set
# different WORKER_NAME / BACKEND_URL / MODELS for each instance.

#Requires -RunAsAdministrator
Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# ---------------------------------------------------------------------------
# Configuration — adjust these paths and arguments to match your setup.
# ---------------------------------------------------------------------------

# Path to the modelrelay-worker binary.
$BinaryPath = "C:\ModelRelay\modelrelay-worker.exe"

# Service display name and description. Change $ServiceName if you run
# multiple worker instances on the same machine.
$ServiceName = "ModelRelayWorker"
$DisplayName = "ModelRelay Worker"
$Description = "ModelRelay worker daemon — connects to the proxy and forwards requests to a local model server."

# Command-line arguments. Models are required; everything else can come from
# environment variables. Example:
#   $Arguments = "--models llama3-8b,codellama-13b --max-concurrency 2"
$Arguments = "--models *"

# ---------------------------------------------------------------------------
# Install
# ---------------------------------------------------------------------------

if (-not (Test-Path $BinaryPath)) {
    Write-Error "Binary not found at $BinaryPath — download it from https://github.com/ericflo/modelrelay/releases"
}

$Nssm = Get-Command nssm -ErrorAction SilentlyContinue
if (-not $Nssm) {
    Write-Error "NSSM is required to run modelrelay-worker as a Windows Service (avoids SCM Error 1053). Install via 'winget install NSSM.NSSM' or https://nssm.cc and re-run."
}

Write-Host "Creating service '$ServiceName' via NSSM..." -ForegroundColor Cyan

if ($Arguments) {
    & $Nssm.Source install $ServiceName $BinaryPath $Arguments
} else {
    & $Nssm.Source install $ServiceName $BinaryPath
}

if ($LASTEXITCODE -ne 0) {
    Write-Error "Failed to create service (exit code $LASTEXITCODE). Is it already installed?"
}

& $Nssm.Source set $ServiceName DisplayName $DisplayName | Out-Null
& $Nssm.Source set $ServiceName Description $Description | Out-Null
& $Nssm.Source set $ServiceName Start SERVICE_AUTO_START | Out-Null

Write-Host ""
Write-Host "Service installed successfully." -ForegroundColor Green
Write-Host ""
Write-Host "Next steps:" -ForegroundColor Yellow
Write-Host "  1. Set required environment variables for the service:"
Write-Host ""
Write-Host "     # System-wide env vars (persist across reboots):"
Write-Host '     [Environment]::SetEnvironmentVariable("PROXY_URL", "http://your-proxy:8080", "Machine")'
Write-Host '     [Environment]::SetEnvironmentVariable("MODELRELAY_API_KEY", "mr_live_...", "Machine")'
Write-Host '     [Environment]::SetEnvironmentVariable("BACKEND_URL", "http://localhost:8000", "Machine")'
Write-Host '     [Environment]::SetEnvironmentVariable("WORKER_NAME", "gpu-box-1", "Machine")'
Write-Host ""
Write-Host "  2. Start the service:"
Write-Host "     Start-Service $ServiceName"
Write-Host ""
Write-Host "  3. Verify it is running:"
Write-Host "     Get-Service $ServiceName"
Write-Host ""
Write-Host "  4. Confirm it registered with the proxy, with the same API key:"
Write-Host '     curl.exe -H "Authorization: Bearer mr_live_..." http://your-proxy:8080/v1/models'
Write-Host ""

# ---------------------------------------------------------------------------
# Uninstall — uncomment the lines below to remove the service instead.
# ---------------------------------------------------------------------------
# Write-Host "Stopping and removing service '$ServiceName'..." -ForegroundColor Cyan
# Stop-Service $ServiceName -ErrorAction SilentlyContinue
# sc.exe delete $ServiceName
# Write-Host "Service removed." -ForegroundColor Green
