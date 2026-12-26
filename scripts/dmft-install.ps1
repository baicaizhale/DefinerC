<#
.SYNOPSIS
    Installs the DefinerC device MFT so that protected cameras show black
    for the configured delay at the start of each capture session, system wide,
    with no configuration in any application.

.DESCRIPTION
    Must be run with administrator rights (it writes HKLM). -DryRun only shows
    what would happen and needs no special rights.
    What it does:
      1. copies definerc_dmft.dll to %ProgramData%\DefinerC and grants
         the camera services read access (so the package can be moved or deleted)
      2. registers that copy as a COM class
      3. appends the class to the device MFT chain of every present camera
      4. backs up the previous chain values so dmft-uninstall.ps1 can restore
         them exactly (an existing backup is never overwritten by -Force)
      5. restarts the camera frame server so the change takes effect at once

.PARAMETER Dll
    Path of definerc_dmft.dll. Default: dist\dmft next to this script.

.PARAMETER WithPlatformDmft
    Keep Microsoft's Platform DMFT (face-based exposure/focus region) in the
    chain ahead of DefinerC for cameras that have it enabled.

.PARAMETER InboxOnly
    Only handle cameras that use the in-box USB video driver (usbvideo.sys).
    By default every present camera is handled.

.PARAMETER NoRestart
    Do not restart the frame server (the change then applies after every
    program has released the camera, or after a reboot).

.PARAMETER Force
    Re-run even if the backup file says DefinerC is already installed.

.PARAMETER DryRun
    Show what would be done without changing anything.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File dmft-install.ps1 -DryRun
#>
param(
    [string]$Dll = '',
    [switch]$WithPlatformDmft,
    [switch]$InboxOnly,
    [switch]$NoRestart,
    [switch]$Force,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'

$CLSID = '{20195221-D3E8-4105-9AAB-877ABFEF000E}'
$PDMFT = '{3D096DDE-8971-4AD5-98F9-C74F56492630}'
$IFACE_CLASS = '{e5323777-f976-4f5b-9b55-b94699c46e44}'   # KSCATEGORY_VIDEO_CAMERA
$FriendlyName = 'DefinerC Camera Guard'
$DataDir = Join-Path $env:ProgramData 'DefinerC'
$BackupFile = Join-Path $DataDir 'dmft-install.json'

function Fail([string]$message) {
    Write-Host "ERROR: $message" -ForegroundColor Red
    exit 1
}

if (-not $DryRun) {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        Fail 'Administrator rights are required. Right-click the launcher and choose "Run as administrator".'
    }
}
if (-not [Environment]::Is64BitProcess) {
    Fail 'Run this script in 64-bit PowerShell (the default on a 64-bit Windows).'
}

if (-not $Dll) {
    $Dll = Join-Path (Split-Path -Parent $PSScriptRoot) 'dist\dmft\definerc_dmft.dll'
}
$Dll = [IO.Path]::GetFullPath($Dll)
if (-not (Test-Path -LiteralPath $Dll -PathType Leaf)) {
    Fail "DLL not found: $Dll"
}

