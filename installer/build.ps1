# Builds the release binary and the Setup .exe into dist\.
# Needs Rust and Inno Setup 6 (winget install JRSoftware.InnoSetup).
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)

cargo build --release
if ($LASTEXITCODE) { exit $LASTEXITCODE }

# The fast background-removal model ships with the installer.
$model = 'target\release\models\u2netp.onnx'
if (-not (Test-Path $model)) {
    New-Item -ItemType Directory -Force (Split-Path $model) | Out-Null
    curl.exe -sSL --fail -o $model 'https://github.com/danielgatis/rembg/releases/download/v0.0.0/u2netp.onnx'
    if ($LASTEXITCODE) { exit $LASTEXITCODE }
}

$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$iscc = @(
    "$env:LOCALAPPDATA\Programs\Inno Setup 6\ISCC.exe",
    "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
    "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
) | Where-Object { Test-Path $_ } | Select-Object -First 1
if (-not $iscc) { throw 'Inno Setup 6 not found. Install it with: winget install JRSoftware.InnoSetup' }

& $iscc "/DAppVersion=$version" installer\ascii2video.iss
exit $LASTEXITCODE
