# Builds the release into dist\VerbaRelay Desktop, with the package for the share window if
# the Windows SDK is there. Changes nothing outside this folder.
# The licence notices need cargo-about (cargo install cargo-about --locked).
param([int]$Jobs = 0)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
$dist = Join-Path $root 'dist\VerbaRelay Desktop'
$work = Join-Path $root 'target\share'

Push-Location $root
try {
    $build = @('build', '--release', '--locked')
    if ($Jobs -gt 0) { $build += @('-j', $Jobs) }
    cargo @build
    if ($LASTEXITCODE -ne 0) { throw 'The build failed.' }
}
finally { Pop-Location }

New-Item -ItemType Directory -Force (Join-Path $dist 'share') | Out-Null
Copy-Item (Join-Path $root 'target\release\verbarelay-desktop.exe'), (Join-Path $root 'README.md'), (Join-Path $root 'LICENSE') $dist

# The licences of everything built into the program, which ship beside it.
if (Get-Command cargo-about -ErrorAction SilentlyContinue) {
    $crates = Join-Path $root 'target\crate-licences.txt'
    cargo about generate --locked --fail -m (Join-Path $root 'crates\app\Cargo.toml') -c (Join-Path $root 'about.toml') (Join-Path $root 'about.hbs') -o $crates
    if ($LASTEXITCODE -ne 0) { throw 'The licence notices could not be made.' }
    $utf8 = New-Object Text.UTF8Encoding $false
    $notices = [IO.File]::ReadAllText((Join-Path $root 'packaging\NOTICES-native.txt')) + "`n" + [IO.File]::ReadAllText($crates)
    [IO.File]::WriteAllText((Join-Path $dist 'THIRD-PARTY-NOTICES.txt'), $notices, $utf8)
}
else { Write-Warning 'cargo-about is not installed, so THIRD-PARTY-NOTICES.txt was not made.' }

$sdk = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\makeappx.exe" -ErrorAction SilentlyContinue |
    Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1
if (-not $sdk) {
    Remove-Item -Recurse -Force (Join-Path $dist 'share')
    Write-Output "Done, without the share window: that needs the Windows SDK. Everything is in $dist."
    exit 0
}

if (Test-Path $work) { Remove-Item -Recurse -Force $work }
$content = Join-Path $work 'content'
New-Item -ItemType Directory -Force $content | Out-Null
# The program's own list of file types, so the two cannot differ.
$source = Get-Content -Raw (Join-Path $root 'crates\core\src\server.rs')
if ($source -notmatch '(?s)EXTENSIONS: &\[&str\] = &\[(.*?)\]') { throw 'The list of file types was not found.' }
$types = [regex]::Matches($Matches[1], '"(\w+)"') | ForEach-Object { "<uap:FileType>.$($_.Groups[1].Value)</uap:FileType>" }
$manifest = (Get-Content -Raw (Join-Path $root 'packaging\share\AppxManifest.xml')).Replace('<!-- EXTENSIONS -->', $types -join '')
[IO.File]::WriteAllText((Join-Path $content 'AppxManifest.xml'), $manifest)

Add-Type -AssemblyName System.Drawing
foreach ($size in 44, 150) {
    $image = New-Object Drawing.Bitmap $size, $size
    $graphics = [Drawing.Graphics]::FromImage($image)
    $graphics.SmoothingMode = 'AntiAlias'
    $brush = New-Object Drawing.SolidBrush ([Drawing.Color]::FromArgb(60, 150, 230))
    $graphics.FillEllipse($brush, 1, 1, $size - 3, $size - 3)
    $graphics.Dispose()
    $image.Save((Join-Path $content "logo$size.png"), [Drawing.Imaging.ImageFormat]::Png)
    $image.Dispose()
}

$msix = Join-Path $work 'VerbaRelay.Share.msix'
# /nv: the program named in the manifest is deliberately not in the package.
$output = & $sdk.FullName pack /o /d $content /nv /p $msix
if ($LASTEXITCODE -ne 0) { throw ($output -join "`n") }

# A certificate for this one signature. It never enters a certificate store, and its private
# key is gone when this script ends.
$key = [Security.Cryptography.RSA]::Create(3072)
$request = New-Object Security.Cryptography.X509Certificates.CertificateRequest 'CN=VerbaRelay Desktop', $key,
    ([Security.Cryptography.HashAlgorithmName]::SHA256), ([Security.Cryptography.RSASignaturePadding]::Pkcs1)
$request.CertificateExtensions.Add((New-Object Security.Cryptography.X509Certificates.X509BasicConstraintsExtension $false, $false, 0, $true))
$request.CertificateExtensions.Add((New-Object Security.Cryptography.X509Certificates.X509KeyUsageExtension 'DigitalSignature', $true))
$usages = New-Object Security.Cryptography.OidCollection
[void]$usages.Add((New-Object Security.Cryptography.Oid '1.3.6.1.5.5.7.3.3'))
$request.CertificateExtensions.Add((New-Object Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension $usages, $true))
$certificate = $request.CreateSelfSigned([DateTimeOffset]::Now.AddDays(-1), [DateTimeOffset]::Now.AddYears(10))
$password = [guid]::NewGuid().ToString('N')
$pfx = Join-Path $work 'signing.pfx'
try {
    [IO.File]::WriteAllBytes($pfx, $certificate.Export('Pfx', $password))
    $output = & (Join-Path $sdk.DirectoryName 'signtool.exe') sign /fd SHA256 /f $pfx /p $password $msix
    if ($LASTEXITCODE -ne 0) { throw ($output -join "`n") }
}
finally { if (Test-Path $pfx) { Remove-Item -Force $pfx } }

Copy-Item $msix, (Join-Path $root 'packaging\share\share-target.ps1') (Join-Path $dist 'share')
[IO.File]::WriteAllBytes((Join-Path $dist 'share\VerbaRelay.Share.cer'), $certificate.Export('Cert'))
Write-Output "Done. Everything is in $dist."
