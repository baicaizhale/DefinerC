# One-command installer for DefinerC: downloads the package into
# C:\DefinerC, installs the camera protection (elevated) and starts the app.
#
# One-liner (after the release host is up):
#   powershell -ExecutionPolicy Bypass -Command "irm https://<host>/install.ps1 | iex"
# With custom options:
#   & ([scriptblock]::Create((irm https://<host>/install.ps1))) -InstallDir C:\DefinerC
# Offline / local test from a zip already on disk:
#   powershell -ExecutionPolicy Bypass -File scripts\install.ps1 -ZipPath dist\DefinerC-win-x64.zip -NoInstallProtection -NoLaunch
#
# ASCII only on purpose: Windows PowerShell 5.1 misreads UTF-8 without BOM.
# Single-line comments only: some PowerShell hosts misparse <# ... #> through irm | iex.
[CmdletBinding()]
param(
    [string]$InstallDir = 'C:\DefinerC',
    [string]$BaseUrl = '__DEFINERC_BASE_URL__',
    [string]$ZipPath = '',
    [string]$ExpectedSha256 = '',
    [switch]$NoInstallProtection,
    [switch]$NoRestartFrameServer,
    [switch]$NoLaunch,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$ProgressPreference = 'SilentlyContinue'

function Say([string]$message, [string]$color = 'Gray') {
    Write-Host $message -ForegroundColor $color
}
function Fail([string]$message) {
    Write-Host "ERROR: $message" -ForegroundColor Red
    exit 1
}
function Test-Admin {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    (New-Object Security.Principal.WindowsPrincipal($identity)).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

$script:PartSize = 3 * 1024 * 1024

# Download a single zip, or several fixed-size parts in parallel when the
# manifest describes them. Parts are much smaller than the whole package, so a
# dropped cross-border connection only loses one part and several connections
# can make better use of a throttled link.
function Download-Package([string]$zipUrl, [string]$zipFile, [string[]]$partBases, [int]$partCount, [int64]$expectedSize) {
    if ($partCount -gt 0 -and $partBases.Count -gt 0 -and $expectedSize -gt 0) {
        Add-Type -AssemblyName System.Net.Http
        foreach ($partsBase in $partBases) {
            if (-not $partsBase) { continue }
            Say "Downloading $partCount parts in parallel from $partsBase" 'Cyan'
            $handler = New-Object System.Net.Http.HttpClientHandler
            $handler.MaxConnectionsPerServer = 6
            $http = New-Object System.Net.Http.HttpClient($handler)
            $http.Timeout = [TimeSpan]::FromSeconds(180)
            $http.DefaultRequestHeaders.Add('Cache-Control', 'no-cache')
            $ok = $false
            try {
                $pending = @(0..($partCount - 1))
                $parts = @{}
                for ($round = 1; $round -le 3 -and $pending.Count -gt 0; $round++) {
                    $tasks = @{}
                    foreach ($i in $pending) {
                        $tasks[$i] = $http.GetByteArrayAsync(("{0}/{1:D2}.bin" -f $partsBase, $i))
                    }
                    $failed = @()
                    foreach ($i in $pending) {
                        try {
                            $bytes = $tasks[$i].GetAwaiter().GetResult()
                            $want = [int][Math]::Min([int64]$script:PartSize, $expectedSize - [int64]$i * $script:PartSize)
                            if ($bytes.Length -ne $want) { throw "size $($bytes.Length), expected $want" }
                            $parts[$i] = $bytes
                        } catch {
                            $failed += $i
                        }
                    }
                    $pending = @($failed)
                    if ($pending.Count -gt 0 -and $round -lt 3) {
                        Say "  retrying $($pending.Count) part(s)..." 'Yellow'
                        Start-Sleep -Milliseconds 500
                    }
                }
                if ($pending.Count -eq 0) {
                    $fs = [IO.File]::Create($zipFile)
                    try {
                        for ($i = 0; $i -lt $partCount; $i++) {
                            $bytes = $parts[$i]
                            $fs.Write($bytes, 0, $bytes.Length)
                        }
                    } finally { $fs.Dispose() }
                    $parts.Clear()
                    $ok = $true
                } else {
                    Say "  $($pending.Count) part(s) still missing from this source" 'Yellow'
                }
            } catch {
                Say "  source failed: $($_.Exception.Message)" 'Yellow'
            } finally {
                $http.Dispose()
                $handler.Dispose()
            }
            if ($ok) { return }
        }
        Say 'Part download failed from all sources; falling back to the full zip.' 'Yellow'
    }
    Say "Downloading $zipUrl"
    try {
        Invoke-WebRequest -Uri $zipUrl -OutFile $zipFile -UseBasicParsing -TimeoutSec 600 -Headers @{ 'Cache-Control' = 'no-cache' }
    } catch {
        Fail "Download failed: $($_.Exception.Message)"
    }
}

# Copy one file, tolerating a file that another process still has open (rename
# it aside first, then write the new file in place).
function Copy-OneFile([string]$src, [string]$dest) {
    $destDir = Split-Path -Parent $dest
    if (-not (Test-Path -LiteralPath $destDir)) { New-Item -ItemType Directory -Path $destDir -Force | Out-Null }
    try {
        Copy-Item -LiteralPath $src -Destination $dest -Force -ErrorAction Stop
    } catch {
        if (-not (Test-Path -LiteralPath $dest)) { throw }
        $aside = "$dest.old.$PID"
        Move-Item -LiteralPath $dest -Destination $aside -Force -ErrorAction Stop
        Copy-Item -LiteralPath $src -Destination $dest -Force -ErrorAction Stop
    }
}

function Copy-Tree([string]$srcDir, [string]$destDir) {
    if (-not (Test-Path -LiteralPath $destDir)) { New-Item -ItemType Directory -Path $destDir -Force | Out-Null }
    foreach ($item in @(Get-ChildItem -LiteralPath $srcDir -Force)) {
        $target = Join-Path $destDir $item.Name
        if ($item.PSIsContainer) {
            Copy-Tree $item.FullName $target
        } else {
            Copy-OneFile $item.FullName $target
        }
    }
}

# Normalize BaseUrl (trim trailing slash, ignore unbaked placeholder).
$BaseUrl = $BaseUrl.Trim().TrimEnd('/')
if ($BaseUrl -eq '__DEFINERC_BASE_URL__') { $BaseUrl = '' }

if ([string]::IsNullOrWhiteSpace($InstallDir)) { Fail 'InstallDir must not be empty.' }
$InstallDir = [IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
$driveRoot = [IO.Path]::GetPathRoot($InstallDir)
if (-not (Test-Path -LiteralPath $driveRoot)) {
    Fail "Drive $driveRoot does not exist. Pass -InstallDir to choose an existing drive."
}
if ($InstallDir.Length -le 3 -or $InstallDir -eq $env:SystemDrive.TrimEnd(':')) {
    Fail "Refusing to install directly into a drive root: $InstallDir"
}

Say "DefinerC installer -> $InstallDir" 'Cyan'

$work = Join-Path $env:TEMP ("DefinerC-setup\" + [Guid]::NewGuid().ToString('N'))
$zipFile = $ZipPath
$version = 'local'
$sha = $ExpectedSha256

if (-not $zipFile) {
    if (-not $BaseUrl) { Fail 'No -BaseUrl set and no -ZipPath given (or pass -ZipPath for a local install).' }
    $manifestUrl = "$BaseUrl/manifest.json"
    Say "Reading manifest: $manifestUrl"
    if (-not $DryRun) {
        try {
            $manifest = Invoke-RestMethod -Uri $manifestUrl -UseBasicParsing -TimeoutSec 30 -Headers @{ 'Cache-Control' = 'no-cache' }
        } catch {
            Fail "Cannot read manifest: $($_.Exception.Message)"
        }
        if (-not $manifest.sha256) { Fail 'manifest.json has no sha256.' }
        $rel = if ($manifest.zipUrl) { [string]$manifest.zipUrl } else { 'packages/DefinerC-win-x64.zip' }
        $zipUrl = if ($rel -match '^https?://') { $rel } else { "$BaseUrl/" + $rel.TrimStart('/') }
        if ($manifest.version) { $version = [string]$manifest.version }
        $sha = [string]$manifest.sha256
        $zipFile = Join-Path $work 'download.zip'
        New-Item -ItemType Directory -Path $work -Force | Out-Null
        $partDir = if ($manifest.PSObject.Properties['partDir']) { [string]$manifest.partDir } else { '' }
        $partCount = if ($manifest.PSObject.Properties['partCount']) { [int]$manifest.partCount } else { 0 }
        $expectedSize = if ($manifest.PSObject.Properties['size']) { [int64]$manifest.size } else { 0 }
        $partBases = @()
        if ($manifest.PSObject.Properties['partBaseUrl'] -and $manifest.partBaseUrl) {
            foreach ($mirror in ([string]$manifest.partBaseUrl -split '\|')) {
                $mirror = $mirror.Trim().TrimEnd('/')
                if ($mirror) { $partBases += $mirror }
            }
        }
        if ($partDir) { $partBases += "$BaseUrl/$($partDir.TrimStart('/'))" }
        Download-Package $zipUrl $zipFile $partBases $partCount $expectedSize
    } else {
        $zipUrl = "$BaseUrl/packages/<version>.zip"
        Say "(DryRun) Would download $zipUrl and check sha256"
        $zipFile = ''
    }
} elseif (-not (Test-Path -LiteralPath $zipFile -PathType Leaf)) {
    Fail "Zip not found: $zipFile"
} else {
    $zipFile = [IO.Path]::GetFullPath($zipFile)
}

if ($zipFile -and (Test-Path -LiteralPath $zipFile)) {
    $actual = (Get-FileHash -LiteralPath $zipFile -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($sha -and $sha.ToLowerInvariant() -ne $actual) {
        Fail "SHA256 mismatch: expected $sha, got $actual"
    }
    Say "SHA256 ok: $actual"

    $extractDir = Join-Path $work 'extract'
    New-Item -ItemType Directory -Path $extractDir -Force | Out-Null
    Say 'Extracting...'
    $tar = Join-Path $env:SystemRoot 'System32\tar.exe'
    if (Test-Path -LiteralPath $tar) {
        & $tar -xf $zipFile -C $extractDir
        if ($LASTEXITCODE -ne 0) { Fail "Extract failed (tar exited $LASTEXITCODE)." }
    } else {
        Expand-Archive -LiteralPath $zipFile -DestinationPath $extractDir -Force
    }

    # Package layout: either DefinerC.exe at the root, or inside a single folder.
    $payload = $extractDir
    if (-not (Test-Path -LiteralPath (Join-Path $payload 'DefinerC.exe'))) {
        $inner = @(Get-ChildItem -LiteralPath $extractDir -Directory)
        if ($inner.Count -eq 1 -and (Test-Path -LiteralPath (Join-Path $inner[0].FullName 'DefinerC.exe'))) {
            $payload = $inner[0].FullName
        } else {
            Fail 'The zip does not contain DefinerC.exe in the expected place.'
        }
    }
    $scriptDmft = Join-Path $payload 'scripts\dmft-install.ps1'
    $dllDmft = Join-Path $payload 'dist\dmft\definerc_dmft.dll'
    if (-not $NoInstallProtection -and -not (Test-Path -LiteralPath $scriptDmft)) {
        Fail "The zip does not contain scripts\dmft-install.ps1."
    }
    if (-not $NoInstallProtection -and -not (Test-Path -LiteralPath $dllDmft)) {
        Fail "The zip does not contain dist\dmft\definerc_dmft.dll."
    }

    if ($DryRun) {
        Say "(DryRun) Would copy $payload -> $InstallDir"
    } else {
        # Stop only instances running from the target folder so we do not kill
        # a program the user started elsewhere on purpose.
        $targetPrefix = $InstallDir.TrimEnd('\') + '\'
        $running = @(Get-Process -Name 'DefinerC' -ErrorAction SilentlyContinue | Where-Object {
            try { $_.Path -and ($_.Path.StartsWith($targetPrefix, [StringComparison]::OrdinalIgnoreCase)) } catch { $false }
        })
        foreach ($p in $running) {
            Say "Stopping running instance from $InstallDir (PID $($p.Id))..."
            Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue
        }
        Start-Sleep -Milliseconds 500

        Copy-Tree $payload $InstallDir
        $meta = [ordered]@{
            version     = $version
            sha256      = $actual
            installedAt = (Get-Date).ToString('o')
        }
        [IO.File]::WriteAllText((Join-Path $InstallDir 'version.json'), ($meta | ConvertTo-Json), (New-Object Text.UTF8Encoding($false)))
        Say "Files copied to $InstallDir" 'Green'
    }
} elseif (-not $DryRun) {
    Fail 'No package was obtained.'
}

$exe = Join-Path $InstallDir 'DefinerC.exe'

# Install protection through the native executable itself. It elevates with
# one UAC prompt and uses Win32 directly, with no script host involved.
if ($NoInstallProtection) {
    Say 'Skipping protection install (-NoInstallProtection).'
} elseif ($DryRun) {
    $how = if (Test-Admin) { 'directly (already elevated)' } else { 'via UAC (Start-Process -Verb RunAs)' }
    Say "(DryRun) Would run DefinerC.exe --install-protection $how"
} elseif (-not (Test-Path -LiteralPath $exe -PathType Leaf)) {
    Say 'DefinerC.exe not found; skipping protection install.' 'Yellow'
} else {
    if ($NoRestartFrameServer) { Say 'Note: -NoRestartFrameServer is ignored for native protection install.' 'Yellow' }
    Say 'Installing camera protection (one UAC prompt may appear)...' 'Yellow'
    try {
        if (Test-Admin) {
            & $exe --install-protection
            $code = $LASTEXITCODE
        } else {
            $proc = Start-Process -FilePath $exe -ArgumentList '--install-protection' -Verb RunAs -WindowStyle Hidden -Wait -PassThru
            $code = $proc.ExitCode
        }
    } catch {
        Fail "Could not start the elevated protection installer (UAC cancelled?): $($_.Exception.Message)"
    }
    if ($code -ne 0) {
        Say "Protection installer exited with code $code. The files are in $InstallDir; you can retry from the app's 'Install protection...' button." 'Yellow'
    } else {
        Say 'Camera protection installed.' 'Green'
    }
}
if (-not $NoLaunch) {
    if ($DryRun) {
        Say "(DryRun) Would launch $exe"
    } elseif (Test-Path -LiteralPath $exe) {
        # Never launch elevated from an elevated installer: drop to the user
        # session by starting normally from a non-elevated context only.
        if (Test-Admin) {
            Say 'Skipping auto-launch because the installer is elevated (start it normally as a user).'
        } else {
            Start-Process -FilePath $exe -WorkingDirectory $InstallDir
            Say "Started $exe" 'Green'
        }
    }
}

Say "Done. Re-run the same one-liner later to update to the newest version." 'Cyan'
