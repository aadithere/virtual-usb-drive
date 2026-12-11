@echo off
:: ===========================================================================
::  Virtual USB Drive - clean install for one PC
::
::  This one file does all of this, in order:
::    1. stops the app and the filesystem engine
::    2. removes Virtual USB Drive, its settings, cache and firewall rules
::    3. removes WinFsp
::    4. downloads and installs WinFsp again
::    5. downloads and installs the newest Virtual USB Drive
::    6. starts the app
::
::  Double-click it. It asks for administrator rights by itself.
::  It needs internet access, or the two installers next to this file:
::    winfsp-*.msi  and  Virtual-USB-Drive_*-x64-setup.exe
::
::  To run it with no questions:  set VUSD_AUTO=1  then run it.
:: ===========================================================================
setlocal EnableExtensions DisableDelayedExpansion
title Virtual USB Drive - clean install

net session >nul 2>&1
if errorlevel 1 (
    echo Asking for administrator rights...
    powershell -NoProfile -Command "Start-Process -FilePath '%~f0' -Verb RunAs" >nul 2>&1
    exit /b
)

cd /d "%~dp0"
set "VUSD_SELF=%~f0"
set "VUSD_HOME=%~dp0"
set "VUSD_PS=%TEMP%\vusd-repair-%RANDOM%%RANDOM%.ps1"

powershell -NoProfile -ExecutionPolicy Bypass -Command "$t=[IO.File]::ReadAllText($env:VUSD_SELF); $m='::#PS' + '-BEGIN'; $i=$t.LastIndexOf($m); if($i -lt 0){exit 9}; [IO.File]::WriteAllText($env:VUSD_PS, $t.Substring($i+$m.Length), (New-Object Text.UTF8Encoding($true)))"
if errorlevel 1 (
    echo Could not prepare the repair script.
    pause
    exit /b 1
)

powershell -NoProfile -ExecutionPolicy Bypass -File "%VUSD_PS%"
set "VUSD_RC=%ERRORLEVEL%"
del /q "%VUSD_PS%" >nul 2>&1

echo.
if "%VUSD_RC%"=="0" (
    echo Repair finished without errors.
) else (
    echo Repair finished with problems. Read the red lines above.
)
echo.
if not "%VUSD_AUTO%"=="1" pause
exit /b %VUSD_RC%

