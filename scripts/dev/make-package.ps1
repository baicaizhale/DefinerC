# Builds the folder that can be copied to another PC: the app with the Windows
# App SDK runtime next to it, the camera hook and the two scripts the app runs.
# The folder is zipped next to itself.
#
#   powershell -File scripts\dev\make-package.ps1
#   powershell -File scripts\dev\make-package.ps1 -Profile release
#
# Put the folder in a short path on the other PC (under 200 characters): a
# bundled runtime file fails to load from a longer one.
param(
    [string]$Profile = 'debug',
    [string]$Name = 'DefinerC-win-x64'
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$built = Join-Path $root "target\$Profile"
$runtime = Join-Path $built 'naui-winappsdk'
$out = Join-Path $root "dist\$Name"
$zip = "$out.zip"
$hook = Join-Path $root 'dist\dmft\definerc_dmft.dll'

foreach ($needed in @((Join-Path $built 'DefinerC.exe'), $runtime, $hook)) {
    if (-not (Test-Path -LiteralPath $needed)) { throw "missing (build first): $needed" }
}
if (Test-Path -LiteralPath $out) {
    # Only ever replace what this script made.
    if (-not (Test-Path -LiteralPath (Join-Path $out 'DefinerC.exe'))) { throw "$out exists and was not made by this script" }
    Remove-Item -LiteralPath $out -Recurse -Force
}
New-Item -ItemType Directory -Path $out -Force | Out-Null
New-Item -ItemType Directory -Path (Join-Path $out 'dist\dmft'), (Join-Path $out 'scripts') -Force | Out-Null

Copy-Item -LiteralPath (Join-Path $built 'DefinerC.exe') -Destination $out
# The runtime as naui collected it, without the other languages: the app's
# texts are in its code. English stays: without any language folder it does not
# start. Every other folder in the runtime copy is a language.
Get-ChildItem -LiteralPath $runtime |
    Where-Object { -not $_.PSIsContainer -or $_.Name -eq 'en-us' -or $_.Name -eq 'Microsoft.UI.Xaml' } |
    Copy-Item -Destination $out -Recurse
Copy-Item -LiteralPath $hook -Destination (Join-Path $out 'dist\dmft')
foreach ($name in 'dmft-install.ps1', 'dmft-uninstall.ps1') {
    Copy-Item -LiteralPath (Join-Path $root "scripts\$name") -Destination (Join-Path $out 'scripts')
}

if (Test-Path -LiteralPath $zip) { Remove-Item -LiteralPath $zip -Force }
Compress-Archive -LiteralPath $out -DestinationPath $zip -CompressionLevel Optimal

$files = @(Get-ChildItem -LiteralPath $out -Recurse -File)
'{0}: {1} files, {2:n1} MB' -f $out, $files.Count, (($files | Measure-Object Length -Sum).Sum / 1MB)
'{0}: {1:n1} MB' -f $zip, ((Get-Item -LiteralPath $zip).Length / 1MB)