# --- verify the file really is our DLL and can be loaded here
Add-Type -Namespace DefinerC -Name Native -MemberDefinition @'
[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern IntPtr LoadLibraryW(string path);
[DllImport("kernel32.dll", CharSet = CharSet.Ansi, ExactSpelling = true)]
public static extern IntPtr GetProcAddress(IntPtr module, string name);
public delegate uint Ping();
'@
$module = [DefinerC.Native]::LoadLibraryW($Dll)
if ($module -eq [IntPtr]::Zero) {
    Fail "LoadLibrary failed (error $([Runtime.InteropServices.Marshal]::GetLastWin32Error())): $Dll"
}
$ping = [DefinerC.Native]::GetProcAddress($module, 'DefinerCDmftPing')
if ($ping -eq [IntPtr]::Zero) {
    Fail 'The file does not export DefinerCDmftPing: it is not the DefinerC device MFT.'
}
$pingFn = [Runtime.InteropServices.Marshal]::GetDelegateForFunctionPointer($ping, [DefinerC.Native+Ping])
$version = $pingFn.Invoke()
if (($version -band 0xFFFF0000) -ne 0x50450000) {
    Fail ('Unexpected ping from the DLL: 0x{0:X8}' -f $version)
}
Write-Host ('DLL ok: {0} (version {1}.{2}, {3} bytes)' -f $Dll, (($version -band 0xFF00) -shr 8), ($version -band 0xFF), (Get-Item -LiteralPath $Dll).Length)

$hadBackup = (Test-Path -LiteralPath $BackupFile)
if ($hadBackup -and -not $Force -and -not $DryRun) {
    Fail "DefinerC is already installed (backup: $BackupFile). Run dmft-uninstall.ps1 first, or pass -Force."
}

# --- present cameras (fast CIM query)
$devices = @(Get-CimInstance Win32_PnPEntity -Filter "PNPClass='Camera' OR PNPClass='Image'" | Where-Object { $_.Present })
if ($devices.Count -eq 0) {
    Fail 'No camera device is present.'
}

$hklm = [Microsoft.Win32.RegistryKey]::OpenBaseKey([Microsoft.Win32.RegistryHive]::LocalMachine, [Microsoft.Win32.RegistryView]::Registry64)
$writable = -not $DryRun
$enumRoot = $hklm.OpenSubKey('SYSTEM\CurrentControlSet\Enum', $false)
$classRoot = $hklm.OpenSubKey("SYSTEM\CurrentControlSet\Control\DeviceClasses\$IFACE_CLASS", $writable)
if (-not $classRoot) { Fail "Device class key not found (no UVC camera stack?)" }
$chainLimit = if ([Environment]::OSVersion.Version.Build -ge 22621) { 4 } else { 2 }

$records = New-Object System.Collections.ArrayList
$installed = 0
$skipped = 0
$softwareKeys = New-Object System.Collections.ArrayList

foreach ($device in $devices) {
    $instance = [string]$device.DeviceID
    $name = [string]$device.Name
    $service = [string]$device.Service
    $hardware = $enumRoot.OpenSubKey($instance, $false)
    $driver = if ($hardware) { [string]$hardware.GetValue('Driver', '') } else { '' }
    if ($hardware) { $hardware.Close() }

    if ($InboxOnly -and $service -ne 'usbvideo') {
        Write-Host ("SKIP   {0}  (driver '{1}' is not the in-box USB video driver)" -f $name, $service) -ForegroundColor Yellow
        $skipped++
        continue
    }

    # Software (driver) key of the device: newer Windows builds look up the
    # COM class of a device MFT there as well.
    $softwareKey = if ($driver) { "SYSTEM\CurrentControlSet\Control\Class\$driver" } else { '' }

    # Every interface of the video-camera class that belongs to this device.
    $pattern = '##?#' + ($instance -replace '\\', '#') + '#*'
    $interfaces = @($classRoot.GetSubKeyNames() | Where-Object { $_ -like $pattern })
    if ($interfaces.Count -eq 0) {
        Write-Host ("SKIP   {0}  (no camera device interface found)" -f $name) -ForegroundColor Yellow
        $skipped++
        continue
    }

    $handled = $false
    foreach ($interface in $interfaces) {
        $path = "$interface\#GLOBAL\Device Parameters"
        $parameters = $classRoot.OpenSubKey($path, $writable)
        if (-not $parameters) {
            if ($DryRun) {
                Write-Host ("WOULD  {0}  create {1}\Device Parameters and set the chain to {2}" -f $name, $interface, $CLSID) -ForegroundColor Green
                $handled = $true
                continue
            }
            $parameters = $classRoot.CreateSubKey($path)
        }

        # Remember the previous state exactly, once.
        $names = $parameters.GetValueNames()
        $hadChain = $names -contains 'CameraDeviceMftCLSIDChain'
        $chainKind = if ($hadChain) { [string]$parameters.GetValueKind('CameraDeviceMftCLSIDChain') } else { $null }
        $chainValue = if ($hadChain) {
            @($parameters.GetValue('CameraDeviceMftCLSIDChain', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames))
        } else { $null }

        # Build the new chain: what is registered today, then DefinerC.
        $base = @()
        if ($hadChain -and $chainKind -eq 'MultiString') {
            $base = @($chainValue | Where-Object { $_ -and $_.Trim() })
        } elseif ($hadChain -and $chainKind -eq 'String') {
            $base = @([string]$chainValue | Where-Object { $_ -and $_.Trim() })
        } elseif ($names -contains 'CameraDeviceMftClsid') {
            $base = @([string]$parameters.GetValue('CameraDeviceMftClsid') | Where-Object { $_ -and $_.Trim() })
        }
        # Backup must describe the state WITHOUT our CLSID, even when we are
        # re-running over an already configured chain.
        $restoreBase = @($base | Where-Object { $_ -ne $CLSID })
        $record = [ordered]@{
            device      = $name
            instance    = $instance
            service     = $service
            softwareKey = $softwareKey
            interface   = $interface
            hadChain    = ($restoreBase.Count -gt 0)
            chainKind   = if ($restoreBase.Count -gt 0) { 'MultiString' } else { $null }
            chainValue  = if ($restoreBase.Count -gt 0) { [string[]]$restoreBase } else { $null }
        }
        if ($softwareKey -and $softwareKeys -notcontains $softwareKey) { [void]$softwareKeys.Add($softwareKey) }

        if ($base -contains $CLSID) {
            Write-Host ("KEEP   {0}  (DefinerC already in the chain: {1})" -f $name, ($base -join ' -> ')) -ForegroundColor Yellow
            # Still record the interface so that a fresh backup covers it.
            [void]$records.Add($record)
            $parameters.Close()
            $handled = $true
            continue
        }

        $platformEnabled = ($names -contains 'EnablePlatformDmft') -and ([int]$parameters.GetValue('EnablePlatformDmft') -ne 0)
        $addedPlatform = $false
        if ($platformEnabled -and ($WithPlatformDmft -or $base.Count -gt 0) -and ($base -notcontains $PDMFT)) {
            $base = @($PDMFT) + $base
            $addedPlatform = $true
        }
        $chain = @($base) + @($CLSID)
        if ($chain.Count -gt $chainLimit -and $addedPlatform) {
            $chain = @($chain | Where-Object { $_ -ne $PDMFT })
        }
        if ($chain.Count -gt $chainLimit) {
            Write-Host ("SKIP   {0}  (the device MFT chain is full: {1} of {2} slots used)" -f $name, $base.Count, $chainLimit) -ForegroundColor Yellow
            $skipped++
            $parameters.Close()
            continue
        }

        [void]$records.Add($record)
        if ($DryRun) {
            Write-Host ("WOULD  {0}  set the chain to {1}" -f $name, ($chain -join ' -> ')) -ForegroundColor Green
        } else {
            $parameters.SetValue('CameraDeviceMftCLSIDChain', [string[]]$chain, [Microsoft.Win32.RegistryValueKind]::MultiString)
            Write-Host ("CHAIN  {0}  -> {1}" -f $name, ($chain -join ' -> '))
        }
        $parameters.Close()
        $handled = $true
    }
    if ($handled) { $installed++ }
}
$classRoot.Close()
$enumRoot.Close()

if ($installed -eq 0) {
    if ($DryRun) { Write-Host 'Dry run: nothing would be changed.'; exit 0 }
    Fail 'No camera was configured (see the lines above). Nothing was changed.'
}

if ($DryRun) {
    Write-Host ''
    Write-Host ("Dry run: COM class {0} would be registered for {1} camera(s), {2} skipped." -f $CLSID, $installed, $skipped) -ForegroundColor Green
    exit 0
}

# --- copy the DLL to ProgramData and open permissions before registering it
New-Item -ItemType Directory -Path $DataDir -Force | Out-Null
$copiedDll = Join-Path $DataDir 'definerc_dmft.dll'
Copy-Item -LiteralPath $Dll -Destination $copiedDll -Force
Write-Host "DLL deployed: $copiedDll"
# Users: manage the pause switch, settings and log. LocalService: read/execute
# the DLL (some camera host processes run as LocalService).
try {
    $acl = Get-Acl -LiteralPath $DataDir
    $users = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-32-545')
    $acl.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($users, 'Modify', 'ContainerInherit, ObjectInherit', 'None', 'Allow')))
    $localService = New-Object System.Security.Principal.SecurityIdentifier('S-1-5-19')
    $acl.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($localService, 'ReadAndExecute', 'ContainerInherit, ObjectInherit', 'None', 'Allow')))
    Set-Acl -LiteralPath $DataDir -AclObject $acl
} catch {
    Write-Host "Could not open $DataDir to all users: $($_.Exception.Message)" -ForegroundColor Yellow
}

