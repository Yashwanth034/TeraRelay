[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$CertificateBase64,
    [Parameter(Mandatory = $true)]
    [string]$CertificatePassword,
    [Parameter(Mandatory = $true)]
    [string]$ConfigPath,
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    [switch]$PreviewOnly
)

$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($CertificateBase64) -or [string]::IsNullOrWhiteSpace($CertificatePassword)) {
    throw 'A PFX certificate and password are required for a signed Windows release.'
}
if ($TimestampUrl -notmatch '^https?://') {
    throw 'The Authenticode timestamp URL must use HTTP or HTTPS.'
}

$pfxPath = Join-Path $env:RUNNER_TEMP ("terarelay-signing-{0}.pfx" -f [guid]::NewGuid().ToString('N'))
try {
    $bytes = [Convert]::FromBase64String(($CertificateBase64 -replace '\s', ''))
    if ($bytes.Length -lt 1024) {
        throw 'The supplied PFX payload is unexpectedly small.'
    }
    [IO.File]::WriteAllBytes($pfxPath, $bytes)
    $securePassword = ConvertTo-SecureString -String $CertificatePassword -Force -AsPlainText
    $imported = @(Import-PfxCertificate -FilePath $pfxPath -CertStoreLocation 'Cert:\CurrentUser\My' -Password $securePassword)
    $now = Get-Date
    $signingCertificates = @($imported | Where-Object {
        $candidate = $_
        $ekuExtension = @($candidate.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.37' } | Select-Object -First 1)
        $hasCodeSigningEku = $false
        if ($ekuExtension.Count -gt 0) {
            $eku = [Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension]$ekuExtension[0]
            $hasCodeSigningEku = @($eku.EnhancedKeyUsages | ForEach-Object { $_.Value }) -contains '1.3.6.1.5.5.7.3.3'
        }
        $candidate.HasPrivateKey -and
            $candidate.NotBefore -le $now -and
            $candidate.NotAfter -gt $now -and
            $hasCodeSigningEku
    })
    if ($signingCertificates.Count -ne 1) {
        throw "The PFX must contain exactly one currently valid certificate with a private key and Code Signing EKU; found $($signingCertificates.Count)."
    }

    $certificate = $signingCertificates[0]
    $rsaPrivateKey = [Security.Cryptography.X509Certificates.RSACertificateExtensions]::GetRSAPrivateKey($certificate)
    if (-not $rsaPrivateKey) {
        throw 'The Windows Authenticode signing certificate must have an RSA private key.'
    }
    $rsaPrivateKey.Dispose()

    $basicConstraints = @($certificate.Extensions | Where-Object { $_.Oid.Value -eq '2.5.29.19' } | Select-Object -First 1)
    if ($basicConstraints.Count -gt 0 -and ([Security.Cryptography.X509Certificates.X509BasicConstraintsExtension]$basicConstraints[0]).CertificateAuthority) {
        throw 'A CA certificate cannot be used as the TeraRelay signing identity.'
    }

    $chain = [Security.Cryptography.X509Certificates.X509Chain]::new()
    $chain.ChainPolicy.RevocationMode = [Security.Cryptography.X509Certificates.X509RevocationMode]::Online
    $chain.ChainPolicy.RevocationFlag = [Security.Cryptography.X509Certificates.X509RevocationFlag]::ExcludeRoot
    $chain.ChainPolicy.UrlRetrievalTimeout = [TimeSpan]::FromSeconds(30)
    if (-not $chain.Build($certificate)) {
        $chainStatus = ($chain.ChainStatus | ForEach-Object { $_.Status.ToString() + ': ' + $_.StatusInformation.Trim() }) -join '; '
        throw "The Windows signing certificate chain is not trusted or cannot be checked: $chainStatus"
    }

    $resolvedConfig = [IO.Path]::GetFullPath($ConfigPath)
    $configDirectory = Split-Path -Parent $resolvedConfig
    if (-not (Test-Path -LiteralPath $configDirectory -PathType Container)) {
        throw "Signing config directory does not exist: $configDirectory"
    }
    $bundle = [ordered]@{
            targets = @('nsis')
            windows = [ordered]@{
                certificateThumbprint = $certificate.Thumbprint
                digestAlgorithm = 'sha256'
                timestampUrl = $TimestampUrl
                tsp = $true
                nsis = [ordered]@{
                    installMode = 'currentUser'
                }
            }
        }
    if ($PreviewOnly) {
        $bundle.createUpdaterArtifacts = $false
    }
    $config = [ordered]@{ bundle = $bundle }
    $json = $config | ConvertTo-Json -Depth 8
    [IO.File]::WriteAllText($resolvedConfig, $json + [Environment]::NewLine, [Text.UTF8Encoding]::new($false))
    Write-Output $certificate.Thumbprint
}
finally {
    Remove-Item -LiteralPath $pfxPath -Force -ErrorAction SilentlyContinue
}
