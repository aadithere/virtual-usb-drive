# Build the engine and start the desktop app in development mode.
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    Write-Host "Building fs-engine (debug)..." -ForegroundColor Cyan
    cargo build -p fs-engine
    if ($LASTEXITCODE -ne 0) { throw "engine build failed" }

    Copy-Item "target\debug\fs-engine.exe" "apps\desktop\src-tauri\fs-engine.exe" -Force

    Push-Location "apps\desktop"
    try {
        if (-not (Test-Path "node_modules")) {
            npm install
        }
        npm run tauri dev
    }
    finally { Pop-Location }
}
finally { Pop-Location }