# --- COM registration: global, and under each device's software key
$inproc = $hklm.CreateSubKey("SOFTWARE\Classes\CLSID\$CLSID\InprocServer32", $true)
$inproc.SetValue('', $copiedDll, [Microsoft.Win32.RegistryValueKind]::String)
$inproc.SetValue('ThreadingModel', 'Both', [Microsoft.Win32.RegistryValueKind]::String)
$inproc.Close()
$classKey = $hklm.CreateSubKey("SOFTWARE\Classes\CLSID\$CLSID", $true)
$classKey.SetValue('', $FriendlyName, [Microsoft.Win32.RegistryValueKind]::String)
$classKey.Close()
foreach ($softwareKey in $softwareKeys) {
    $software = $hklm.CreateSubKey("$softwareKey\Classes\CLSID\$CLSID\InprocServer32", $true)
    $software.SetValue('', $copiedDll, [Microsoft.Win32.RegistryValueKind]::String)
    $software.SetValue('ThreadingModel', 'Both', [Microsoft.Win32.RegistryValueKind]::String)
    $software.Close()
    Write-Host "COM class registered under $softwareKey"
}
$hklm.Close()

# --- backup for a clean removal. Never overwrite the original backup on -Force:
#     it already holds the exact pre-DefinerC state.
if (-not $hadBackup) {
    $backup = [ordered]@{
        version     = 1
        clsid       = $CLSID
        dll         = $copiedDll
        installedAt = (Get-Date).ToString('o')
        devices     = @($records)
    }
    $json = $backup | ConvertTo-Json -Depth 6
    [IO.File]::WriteAllText($BackupFile, $json, (New-Object Text.UTF8Encoding($false)))
    Write-Host "Backup written: $BackupFile"
} else {
    Write-Host "Keeping original backup: $BackupFile"
}

# --- make it take effect now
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
Write-Host ("Done. Cameras protected: {0}, skipped: {1}." -f $installed, $skipped) -ForegroundColor Green
Write-Host 'Open any camera application: the configured delay starts with a black picture, then the live picture appears.'
Write-Host 'Remove with dmft-uninstall.ps1.'
exit 0
