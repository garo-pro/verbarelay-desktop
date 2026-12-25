# Adds VerbaRelay Desktop to the Windows share window, or takes it out again.
#
# Windows asks for a signed package here, signed with a certificate the whole computer
# trusts. The one next to this script was signed with a certificate made for that one
# signature, whose private key no longer exists. Trusting it, and withdrawing the trust, needs
# an administrator's yes; the package itself is registered for the signed-in user only.
[CmdletBinding(DefaultParameterSetName = 'Install')]
param(
    [Parameter(ParameterSetName = 'Install')][switch]$Install,
    [Parameter(ParameterSetName = 'Remove', Mandatory)][switch]$Remove
)
$ErrorActionPreference = 'Stop'
$name = 'VerbaRelay.Desktop.Share'
$subject = 'CN=VerbaRelay Desktop'

$store = 'Cert:\LocalMachine\TrustedPeople'

function Invoke-Certutil([string]$arguments) {
    # Windows' own tool, so that is what the administrator question names.
    $process = Start-Process certutil.exe $arguments -Verb RunAs -WindowStyle Hidden -Wait -PassThru
    if ($process.ExitCode -ne 0) { throw "The certificate store was not changed (certutil error $($process.ExitCode))." }
}

try {
    # Windows PowerShell only loads this module by itself from its own path.
    Import-Module Appx
    Get-AppxPackage -Name $name | Remove-AppxPackage
    if ($Remove) {
        foreach ($old in Get-ChildItem $store | Where-Object Subject -EQ $subject) {
            Invoke-Certutil "-delstore TrustedPeople $($old.Thumbprint)"
        }
        exit 0
    }
    $file = Join-Path $PSScriptRoot 'VerbaRelay.Share.cer'
    $certificate = New-Object Security.Cryptography.X509Certificates.X509Certificate2 $file
    if (-not (Test-Path "$store\$($certificate.Thumbprint)")) {
        Invoke-Certutil "-addstore TrustedPeople `"$file`""
    }
    Add-AppxPackage -Path (Join-Path $PSScriptRoot 'VerbaRelay.Share.msix') -ExternalLocation (Split-Path $PSScriptRoot)
}
catch {
    [Console]::Error.WriteLine($_.Exception.Message)
    exit 1
}
