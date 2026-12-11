[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$CertificateThumbprint
)

$ErrorActionPreference = 'Stop'
$CertificateThumbprint = ($CertificateThumbprint -replace '\s', '').ToUpperInvariant()
if ($CertificateThumbprint -notmatch '^[A-F0-9]{40}$') {
    throw 'The expected Windows signing certificate thumbprint is invalid.'
}

$signtool = Get-Command 'signtool.exe' -ErrorAction SilentlyContinue
if (-not $signtool) {
    $sdkRoot = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
    $signtool = Get-ChildItem -LiteralPath $sdkRoot -Filter 'signtool.exe' -Recurse -File -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -match '[\\/]x64[\\/]signtool\.exe$' } |
        Sort-Object FullName -Descending |
        Select-Object -First 1
}
if (-not $signtool) {
    throw 'Windows SDK SignTool was not found on the release runner.'
}
$signtoolPath = if ($signtool.Source) { $signtool.Source } else { $signtool.FullName }

$releaseDirectory = Join-Path (Get-Location) 'src-tauri\target\release'
$application = Join-Path $releaseDirectory 'terarelay.exe'
$installerDirectory = Join-Path $releaseDirectory 'bundle\nsis'
$installers = @(Get-ChildItem -LiteralPath $installerDirectory -Filter '*-setup.exe' -File -ErrorAction SilentlyContinue)
$msiDirectory = Join-Path $releaseDirectory 'bundle\msi'
$msiFiles = @(Get-ChildItem -LiteralPath $msiDirectory -Filter '*.msi' -File -ErrorAction SilentlyContinue)
if (-not (Test-Path -LiteralPath $application -PathType Leaf)) {
    throw 'The TeraRelay Windows application executable was not produced.'
}
if ($installers.Count -ne 1) {
    throw "Expected exactly one Windows NSIS setup installer; found $($installers.Count)."
}
if ($msiFiles.Count -ne 0) {
    throw 'An MSI was produced even though the supported Windows release format is NSIS per-user only.'
}

function Assert-Authenticode([string]$Path, [bool]$RequireTeraRelayPublisher) {
    $signature = Get-AuthenticodeSignature -FilePath $Path
    if ($signature.Status -ne 'Valid') {
        throw "Authenticode verification failed for $Path`: $($signature.Status)"
    }
    if (-not $signature.SignerCertificate) {
        throw "No Authenticode signer certificate was found for $Path."
    }
    if ($RequireTeraRelayPublisher -and $signature.SignerCertificate.Thumbprint.ToUpperInvariant() -ne $CertificateThumbprint) {
        throw "Unexpected publisher certificate for $Path."
    }
    $isTeraRelaySignature = $signature.SignerCertificate.Thumbprint.ToUpperInvariant() -eq $CertificateThumbprint
    if ($RequireTeraRelayPublisher -and -not $isTeraRelaySignature) {
        throw "Unexpected publisher certificate for $Path."
    }
    if ($isTeraRelaySignature -and -not $signature.TimeStamperCertificate) {
        throw "The TeraRelay signature is missing its RFC 3161 timestamp: $Path"
    }
    $verification = & $signtoolPath verify /pa /all /v $Path 2>&1
    if ($LASTEXITCODE -ne 0) {
        $detail = ($verification | Out-String).Trim()
        throw "SignTool trust verification failed for $Path`: $detail"
    }
    Write-Host ("Authenticode OK: {0}; signer={1}; timestamped={2}" -f $Path, $signature.SignerCertificate.Subject, [bool]$signature.TimeStamperCertificate)
}

Assert-Authenticode -Path $application -RequireTeraRelayPublisher $true
foreach ($installer in $installers) {
    if ($installer.Length -le 0) {
        throw "The NSIS installer is empty: $($installer.FullName)"
    }
    Assert-Authenticode -Path $installer.FullName -RequireTeraRelayPublisher $true
}

$helperDirectory = Join-Path (Get-Location) 'src-tauri\resources\remote-import'
$requiredHelpers = @('yt-dlp.exe', 'deno.exe', 'ffmpeg.exe', 'ffprobe.exe', 'aria2c.exe', 'gallery-dl.exe')
foreach ($name in $requiredHelpers) {
    $path = Join-Path $helperDirectory $name
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Required bundled Windows helper is missing: $name"
    }
    Assert-Authenticode -Path $path -RequireTeraRelayPublisher $false
}