::#PS-BEGIN
# ---------------------------------------------------------------------------
#  The part below is PowerShell. The batch file above extracts and runs it.
# ---------------------------------------------------------------------------
$ErrorActionPreference = 'Continue'
$ProgressPreference = 'SilentlyContinue'
try { [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12 } catch { }

$script:problems = 0
function Say($t)  { Write-Host ''; Write-Host "=== $t" -ForegroundColor Cyan }
function Ok($t)   { Write-Host "  ok: $t" -ForegroundColor Green }
function Warn($t) { Write-Host "  note: $t" -ForegroundColor Yellow }
function Bad($t)  { Write-Host "  FAILED: $t" -ForegroundColor Red; $script:problems++ }

$appTitle = 'Virtual USB Drive'
$appDirs   = @(
    (Join-Path $env:ProgramFiles 'Virtual USB Drive'),
    (Join-Path ${env:ProgramFiles(x86)} 'Virtual USB Drive')
) | Where-Object { $_ }
$dataDirs  = @(
    (Join-Path $env:APPDATA 'VirtualUSBDrive'),
    (Join-Path $env:LOCALAPPDATA 'VirtualUSBDrive'),
    (Join-Path $env:APPDATA 'dev.virtualusb.drive'),
    (Join-Path $env:LOCALAPPDATA 'dev.virtualusb.drive')
)
$work = Join-Path $env:TEMP 'vusd-repair'
New-Item -ItemType Directory -Path $work -Force | Out-Null

# --- 0. check and confirm ------------------------------------------------
if (-not [Environment]::Is64BitOperatingSystem) {
    Bad 'This app needs 64-bit Windows 10 or 11.'
    exit 1
}

Write-Host ''
Write-Host "Virtual USB Drive - clean install" -ForegroundColor White
Write-Host 'This PC will lose the app, its settings, its cache and WinFsp.'
Write-Host 'Then both are installed again, newest version.'
if ($env:VUSD_AUTO -ne '1') {
    $answer = Read-Host 'Continue? [Y/n]'
    if ($answer -match '^\s*(n|no)\s*$') { Write-Host 'Nothing changed.'; exit 1 }
}

# --- 1. stop the app ------------------------------------------------------
Say 'Stopping the app'
$stopped = 0
foreach ($name in @('virtual-usb-drive', 'fs-engine')) {
    foreach ($p in (Get-Process -Name $name -ErrorAction SilentlyContinue)) {
        try { $p.Kill(); $stopped++ } catch { }
    }
}
Start-Sleep -Milliseconds 800
Ok "$stopped process(es) stopped"

# --- 2. remove the app ----------------------------------------------------
Say "Removing $appTitle"
$removedByUninstaller = $false
foreach ($dir in $appDirs) {
    $un = Join-Path $dir 'uninstall.exe'
    if (Test-Path -LiteralPath $un) {
        Warn "running $un /S"
        Start-Process -FilePath $un -ArgumentList '/S' -Wait
        $removedByUninstaller = $true
    }
}
if (-not $removedByUninstaller) {
    $keys = @(
        'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*'
    )
    foreach ($p in (Get-ItemProperty -Path $keys -ErrorAction SilentlyContinue |
                    Where-Object { $_.DisplayName -like '*Virtual USB Drive*' })) {
        $code = [regex]::Match([string]$p.PSChildName, '\{[0-9A-Fa-f-]{36}\}').Value
        if (-not $code) { $code = [regex]::Match([string]$p.UninstallString, '\{[0-9A-Fa-f-]{36}\}').Value }
        if ($code) {
            Warn "running msiexec /x $code /qn"
            Start-Process msiexec.exe -ArgumentList @('/x', $code, '/qn', '/norestart') -Wait
        }
    }
}
Start-Sleep -Seconds 2

foreach ($dir in $appDirs) {
    if (Test-Path -LiteralPath $dir) {
        try { Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction Stop; Ok "removed $dir" }
        catch { Bad "could not remove $dir : $($_.Exception.Message)" }
    }
}

# Shortcuts.
$links = @(
    (Join-Path ([Environment]::GetFolderPath('StartMenu')) 'Programs\Virtual USB Drive.lnk'),
    (Join-Path ([Environment]::GetFolderPath('CommonStartMenu')) 'Programs\Virtual USB Drive.lnk'),
    (Join-Path ([Environment]::GetFolderPath('Desktop')) 'Virtual USB Drive.lnk'),
    (Join-Path ([Environment]::GetFolderPath('CommonDesktopDirectory')) 'Virtual USB Drive.lnk')
) | Where-Object { $_ }
foreach ($l in $links) {
    if (Test-Path -LiteralPath $l) { Remove-Item -LiteralPath $l -Force -ErrorAction SilentlyContinue }
}

# "Add or remove programs" entries.
$uninstallKeys = @(
    'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
    'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*',
    'HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*'
)
foreach ($entry in (Get-ItemProperty -Path $uninstallKeys -ErrorAction SilentlyContinue)) {
    if ("$($entry.DisplayName)" -like '*Virtual USB Drive*') {
        try { Remove-Item -LiteralPath $entry.PSPath -Recurse -Force -ErrorAction Stop; Ok "removed entry $($entry.DisplayName)" }
        catch { Warn "could not remove entry $($entry.DisplayName)" }
    }
}

# Settings, cache and the local index.
foreach ($d in $dataDirs) {
    if (Test-Path -LiteralPath $d) {
        try { Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction Stop; Ok "removed $d" }
        catch { Warn "could not remove $d (in use?)" }
    }
}

# Firewall rules.
try {
    foreach ($f in (Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue |
                    Where-Object { $_.Program -match 'Virtual USB Drive|virtual-usb-drive|fs-engine' })) {
        $rule = Get-NetFirewallRule -AssociatedNetFirewallApplicationFilter $f -ErrorAction SilentlyContinue
        if ($rule) { Remove-NetFirewallRule -Name $rule.Name -ErrorAction SilentlyContinue }
    }
    Ok 'firewall rules cleared'
} catch { Warn "firewall rules were not cleared: $($_.Exception.Message)" }

# --- 3. remove WinFsp -----------------------------------------------------
Say 'Removing WinFsp'
$winfspKeys = @(
    'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*',
    'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*'
)
$winfspCodes = @()
foreach ($entry in (Get-ItemProperty -Path $winfspKeys -ErrorAction SilentlyContinue |
                    Where-Object { $_.DisplayName -like 'WinFsp*' })) {
    $code = [regex]::Match([string]$entry.UninstallString, '\{[0-9A-Fa-f-]{36}\}').Value
    if (-not $code) { $code = [regex]::Match([string]$entry.PSChildName, '\{[0-9A-Fa-f-]{36}\}').Value }
    if ($code) { $winfspCodes += $code; Warn "$($entry.DisplayName) -> $code" }
}
if ($winfspCodes.Count -eq 0) {
    Warn 'WinFsp is not installed, so there is nothing to remove'
} else {
    foreach ($code in ($winfspCodes | Select-Object -Unique)) {
        $proc = Start-Process msiexec.exe -ArgumentList @('/x', $code, '/qn', '/norestart') -Wait -PassThru
        Ok "msiexec /x $code returned $($proc.ExitCode)"
    }
    Start-Sleep -Seconds 3
    $left = @(
        (Join-Path $env:ProgramFiles 'WinFsp'),
        (Join-Path ${env:ProgramFiles(x86)} 'WinFsp')
    ) | Where-Object { $_ -and (Test-Path -LiteralPath $_) }
    if ($left) { Warn "WinFsp folder is still there: $($left -join ', ')" } else { Ok 'WinFsp removed' }
}

# --- 4. install WinFsp again ---------------------------------------------
Say 'Installing WinFsp'
$winfspMsi = $null
$localMsi = Get-ChildItem -LiteralPath $env:VUSD_HOME -Filter 'winfsp*.msi' -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
if ($localMsi) {
    $winfspMsi = $localMsi.FullName
    Warn "using the local file $winfspMsi"
} else {
    $winfspMsi = Join-Path $work 'winfsp.msi'
    $urls = @()
    try {
        $rel = Invoke-RestMethod -Uri 'https://api.github.com/repos/winfsp/winfsp/releases/latest' -UseBasicParsing -TimeoutSec 30
        $urls += @($rel.assets | Where-Object { $_.name -like '*.msi' -and $_.name -notlike '*arm64*' } |
                   Sort-Object name -Descending | Select-Object -First 1 -ExpandProperty browser_download_url)
    } catch { Warn "winfsp.dev lookup failed: $($_.Exception.Message)" }
    if (-not $urls) { $urls = @('https://github.com/winfsp/winfsp/releases/download/v2.2/winfsp-2.2.26323.msi') }
    foreach ($u in $urls) {
        if (-not $u) { continue }
        Warn "downloading $u"
        try {
            Invoke-WebRequest -Uri $u -OutFile $winfspMsi -UseBasicParsing -TimeoutSec 300
            if ((Get-Item $winfspMsi).Length -gt 500000) { Ok 'downloaded WinFsp'; break }
        } catch { Warn "download failed: $($_.Exception.Message)"; $winfspMsi = $null }
    }
}

if (-not $winfspMsi -or -not (Test-Path -LiteralPath $winfspMsi)) {
    Bad 'No WinFsp installer. Put winfsp-*.msi next to this .bat and run it again.'
} else {
    $p = Start-Process msiexec.exe -ArgumentList @('/i', "`"$winfspMsi`"", '/qn', '/norestart') -Wait -PassThru
    if ($p.ExitCode -eq 0 -or $p.ExitCode -eq 3010) { Ok "WinFsp installer returned $($p.ExitCode)" }
    else { Bad "WinFsp installer returned $($p.ExitCode)" }
    $dll = Join-Path ${env:ProgramFiles(x86)} 'WinFsp\bin\winfsp-x64.dll'
    if (Test-Path -LiteralPath $dll) { Ok 'WinFsp is installed' }
    else {
        $dll2 = Join-Path $env:ProgramFiles 'WinFsp\bin\winfsp-x64.dll'
        if (Test-Path -LiteralPath $dll2) { Ok 'WinFsp is installed' } else { Bad 'WinFsp files are missing after the install' }
    }
}

# --- 5. install the app again --------------------------------------------
Say "Installing $appTitle"
$setup = $null
$localExe = Get-ChildItem -LiteralPath $env:VUSD_HOME -Filter '*setup.exe' -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -like '*Virtual*USB*' } |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
if ($localExe) {
    $setup = $localExe.FullName
    Warn "using the local file $setup"
} else {
    $setup = Join-Path $work 'virtual-usb-drive-setup.exe'
    try {
        $rel = Invoke-RestMethod -Uri 'https://api.github.com/repos/aadithere/virtual-usb-drive/releases/latest' -UseBasicParsing -TimeoutSec 30
        $asset = $rel.assets | Where-Object { $_.name -like '*setup.exe' } | Select-Object -First 1
        if (-not $asset) { throw 'the newest release has no setup file' }
        Warn "downloading $($asset.name) ($([math]::Round($asset.size / 1MB, 2)) MB)"
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $setup -UseBasicParsing -TimeoutSec 600
        Ok "downloaded version $($rel.tag_name)"
    } catch {
        Bad "could not download the app: $($_.Exception.Message)"
        $setup = $null
    }
}

if (-not $setup -or -not (Test-Path -LiteralPath $setup)) {
    Bad 'No app installer. Put Virtual-USB-Drive_*-x64-setup.exe next to this .bat and run it again.'
} else {
    $p = Start-Process -FilePath $setup -ArgumentList '/S' -Wait -PassThru
    Start-Sleep -Seconds 3
    $exe = Join-Path $env:ProgramFiles 'Virtual USB Drive\virtual-usb-drive.exe'
    if (Test-Path -LiteralPath $exe) {
        $ver = (Get-Item $exe).VersionInfo.FileVersion
        Ok "$appTitle $ver installed"
    } else {
        Bad "$appTitle is not in Program Files after the install"
    }
}

# --- 6. start it ----------------------------------------------------------
Say 'Starting the app'
$exe = Join-Path $env:ProgramFiles 'Virtual USB Drive\virtual-usb-drive.exe'
if (Test-Path -LiteralPath $exe) {
    # Start it through Explorer, which runs it as the normal user. Do not use
    # Start-Process here: this window is elevated, and a drive that an elevated
    # app mounts is not visible to normal programs.
    & explorer.exe "`"$exe`""
    Start-Sleep -Seconds 8
    $app = Get-Process -Name 'virtual-usb-drive' -ErrorAction SilentlyContinue
    $eng = Get-Process -Name 'fs-engine' -ErrorAction SilentlyContinue
    if ($app) { Ok "app is running (pid $($app.Id -join ', '))" } else { Bad 'the app did not stay open' }
    if ($eng) { Ok "engine is running (pid $($eng.Id -join ', '))" } else { Warn 'the engine is not running; open the app and check the first screen' }
    $runtime = Join-Path $env:APPDATA 'VirtualUSBDrive\VirtualUSBDrive\data\engine-runtime.json'
    if (Test-Path -LiteralPath $runtime) {
        try { Ok "engine reports version $((Get-Content $runtime -Raw | ConvertFrom-Json).version)" } catch { }
    }
} else {
    Bad 'the app is not installed, so it cannot start'
}

# --- summary --------------------------------------------------------------
Say 'Summary'
$winfspVer = (Get-Item (Join-Path ${env:ProgramFiles(x86)} 'WinFsp\bin\winfsp-x64.dll') -ErrorAction SilentlyContinue).VersionInfo.ProductVersion
if ($winfspVer) { Write-Host "  WinFsp: $winfspVer" }
$appVer = (Get-Item (Join-Path $env:ProgramFiles 'Virtual USB Drive\virtual-usb-drive.exe') -ErrorAction SilentlyContinue).VersionInfo.FileVersion
if ($appVer) { Write-Host "  $appTitle : $appVer" }
if ($script:problems -eq 0) {
    Write-Host ''
    Write-Host 'All steps worked.' -ForegroundColor Green
    Write-Host 'Restart the PC once if a drive letter refuses to mount.'
    exit 0
}
Write-Host ''
Write-Host "$($script:problems) step(s) had problems. See the red lines above." -ForegroundColor Red
exit 1
