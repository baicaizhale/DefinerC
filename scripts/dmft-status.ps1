<#
.SYNOPSIS
    Shows whether the DefinerC device MFT is installed and what it is doing.
    Read-only: no administrator rights needed.
#>

$CLSID = '{20195221-D3E8-4105-9AAB-877ABFEF000E}'
$IFACE_CLASS = '{e5323777-f976-4f5b-9b55-b94699c46e44}'
$DataDir = Join-Path $env:ProgramData 'DefinerC'
$BackupFile = Join-Path $DataDir 'dmft-install.json'
$LogFile = Join-Path $DataDir 'dmft.log'
$Tail = if ($args.Count -gt 0) { [int]$args[0] } else { 25 }

$hklm = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)

Write-Host '=== DefinerC device MFT status ===' -ForegroundColor Cyan

$inproc = $hklm.OpenSubKey("SOFTWARE\Classes\CLSID\$CLSID\InprocServer32", $false)
if ($inproc) {
    $dll = [string]$inproc.GetValue('')
    $exists = Test-Path -LiteralPath $dll -PathType Leaf
    Write-Host ("COM class : registered, DLL = {0} ({1})" -f $dll, $(if ($exists) { 'present' } else { 'MISSING' }))
    $inproc.Close()
} else {
    Write-Host 'COM class : not registered'
}

if (Test-Path -LiteralPath $BackupFile) {
    $backup = Get-Content -LiteralPath $BackupFile -Raw | ConvertFrom-Json
    Write-Host ("Install    : {0}, cameras in backup: {1}" -f $backup.installedAt, @($backup.devices).Count)
} else {
    Write-Host 'Install    : no backup file (not installed, or installed by hand)'
}

Write-Host ''
Write-Host 'Cameras (present):'
$devices = @(Get-CimInstance Win32_PnPEntity -Filter "PNPClass='Camera' OR PNPClass='Image'" | Where-Object { $_.Present })
if ($devices.Count -eq 0) { Write-Host '  (none)' }
foreach ($device in $devices) {
    $pattern = '##?#' + ([string]$device.DeviceID).Replace([string][char]92, '#') + '#*'
    $root = $hklm.OpenSubKey("SYSTEM\CurrentControlSet\Control\DeviceClasses\$IFACE_CLASS", $false)
    $interfaces = @()
    if ($root) { $interfaces = @($root.GetSubKeyNames() | Where-Object { $_ -like $pattern }) }
    $state = 'no camera interface'
    foreach ($interface in $interfaces) {
        $parameters = $root.OpenSubKey("$interface\#GLOBAL\Device Parameters", $false)
        if (-not $parameters) { continue }
        $chain = @()
        if ($parameters.GetValueNames() -contains 'CameraDeviceMftCLSIDChain') { $chain = @($parameters.GetValue('CameraDeviceMftCLSIDChain')) }
        $legacy = if ($parameters.GetValueNames() -contains 'CameraDeviceMftClsid') { [string]$parameters.GetValue('CameraDeviceMftClsid') } else { '' }
        $platform = if ($parameters.GetValueNames() -contains 'EnablePlatformDmft') { [int]$parameters.GetValue('EnablePlatformDmft') } else { 0 }
        $parameters.Close()
        $state = if ($chain -contains $CLSID) { 'PROTECTED' } elseif ($chain.Count -gt 0 -or $legacy) { 'not protected (other DMFT chain)' } else { 'not protected' }
        Write-Host ("  [{0}] {1}" -f $state, $device.Name)
        if ($chain.Count -gt 0) { Write-Host ("      chain: {0}" -f ($chain -join ' -> ')) }
        if ($legacy) { Write-Host "      legacy CameraDeviceMftClsid: $legacy" }
        if ($platform) { Write-Host '      Platform DMFT enabled' }
    }
    if ($root) { $root.Close() }
    if ($state -eq 'no camera interface') { Write-Host ("  [?] {0} (no camera interface)" -f $device.Name) }
}

$service = Get-Service -Name FrameServer -ErrorAction SilentlyContinue
if ($service) { Write-Host ("`nFrame Server service: {0}" -f $service.Status) }
$monitors = @(Get-Process -Name FrameServerMonitor -ErrorAction SilentlyContinue)
Write-Host ("Frame Server Monitor processes: {0}" -f $monitors.Count)

Write-Host ''
if (Test-Path -LiteralPath $LogFile) {
    Write-Host "Last $Tail lines of $LogFile :" -ForegroundColor Cyan
    Get-Content -LiteralPath $LogFile -Tail $Tail | ForEach-Object { Write-Host "  $_" }
} else {
    Write-Host "No log yet ($LogFile). It appears the first time a camera is opened with the MFT installed."
}
$hklm.Close()
