# SPDX-License-Identifier: MPL-2.0
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'Runner only' }
$env:VERSION = $env:MAKTAB_SETUP_VERSION = $env:MAKTAB_UNINSTALL_VERSION = '1.2.3'
$env:HOMEPAGE = $env:MAKTAB_SETUP_URL = 'https://example.org/fixture'
$env:MAKTAB_SETUP_BRAND = 'shara2e7'
$env:MAKTAB_SETUP_UNINSTALLER_NAME = $env:MAKTAB_UNINSTALL_NAME = 'uninstall.exe'
Add-Type -AssemblyName System.Drawing
$together = Join-Path $env:RUNNER_TEMP 'setups-together'
New-Item -ItemType Directory -Path $together | Out-Null
# Leaves the setup in target/debug, and a copy for the test of all at once.
function New-FixtureSetup([string]$name, [string]$layout) {
    $versioned = $layout -eq 'versioned'
    $env:APP = $name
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
    Copy-Item target/debug/maktab-setup.exe "$together/${name}Setup.exe"
}
foreach ($layout in 'flat', 'versioned') {
    $versioned = $layout -eq 'versioned'
    New-FixtureSetup $(if ($versioned) { 'KitVersionedTest' } else { 'KitFlatTest' }) $layout
    foreach ($recovery in $false, $true) {
        Write-Host "Testing $layout uninstall, recovery=$recovery"
        & "$PSScriptRoot/test-setup.ps1" -Setup target/debug/maktab-setup.exe -UnsignedFixture -Versioned:$versioned -Recovery:$recovery
    }
}
New-FixtureSetup 'KitSecondFlatTest' 'flat'
New-FixtureSetup 'KitSecondVersionedTest' 'versioned'
& "$PSScriptRoot/test-setups-together.ps1" -Folder $together
