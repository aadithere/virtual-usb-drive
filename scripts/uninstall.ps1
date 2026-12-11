# Remove Virtual USB Drive from this PC, including a half-done install.
# Use it when the app will not install, or when you want a clean slate before
# you install again.
#
# Run in PowerShell as administrator:
#   powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\uninstall.ps1
#
# WinFsp is left in place. Remove it yourself from "Apps & features" if you
# want it gone too.

param(
    [switch]$KeepUserData
)

$ErrorActionPreference = "Continue"

function Step($text) { Write-Host "== $text" -ForegroundColor Cyan }
function Note($text) { Write-Host "   $text" }
function Warn($text) { Write-Host "   $text" -ForegroundColor Yellow }

$isAdmin = ([Security.Principal.WindowsPrincipal] `
    [Security.Principal.WindowsIdentity]::GetCurrent()
).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $isAdmin) {
    Warn "Not running as administrator. Program Files and machine registry keys may not be removed."
}

# 1. Stop the app and the engine, so no file is locked.
Step "Stopping the app"
foreach ($name in @("virtual-usb-drive", "fs-engine")) {
    $procs = Get-Process -Name $name -ErrorAction SilentlyContinue
    if ($procs) {
        $procs | ForEach-Object {
            try { $_.Kill(); Note "stopped $($_.ProcessName) (pid $($_.Id))" }
            catch { Warn "could not stop $($_.ProcessName): $($_.Exception.Message)" }
        }
    } else {
        Note "not running: $name"
    }
}
Start-Sleep -Milliseconds 700

# 2. Run the vendor uninstaller, if this PC has one.
Step "Running the vendor uninstaller"
$roots = @(
    (Join-Path $env:ProgramFiles "Virtual USB Drive"),
    (Join-Path ${env:ProgramFiles(x86)} "Virtual USB Drive")
) | Where-Object { $_ -and (Test-Path $_) }

$ranUninstaller = $false
foreach ($dir in $roots) {
    $un = Join-Path $dir "uninstall.exe"
    $msiUn = Join-Path $dir "uninstall.msi"
    if (Test-Path $un) {
        Note "running $un /S"
        Start-Process -FilePath $un -ArgumentList "/S" -Wait
        $ranUninstaller = $true
    } elseif (Test-Path $msiUn) {
        Note "running msiexec /x on $msiUn"
        Start-Process -FilePath "msiexec.exe" -ArgumentList @("/x", "`"$msiUn`"", "/qn", "/norestart") -Wait
        $ranUninstaller = $true
    }
}
if (-not $ranUninstaller) { Note "no uninstaller found, removing files directly" }
Start-Sleep -Seconds 2

# 3. Remove leftover program files.
Step "Removing program files"
foreach ($dir in $roots) {
    if (Test-Path $dir) {
        try { Remove-Item -LiteralPath $dir -Recurse -Force -ErrorAction Stop; Note "removed $dir" }
        catch { Warn "could not remove $dir : $($_.Exception.Message)" }
    } else {
        Note "not present: $dir"
    }
}

# 4. Remove shortcuts.
Step "Removing shortcuts"
$shortcuts = @(
    (Join-Path ([Environment]::GetFolderPath("StartMenu")) "Programs\Virtual USB Drive.lnk"),
    (Join-Path [Environment]::GetFolderPath("CommonStartMenu") "Programs\Virtual USB Drive.lnk"),
    (Join-Path ([Environment]::GetFolderPath("Desktop")) "Virtual USB Drive.lnk"),
    (Join-Path ([Environment]::GetFolderPath("CommonDesktopDirectory")) "Virtual USB Drive.lnk"),
    (Join-Path ([Environment]::GetFolderPath("Programs")) "Virtual USB Drive.lnk")
)
foreach ($s in $shortcuts) {
    if ($s -and (Test-Path $s)) {
        try { Remove-Item -LiteralPath $s -Force -ErrorAction Stop; Note "removed $s" }
        catch { Warn "could not remove $s" }
    }
}

# 5. Remove "Add or remove programs" entries.
Step "Removing registry entries"
$uninstallKeys = @(
    "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*",
    "HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*",
    "HKCU:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*"
)
$found = 0
foreach ($pattern in $uninstallKeys) {
    Get-ItemProperty -Path $pattern -ErrorAction SilentlyContinue | ForEach-Object {
        $label = "$($_.DisplayName) $($_.Publisher)"
        if ($label -match "Virtual USB Drive" -or $label -match "virtualusb") {
            $found++
            try { Remove-Item -LiteralPath $_.PSPath -Recurse -Force -ErrorAction Stop; Note "removed entry $($_.DisplayName)" }
            catch { Warn "could not remove entry $($_.DisplayName)" }
        }
    }
}
if ($found -eq 0) { Note "no entries found" }

# 6. Remove user data (drive cache, index, config, pairing code).
Step "Removing user data"
$dataDirs = @(
    (Join-Path $env:APPDATA "VirtualUSBDrive"),
    (Join-Path $env:LOCALAPPDATA "VirtualUSBDrive"),
    (Join-Path $env:LOCALAPPDATA "dev.virtualusb.drive"),
    (Join-Path $env:APPDATA "dev.virtualusb.drive")
)
if ($KeepUserData) {
    Note "kept on purpose (-KeepUserData)"
} else {
    foreach ($d in $dataDirs) {
        if (Test-Path $d) {
            try { Remove-Item -LiteralPath $d -Recurse -Force -ErrorAction Stop; Note "removed $d" }
            catch { Warn "could not remove $d : $($_.Exception.Message)" }
        }
    }
}

# 7. Remove the firewall rules the app asked Windows to add.
Step "Removing firewall rules"
Get-NetFirewallApplicationFilter -ErrorAction SilentlyContinue | Where-Object {
    $_.Program -and $_.Program -match "Virtual USB Drive|virtual-usb-drive|fs-engine"
} | ForEach-Object {
    $rule = $_ | Get-NetFirewallRule -ErrorAction SilentlyContinue
    if ($rule) {
        try { Remove-NetFirewallRule -Name $rule.Name -ErrorAction Stop; Note "removed rule $($rule.DisplayName)" }
        catch { Warn "could not remove rule $($rule.DisplayName)" }
    }
}

Write-Host ""
Write-Host "Done. WinFsp was not touched." -ForegroundColor Green
Write-Host "If a drive letter is still mounted, restart the PC once."
