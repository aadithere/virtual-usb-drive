# Build a release installer. Output goes to apps\desktop\src-tauri\target\release\bundle.
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root
try {
    Write-Host "Building fs-engine (release)..." -ForegroundColor Cyan
    # Link the C runtime into the engine. Without this the engine imports
    # VCRUNTIME140.dll, and Windows PCs without the Visual C++ redistributable
    # fail to start it ("VCRUNTIME140.dll was not found").
    $env:RUSTFLAGS = "-C target-feature=+crt-static"
    try {
        cargo build --release -p fs-engine
        if ($LASTEXITCODE -ne 0) { throw "engine build failed" }
    }
    finally {
        Remove-Item Env:\RUSTFLAGS -ErrorAction SilentlyContinue
    }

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
