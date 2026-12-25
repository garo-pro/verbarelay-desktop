# Fetches libclang, which wxDragon's build needs, into tools\libclang. Run once after cloning.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$target = Join-Path (Split-Path $PSScriptRoot) 'tools\libclang'
if (Test-Path (Join-Path $target 'libclang.dll')) { Write-Output 'libclang is there already.'; exit 0 }
$temp = Join-Path $env:TEMP ('libclang-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force $target, $temp | Out-Null
try {
    # The wheel on PyPI is a zip with just the DLL in it; its address and hash come from PyPI.
    $wheel = (Invoke-RestMethod 'https://pypi.org/pypi/libclang/json').urls | Where-Object filename -Like '*win_amd64.whl' | Select-Object -First 1
    if (-not $wheel) { throw 'PyPI has no libclang for 64-bit Windows.' }
    $zip = Join-Path $temp 'libclang.zip'
    Invoke-WebRequest -UseBasicParsing $wheel.url -OutFile $zip
    if ((Get-FileHash $zip -Algorithm SHA256).Hash -ne $wheel.digests.sha256) { throw 'The download is damaged.' }
    Expand-Archive $zip (Join-Path $temp 'wheel')
    Get-ChildItem (Join-Path $temp 'wheel') -Recurse -Filter libclang.dll | Copy-Item -Destination $target
    Write-Output "libclang is in $target."
}
finally { Remove-Item -Recurse -Force $temp }
