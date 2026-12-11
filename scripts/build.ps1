# Build a release installer. Output goes to apps\desktop\src-tauri\target\release\bundle.
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    Write-Host "Building fs-engine (release)..." -ForegroundColor Cyan
    cargo build --release -p fs-engine
    if ($LASTEXITCODE -ne 0) { throw "engine build failed" }

    Copy-Item "target\release\fs-engine.exe" "apps\desktop\src-tauri\fs-engine.exe" -Force

    Push-Location "apps\desktop"
    try {
        if (-not (Test-Path "node_modules")) {
            npm install
        }
        npm run tauri build
    }
    finally { Pop-Location }
}
finally { Pop-Location }
