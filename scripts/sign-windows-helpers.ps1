[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$CertificateThumbprint,
    [string]$TimestampUrl = 'http://timestamp.digicert.com'
)

$ErrorActionPreference = 'Stop'
$CertificateThumbprint = ($CertificateThumbprint -replace '\s', '').ToUpperInvariant()
if ($CertificateThumbprint -notmatch '^[A-F0-9]{40}$') {
    throw 'The Windows signing certificate thumbprint is invalid.'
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

$helperDirectory = Join-Path (Get-Location) 'src-tauri\resources\remote-import'
$required = @('yt-dlp.exe', 'deno.exe', 'ffmpeg.exe', 'ffprobe.exe', 'aria2c.exe', 'gallery-dl.exe')
foreach ($name in $required) {
    $path = Join-Path $helperDirectory $name
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
        throw "Required Windows Remote Import helper is missing: $name"
    }
    $signature = Get-AuthenticodeSignature -FilePath $path
    if ($signature.Status -eq 'NotSigned') {
        & $signtoolPath sign /sha1 $CertificateThumbprint /fd SHA256 /tr $TimestampUrl /td SHA256 /d 'TeraRelay bundled helper' $path
        if ($LASTEXITCODE -ne 0) {
            throw "SignTool failed to sign helper $name with exit code $LASTEXITCODE."
        }
        $signature = Get-AuthenticodeSignature -FilePath $path
    }
    if ($signature.Status -ne 'Valid') {
        throw "Remote Import helper $name has an invalid Authenticode signature: $($signature.Status)"
    }
    Write-Host ("Verified helper {0}; publisher {1}" -f $name, $signature.SignerCertificate.Subject)
}
