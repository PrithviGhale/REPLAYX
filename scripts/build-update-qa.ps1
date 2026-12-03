# Builds a local QA candidate of an in-app update. Nothing is published.
#
# 1. Builds the NSIS installer exactly as a release does (scripts/build-rc.ps1:
#    staged Native worker, pinned FFmpeg runtime, no default features).
# 2. Signs those exact installer bytes with the Tauri updater key, for exactly
#    this version (the app requires a version-bound signature).
# 3. Verifies the signature against the public key compiled into the app,
#    and checks that tampered bytes and another version are refused.
# 4. Stages the files a release carries (REPLAYX.exe, latest.json) plus
#    SHA256SUMS.txt under test-output/update-qa-<version>/.
#
# The private key and its password stay in %USERPROFILE%\.replayx-signing
# (outside the repository); they are passed to the signer through process
# environment variables and never printed or written anywhere else.
#
# Windows Authenticode signing is NOT done here. Publishing requires either a
# trusted code-signing identity (docs/development/RELEASING.md) or an
# explicitly approved unsigned exception for this version.
param(
    [string]$SigningDirectory = (Join-Path $env:USERPROFILE '.replayx-signing'),
    [string]$Repository = 'PrithviGhale/REPLAYX'
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
Push-Location $root
$previous = @{
    target = $env:CARGO_TARGET_DIR
    key = $env:TAURI_SIGNING_PRIVATE_KEY_PATH
    password = $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD
}
try {
    $version = (Get-Content package.json -Raw | ConvertFrom-Json).version
    foreach ($file in @('src-tauri/tauri.conf.json')) {
        if ((Get-Content $file -Raw | ConvertFrom-Json).version -ne $version) { throw "$file does not match package.json $version" }
    }
    if ((Select-String -Path src-tauri/Cargo.toml -Pattern '^version = "(.+)"$' | Select-Object -First 1).Matches[0].Groups[1].Value -ne $version) {
        throw "src-tauri/Cargo.toml does not match package.json $version"
    }
    $key = Join-Path $SigningDirectory 'replayx-updater.key'
    $passwordFile = Join-Path $SigningDirectory 'password.txt'
    if (!(Test-Path -LiteralPath $key) -or !(Test-Path -LiteralPath $passwordFile)) {
        throw "The updater signing key is not in $SigningDirectory."
    }

    $env:CARGO_TARGET_DIR = Join-Path $root "target/update-qa-$version"
    & (Join-Path $PSScriptRoot 'build-rc.ps1')
    $bundle = Join-Path $env:CARGO_TARGET_DIR 'release/bundle/nsis'
    $installers = @(Get-ChildItem -LiteralPath $bundle -File -Filter "*_${version}_x64-setup.exe")
    if ($installers.Count -ne 1) { throw "Expected one installer for $version in $bundle." }
    $installer = $installers[0]
    if ($installer.VersionInfo.ProductName -ne 'REPLAYX' -or $installer.VersionInfo.ProductVersion -ne $version) {
        throw 'The installer product or version does not match package.json.'
    }

    # Sign the exact bytes, bound to this version.
    $env:TAURI_SIGNING_PRIVATE_KEY_PATH = $key
    $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = (Get-Content -LiteralPath $passwordFile -Raw).Trim()
    $sig = "$($installer.FullName).sig"
    Remove-Item -LiteralPath $sig -ErrorAction SilentlyContinue
    & node node_modules/@tauri-apps/cli/tauri.js signer sign --app-version $version $installer.FullName | Out-Null
    if ($LASTEXITCODE -or !(Test-Path -LiteralPath $sig)) { throw 'Tauri update signing failed.' }
    $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $previous.password
    $env:TAURI_SIGNING_PRIVATE_KEY_PATH = $previous.key

    $verify = Join-Path $PSScriptRoot 'verify-update-signature.mjs'
    & node $verify $installer.FullName $sig --version $version
    if ($LASTEXITCODE) { throw 'The update signature does not verify against the built-in public key.' }
    # Negative controls: the verifier must refuse other bytes and another version.
    $tampered = Join-Path $env:TEMP "replayx-qa-tampered-$version.exe"
    $bytes = [IO.File]::ReadAllBytes($installer.FullName)
    $bytes[[int]($bytes.Length / 2)] = $bytes[[int]($bytes.Length / 2)] -bxor 1
    [IO.File]::WriteAllBytes($tampered, $bytes)
    $ErrorActionPreference = 'Continue'
    & node $verify $tampered $sig --version $version 2>$null | Out-Null
    $tamperedRefused = $LASTEXITCODE -ne 0
    & node $verify $installer.FullName $sig --version '9.9.9' 2>$null | Out-Null
    $versionRefused = $LASTEXITCODE -ne 0
    $ErrorActionPreference = 'Stop'
    Remove-Item -LiteralPath $tampered
    if (!$tamperedRefused -or !$versionRefused) { throw 'The verifier accepted tampered bytes or another version.' }

    # Stage what a release carries.
    $out = Join-Path $root "test-output/update-qa-$version"
    if (Test-Path -LiteralPath $out) { Remove-Item -LiteralPath $out -Recurse -Force }
    New-Item -ItemType Directory -Path $out | Out-Null
    Copy-Item -LiteralPath $installer.FullName -Destination (Join-Path $out 'REPLAYX.exe')
    Copy-Item -LiteralPath $sig -Destination (Join-Path $out 'REPLAYX.exe.sig')
    $tag = "v$version"
    $notes = $null
    $releaseNotes = Join-Path $root "docs/release-notes/$tag.md"
    if (Test-Path $releaseNotes) {
        $take = $false
        $lines = foreach ($line in Get-Content -LiteralPath $releaseNotes -Encoding utf8) {
            if ($line -match '^## ') { $take = $line -match "^## (What's New|Improvements and Fixes)\s*$"; if ($take) { $line; '' }; continue }
            if ($take -and $line.Trim()) { $line }
        }
        if ($lines) { $notes = ($lines -join "`n").Trim() }
    }
    if (!$notes) { throw "Write docs/release-notes/$tag.md with an Improvements and Fixes section first." }
    [ordered]@{
        version   = $version
        notes     = $notes
        pub_date  = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
        platforms = [ordered]@{
            'windows-x86_64' = [ordered]@{
                signature = (Get-Content -LiteralPath $sig -Raw).Trim()
                url       = "https://github.com/$Repository/releases/download/$tag/REPLAYX.exe"
            }
        }
    } | ConvertTo-Json -Depth 5 | ForEach-Object {
        [IO.File]::WriteAllText((Join-Path $out 'latest.json'), $_, (New-Object Text.UTF8Encoding $false))
    }
    $authenticode = (Get-AuthenticodeSignature -LiteralPath (Join-Path $out 'REPLAYX.exe')).Status
    $sums = foreach ($name in @('REPLAYX.exe', 'latest.json')) {
        "$((Get-FileHash -LiteralPath (Join-Path $out $name) -Algorithm SHA256).Hash.ToLower())  $name"
    }
    [IO.File]::WriteAllLines((Join-Path $out 'SHA256SUMS.txt'), [string[]]$sums)
    [pscustomobject]@{
        Version = $version
        Output = $out
        TauriSignature = 'valid, bound to this version; tampered bytes and another version refused'
        Authenticode = $authenticode
        Sha256 = ($sums -join '; ')
    }
} finally {
    $env:CARGO_TARGET_DIR = $previous.target
    $env:TAURI_SIGNING_PRIVATE_KEY_PATH = $previous.key
    $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $previous.password
    Pop-Location
}
