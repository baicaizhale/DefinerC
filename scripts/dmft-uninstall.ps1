<#
.SYNOPSIS
    Removes the DefinerC device MFT and restores the camera configuration
    exactly as it was before dmft-install.ps1 ran.

.DESCRIPTION
    Must be run with administrator rights.
    Restores the chains recorded in the backup, then sweeps every camera chain
    for our CLSID (covering cameras plugged in after installation) and removes
    the legacy singular value as well. User settings and logs are kept.
.PARAMETER NoRestart
    Do not restart the camera frame server.
#>
param(
    [switch]$NoRestart
)

$ErrorActionPreference = 'Stop'

$CLSID = '{20195221-D3E8-4105-9AAB-877ABFEF000E}'
$IFACE_CLASS = '{e5323777-f976-4f5b-9b55-b94699c46e44}'
$DataDir = Join-Path $env:ProgramData 'DefinerC'
$BackupFile = Join-Path $DataDir 'dmft-install.json'

function Fail([string]$message) {
    Write-Host "ERROR: $message" -ForegroundColor Red
    exit 1
}

$identity = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = New-Object Security.Principal.WindowsPrincipal($identity)
if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
    Fail 'Administrator rights are required. Right-click the launcher and choose "Run as administrator".'
}

$hklm = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
$restored = 0
$softwareKeys = New-Object System.Collections.ArrayList

if (Test-Path -LiteralPath $BackupFile) {
    $backup = Get-Content -LiteralPath $BackupFile -Raw | ConvertFrom-Json
    foreach ($record in @($backup.devices)) {
        $path = "SYSTEM\CurrentControlSet\Control\DeviceClasses\$IFACE_CLASS\$($record.interface)\#GLOBAL\Device Parameters"
        $parameters = $hklm.OpenSubKey($path, $true)
        if (-not $parameters) { continue }
        if ($record.hadChain) {
            $kind = [Microsoft.Win32.RegistryValueKind]::$($record.chainKind)
            $parameters.SetValue('CameraDeviceMftCLSIDChain', [string[]]@($record.chainValue), $kind)
            Write-Host "RESTORED chain on $($record.device)"
        } else {
            $parameters.DeleteValue('CameraDeviceMftCLSIDChain', $false)
            Write-Host "REMOVED  chain on $($record.device)"
        }
        $parameters.Close()
        if ($record.softwareKey) { [void]$softwareKeys.Add($record.softwareKey) }
        $restored++
    }
} else {
    Write-Host 'No backup file: removing DefinerC from every camera chain instead.' -ForegroundColor Yellow
}

# Always sweep every camera interface as well: a camera plugged in after
# installation (or a -Force run) is not necessarily in the backup.
$classRoot = $hklm.OpenSubKey("SYSTEM\CurrentControlSet\Control\DeviceClasses\$IFACE_CLASS", $true)
if ($classRoot) {
    foreach ($interface in $classRoot.GetSubKeyNames()) {
        $parameters = $classRoot.OpenSubKey("$interface\#GLOBAL\Device Parameters", $true)
        if (-not $parameters) { continue }
        $changed = $false
        foreach ($valueName in @('CameraDeviceMftCLSIDChain', 'CameraDeviceMftClsid')) {
            if ($parameters.GetValueNames() -notcontains $valueName) { continue }
            $raw = $parameters.GetValue($valueName)
            $chain = @($raw | Where-Object { $_ })
            if ($chain -notcontains $CLSID) { continue }
            $rest = @($chain | Where-Object { $_ -ne $CLSID -and $_.Trim() })
            if ($rest.Count -gt 0) {
                $parameters.SetValue('CameraDeviceMftCLSIDChain', [string[]]$rest, [Microsoft.Win32.RegistryValueKind]::MultiString)
            } else {
                $parameters.DeleteValue('CameraDeviceMftCLSIDChain', $false)
            }
            if ($valueName -ne 'CameraDeviceMftCLSIDChain') {
                $parameters.DeleteValue($valueName, $false)
            }
            $changed = $true
        }
        if ($changed) { $restored++ }
        $parameters.Close()
    }
    $classRoot.Close()
}

# New-style per-device COM registration: scan every device class for ours.
$classRoot = $hklm.OpenSubKey('SYSTEM\CurrentControlSet\Control\Class', $true)
if ($classRoot) {
    foreach ($sub in $classRoot.GetSubKeyNames()) {
        if ($sub -notmatch '^\{[0-9a-fA-F-]+\}\\\d{4}$') { continue }
        $candidate = "SYSTEM\CurrentControlSet\Control\Class\$sub"
        if ($softwareKeys -notcontains $candidate) { [void]$softwareKeys.Add($candidate) }
    }
}
foreach ($softwareKey in $softwareKeys) {
    $parent = $hklm.OpenSubKey($softwareKey, $true)
    if (-not $parent) { continue }
    $classes = $parent.OpenSubKey('Classes\CLSID', $true)
    if ($classes -and ($classes.GetSubKeyNames() -contains $CLSID)) {
        $classes.DeleteSubKeyTree($CLSID, $false)
        Write-Host "REMOVED  COM class under $softwareKey"
    }
    if ($classes) { $classes.Close() }
    $parent.Close()
}

$classesRoot = $hklm.OpenSubKey('SOFTWARE\Classes\CLSID', $true)
$registeredDll = ''
if ($classesRoot) {
    $sub = $classesRoot.OpenSubKey("$CLSID\InprocServer32", $false)
    if ($sub) { $registeredDll = [string]$sub.GetValue('', ''); $sub.Close() }
    if ($classesRoot.GetSubKeyNames() -contains $CLSID) {
        $classesRoot.DeleteSubKeyTree($CLSID, $false)
        Write-Host 'REMOVED  global COM class'
    }
    $classesRoot.Close()
}
$hklm.Close()

$deployedDll = Join-Path $DataDir 'definerc_dmft.dll'
if ((Test-Path -LiteralPath $deployedDll) -and (($registeredDll -eq $deployedDll) -or -not $registeredDll)) {
    try {
        Remove-Item -LiteralPath $deployedDll -Force
        Write-Host "REMOVED  deployed DLL $deployedDll"
    } catch {
        Write-Host "Could not remove ${deployedDll}: $($_.Exception.Message)" -ForegroundColor Yellow
    }
}

if (Test-Path -LiteralPath $BackupFile) {
    Move-Item -LiteralPath $BackupFile -Destination ($BackupFile + ".removed-" + (Get-Date -Format 'yyyyMMdd-HHmmss')) -Force
}

if (-not $NoRestart) {
    $running = Get-Service -Name FrameServer -ErrorAction SilentlyContinue
    if ($running -and $running.Status -ne 'Stopped') {
        try { Stop-Service -Name FrameServer -Force -ErrorAction Stop; Write-Host 'Frame Server service stopped (it restarts on demand).' } catch { Write-Host "Could not stop the Frame Server service: $($_.Exception.Message)" -ForegroundColor Yellow }
    }
    $monitors = @(Get-Process -Name FrameServerMonitor -ErrorAction SilentlyContinue)
    if ($monitors.Count -gt 0) {
        $monitors | Stop-Process -Force -ErrorAction SilentlyContinue
        Write-Host "Frame Server Monitor restarted ($($monitors.Count) process)."
    }
}

Write-Host ''
Write-Host "Done. Cameras restored: $restored. DefinerC no longer touches any camera." -ForegroundColor Green
exit 0
