# SPDX-License-Identifier: MPL-2.0
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'Runner only' }
$env:VERSION = $env:MAKTAB_SETUP_VERSION = $env:MAKTAB_UNINSTALL_VERSION = '1.2.3'
$env:HOMEPAGE = $env:MAKTAB_SETUP_URL = 'https://example.org/fixture'
$env:MAKTAB_SETUP_BRAND = 'shara2e7'
$env:MAKTAB_SETUP_UNINSTALLER_NAME = $env:MAKTAB_UNINSTALL_NAME = 'uninstall.exe'
Add-Type -AssemblyName System.Drawing
foreach ($layout in 'flat', 'versioned') {
    $versioned = $layout -eq 'versioned'
    $env:APP = if ($versioned) { 'KitVersionedTest' } else { 'KitFlatTest' }
    $env:MAKTAB_SETUP_APP = $env:MAKTAB_UNINSTALL_APP = $env:APP
    $env:MAKTAB_SETUP_LAYOUT = $env:MAKTAB_UNINSTALL_LAYOUT = $layout
    $env:MAKTAB_SETUP_REGISTRY_KEY = $env:MAKTAB_UNINSTALL_REGISTRY_KEY = "HamzaLabs.$env:APP"
    $stage = Join-Path $env:RUNNER_TEMP $env:APP
    New-Item -ItemType Directory -Path $stage | Out-Null
    $env:MAKTAB_SETUP_PAYLOAD = $null
    $package = if ($versioned) { 'maktab-uninstall' } else { 'maktab-setup' }
    cargo build --locked -p $package
    if ($LASTEXITCODE) { throw 'Building the fixture uninstaller failed' }
    Copy-Item "target/debug/$package.exe" "$stage/uninstall.exe"
    # The app is never launched. Supply a small PE and a valid shortcut icon.
    'fn main() {}' | Set-Content "$stage.rs" -Encoding utf8
    rustc --crate-name fixture "$stage.rs" -o "$stage/$env:APP.exe"
    if ($LASTEXITCODE) { throw 'Building the fixture app failed' }
    # As in a release: a program without an icon gets one, and still works.
    $icon = "$PSScriptRoot/../../suite-setup/icons/maktab.ico"
    python "$PSScriptRoot/check_icons.py" "$stage/$env:APP.exe" 2>$null
    if (!$LASTEXITCODE) { throw 'The icon check accepts a program without an icon' }
    python "$PSScriptRoot/embed_icon.py" "$stage/$env:APP.exe" $icon
    python "$PSScriptRoot/check_icons.py" "$stage/$env:APP.exe" $icon
    if ($LASTEXITCODE) { throw 'The program did not get its icon' }
    & "$stage/$env:APP.exe"
    if ($LASTEXITCODE) { throw 'The program with an icon does not start' }
    $stream = [IO.File]::Create("$stage/$env:APP.ico")
    try { [Drawing.SystemIcons]::Application.Save($stream) } finally { $stream.Dispose() }
    if ($versioned) {
        Set-Content "$stage/.$($env:APP.ToLowerInvariant())-version" $env:VERSION -Encoding ascii
    }
    $env:MAKTAB_SETUP_PAYLOAD = "$stage.tgz"
    tar -czf "$stage.tgz" -C $stage .
    if ($LASTEXITCODE) { throw 'Packing the fixture failed' }
    cargo build --locked -p maktab-setup
    if ($LASTEXITCODE) { throw 'Building the fixture setup failed' }
    foreach ($recovery in $false, $true) {
        Write-Host "Testing $layout uninstall, recovery=$recovery"
        & "$PSScriptRoot/test-setup.ps1" -Setup target/debug/maktab-setup.exe -UnsignedFixture -Versioned:$versioned -Recovery:$recovery
    }
    if ($versioned) { continue }
    # As a release makes it: built without the app, which goes in afterwards.
    $env:MAKTAB_SETUP_PAYLOAD = $null
    $env:MAKTAB_SETUP_PAYLOAD_LATER = "$stage.tgz"
    cargo build --locked -p maktab-setup
    if ($LASTEXITCODE) { throw 'Building the setup without its app failed' }
    $env:MAKTAB_SETUP_PAYLOAD_LATER = $null
    $empty = "$env:RUNNER_TEMP/setup-empty.exe"
    $full = "$env:RUNNER_TEMP/setup-full.exe"
    Copy-Item target/debug/maktab-setup.exe $empty
    $p = Start-Process $empty -ArgumentList '--quiet' -Wait -PassThru -RedirectStandardError "$env:RUNNER_TEMP/setup-empty.txt"
    if (!$p.ExitCode -or (Get-Content "$env:RUNNER_TEMP/setup-empty.txt" -Raw) -notmatch 'The app is missing') { throw 'A setup without its app did not say so' }
    python "$PSScriptRoot/embed_payload.py" $empty "$stage.tgz" $full
    if ($LASTEXITCODE) { throw 'Putting the app into the setup failed' }
    # It must refuse. What it says goes into a file: in the log it would look like an error.
    $said = "$env:RUNNER_TEMP/setup-twice.txt"
    python "$PSScriptRoot/embed_payload.py" $full "$stage.tgz" "$env:RUNNER_TEMP/setup-twice.exe" 2> $said
    if (!$LASTEXITCODE) { throw 'A setup took a second app' }
    if ((Get-Content $said -Raw) -notmatch 'has an app already') { throw "A second app was refused for another reason: $((Get-Content $said -Raw) -replace '::')" }
    Write-Host 'ok: a setup with an app takes no second one'
    & "$PSScriptRoot/test-setup.ps1" -Setup $full -UnsignedFixture
}
