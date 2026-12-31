<#
.SYNOPSIS
    Builds the self-contained release package plus a publish-ready folder for
    hosting DefinerC (Cloudflare Pages / Workers static assets / R2):
        install.ps1            one-command installer with BaseUrl baked in
        manifest.json          version, build, zipUrl, sha256, size
        packages/<zip>         versioned immutable package
        _headers               no-store for manifest/installer, immutable packages

.PARAMETER BaseUrl
    Public base URL where these files will be served. Defaults to the
    canonical DefinerC update host (https://update.definerc.baicaizhale.cn).

.PARAMETER ZipBaseUrl
    Optional public base URL for the zip itself (e.g. a LAN HTTP server). When
    set, manifest.json points zipUrl there while install.ps1 and manifest.json
    stay on BaseUrl, so the small files use one host and the 20 MB zip uses a
    faster one.

.PARAMETER PartsBaseUrl
    Optional public base URL for the 3 MiB parts directory (e.g. an R2 custom
    domain or a jsDelivr mirror of a public Git repo). Multiple mirrors can be
    separated with '|'; manifest.json records them in partBaseUrl and
    downloaders try them in order before BaseUrl/partDir and the full zip.

.PARAMETER Upload
    Upload with wrangler (needs wrangler login or CLOUDFLARE_API_TOKEN).

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\dev\make-release.ps1 -Target pages -Project definerc

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File scripts\dev\make-release.ps1 -Target r2 -BaseUrl https://definerc.example.com -Bucket definerc-releases -Upload
#>
[CmdletBinding()]
param(
    [string]$BaseUrl = '',
    [ValidateSet('pages', 'workers-assets', 'r2')]
    [string]$Target = 'pages',
    [string]$Project = 'definerc',
    [string]$Bucket = 'definerc-mirror',
    [string]$Version = '',
    [string]$ZipBaseUrl = '',
    [string]$PartsBaseUrl = '',
    [string]$OutDir = '',
    [switch]$SkipBuild,
    [switch]$Upload
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
Set-Location -LiteralPath $root

if (-not $BaseUrl) {
    # Canonical update host; override with -BaseUrl to publish elsewhere.
    $BaseUrl = 'https://update.definerc.baicaizhale.cn'
}
$BaseUrl = $BaseUrl.TrimEnd('/')

if (-not $Version) {
    $cargo = Get-Content -LiteralPath (Join-Path $root 'Cargo.toml') -Raw
    $m = [regex]::Match($cargo, '(?m)^version\s*=\s*"([^"]+)"')
    if (-not $m.Success) { throw 'Cannot read version from Cargo.toml' }
    $Version = $m.Groups[1].Value
}
$buildNumber = [int64](Get-Date).ToUniversalTime().ToString('yyyyMMddHHmm')

if (-not $SkipBuild) {
    cargo build --release -p definerc -p definerc-dmft
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    Copy-Item -LiteralPath (Join-Path $root 'target\release\definerc_dmft.dll') -Destination (Join-Path $root 'dist\dmft\definerc_dmft.dll') -Force
    powershell -NoProfile -ExecutionPolicy Bypass -File (Join-Path $root 'scripts\dev\make-package.ps1') -Profile release
    if ($LASTEXITCODE -ne 0) { throw 'make-package.ps1 failed' }
}

$zipSource = Join-Path $root 'dist\DefinerC-win-x64.zip'
if (-not (Test-Path -LiteralPath $zipSource)) { throw "Missing package zip: $zipSource (run without -SkipBuild)" }

if (-not $OutDir) { $OutDir = Join-Path $root 'dist\release' }
if (Test-Path -LiteralPath $OutDir) { Remove-Item -LiteralPath $OutDir -Recurse -Force }
$pkgDir = Join-Path $OutDir 'packages'
New-Item -ItemType Directory -Path $pkgDir -Force | Out-Null

$zipName = "DefinerC-$Version.zip"
$zipDest = Join-Path $pkgDir $zipName
Copy-Item -LiteralPath $zipSource -Destination $zipDest -Force
$hash = (Get-FileHash -LiteralPath $zipDest -Algorithm SHA256).Hash.ToLowerInvariant()
$size = (Get-Item -LiteralPath $zipDest).Length
$relZip = "packages/$zipName"
$zipUrl = if ($ZipBaseUrl) { ($ZipBaseUrl.TrimEnd('/')) + "/$zipName" } else { $relZip }
$dmftDll = Join-Path $root 'dist\dmft\definerc_dmft.dll'
$dmftHash = if (Test-Path -LiteralPath $dmftDll) { (Get-FileHash -LiteralPath $dmftDll -Algorithm SHA256).Hash.ToLowerInvariant() } else { '' }

# Split the zip into fixed-size parts so downloaders can fetch several parts in
# parallel. Cloudflare free sites have a 25 MiB per-file limit, and small parts
# mean a dropped connection only costs one part instead of the whole package.
$partSize = 3 * 1024 * 1024
$partCount = [int][Math]::Ceiling($size / [double]$partSize)
$partDirRel = "packages/$Version/parts"
$partDir = Join-Path $OutDir ($partDirRel -replace '/', '\')
New-Item -ItemType Directory -Path $partDir -Force | Out-Null
$in = [IO.File]::OpenRead($zipDest)
try {
    $buffer = New-Object byte[] $partSize
    for ($i = 0; $i -lt $partCount; $i++) {
        $want = [int][Math]::Min([int64]$partSize, $size - [int64]$i * $partSize)
        $read = 0
        while ($read -lt $want) {
            $n = $in.Read($buffer, $read, $want - $read)
            if ($n -le 0) { throw "Unexpected end of package while writing part $i" }
            $read += $n
        }
        $partPath = Join-Path $partDir ('{0:D2}.bin' -f $i)
        $out = [IO.File]::Create($partPath)
        try { $out.Write($buffer, 0, $want) } finally { $out.Dispose() }
    }
} finally { $in.Dispose() }

$manifest = [ordered]@{
    name        = 'DefinerC'
    version     = $Version
    build       = $buildNumber
    zipUrl      = $zipUrl
    sha256      = $hash
    dmftSha256  = $dmftHash
    size        = $size
    partDir     = $partDirRel
    partCount   = [string]$partCount
    baseUrl     = $BaseUrl
}
if ($PartsBaseUrl) {
    $mirrors = @($PartsBaseUrl -split '\|' | ForEach-Object { $_.Trim().TrimEnd('/') } | Where-Object { $_ })
    if ($mirrors.Count -gt 0) {
        $manifest['partBaseUrl'] = ($mirrors -join '|')
    }
}
$utf8 = New-Object Text.UTF8Encoding($false)
[IO.File]::WriteAllText((Join-Path $OutDir 'manifest.json'), ($manifest | ConvertTo-Json -Depth 4), $utf8)

# Bake the default BaseUrl into install.ps1 so `irm <host>/install.ps1 | iex` works bare.
$installText = Get-Content -LiteralPath (Join-Path $root 'scripts\install.ps1') -Raw
if ($installText -notmatch '__DEFINERC_BASE_URL__') { throw 'install.ps1 is missing its BaseUrl placeholder' }
$installBaked = [regex]::Replace(
    $installText,
    "(?m)^(\s*\[string\]\`$BaseUrl\s*=\s*)'__DEFINERC_BASE_URL__',",
    [System.Text.RegularExpressions.MatchEvaluator]{ param($m) $m.Groups[1].Value + "'" + $BaseUrl + "'," }
)
[IO.File]::WriteAllText((Join-Path $OutDir 'install.ps1'), $installBaked, $utf8)

$headers = @"
/manifest.json
  Cache-Control: no-store
  Content-Type: application/json; charset=utf-8

/install.ps1
  Cache-Control: no-store
  Content-Type: text/plain; charset=utf-8

/packages/*
  Cache-Control: public, max-age=31536000, immutable

/packages/*/parts/*
  Cache-Control: public, max-age=31536000, immutable
  Content-Type: application/octet-stream
"@
[IO.File]::WriteAllText((Join-Path $OutDir '_headers'), $headers, $utf8)

Write-Host "Release folder ready: $OutDir" -ForegroundColor Green
Write-Host "  version $Version (build $buildNumber), sha256 $hash"
Write-Host "  install one-liner: irm $BaseUrl/install.ps1 | iex"

if (-not $Upload) { exit 0 }

$wrangler = Get-Command wrangler -ErrorAction SilentlyContinue
if (-not $wrangler) { throw 'wrangler is not on PATH' }

if ($Target -eq 'pages') {
    # wrangler cannot create a missing project in a non-interactive context,
    # so make sure it exists through the REST API before deploying.
    $apiToken = $env:CLOUDFLARE_API_TOKEN
    $accountId = $env:CLOUDFLARE_ACCOUNT_ID
    if ($apiToken -and $accountId) {
        $headers = @{ Authorization = "Bearer $apiToken" }
        $exists = $false
        try {
            $null = Invoke-RestMethod -Uri "https://api.cloudflare.com/client/v4/accounts/$accountId/pages/projects/$Project" -Headers $headers -UseBasicParsing -TimeoutSec 30
            $exists = $true
        } catch { $exists = $false }
        if (-not $exists) {
            $body = @{ name = $Project; production_branch = 'main' } | ConvertTo-Json
            $created = Invoke-RestMethod -Uri "https://api.cloudflare.com/client/v4/accounts/$accountId/pages/projects" -Method Post -Headers $headers -Body $body -ContentType 'application/json' -UseBasicParsing -TimeoutSec 30
            if (-not $created.success) { throw "Could not create Pages project $Project" }
            Write-Host "Created Pages project: $Project" -ForegroundColor Green
        }
    }
    & wrangler pages deploy $OutDir --project-name $Project --branch main --commit-dirty=true
    if ($LASTEXITCODE -ne 0) { throw 'wrangler pages deploy failed' }
} elseif ($Target -eq 'workers-assets') {
    $cfgDir = Join-Path $root 'dist\workers-deploy'
    New-Item -ItemType Directory -Path $cfgDir -Force | Out-Null
    $cfg = [ordered]@{
        name              = $Project
        compatibility_date = '2026-12-27'
        workers_dev       = $true
        assets            = @{ directory = $OutDir }
    }
    $cfgPath = Join-Path $cfgDir 'wrangler.jsonc'
    [IO.File]::WriteAllText($cfgPath, ($cfg | ConvertTo-Json -Depth 6), $utf8)
    & wrangler deploy --config $cfgPath
    if ($LASTEXITCODE -ne 0) { throw 'wrangler deploy failed' }
} elseif ($Target -eq 'r2') {
    & wrangler r2 object put "$Bucket/manifest.json" --file (Join-Path $OutDir 'manifest.json') --content-type 'application/json' --cache-control 'no-store' --remote
    if ($LASTEXITCODE -ne 0) { throw 'wrangler r2 object put failed (manifest)' }
    & wrangler r2 object put "$Bucket/install.ps1" --file (Join-Path $OutDir 'install.ps1') --content-type 'text/plain; charset=utf-8' --cache-control 'no-store' --remote
    if ($LASTEXITCODE -ne 0) { throw 'wrangler r2 object put failed (install.ps1)' }
    & wrangler r2 object put "$Bucket/$relZip" --file $zipDest --content-type 'application/zip' --cache-control 'public, max-age=31536000, immutable' --remote
    if ($LASTEXITCODE -ne 0) { throw 'wrangler r2 object put failed (zip)' }
    foreach ($part in @(Get-ChildItem -LiteralPath $partDir -File | Sort-Object Name)) {
        & wrangler r2 object put "$Bucket/$partDirRel/$($part.Name)" --file $part.FullName --content-type 'application/octet-stream' --cache-control 'public, max-age=31536000, immutable' --remote
        if ($LASTEXITCODE -ne 0) { throw "wrangler r2 object put failed ($($part.Name))" }
    }
}
