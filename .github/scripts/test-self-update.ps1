# SPDX-License-Identifier: MPL-2.0
# An installed Maktab that is older than the published release updates itself:
# the real release, from the real server, with nobody clicking anything.
param([string]$Uninstaller, [string]$TargetDir = 'target', [switch]$Release)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'Runner only' }
$old = '0.0.1'
$root = Join-Path $env:LOCALAPPDATA 'Programs\Maktab'
$exe = Join-Path $root 'current\Maktab.exe'
$marker = Join-Path $root 'current\.maktab-version'
$temp = [IO.Path]::GetTempPath()
$log = Join-Path $temp 'maktab-suite-setup.log'
if (Test-Path $root) { throw "$root is already there" }

# The program asks without a token, which GitHub limits for each address.
$left = (Invoke-RestMethod https://api.github.com/rate_limit).resources.core.remaining
if ($left -lt 5) {
    Write-Output "::warning::Not tested: GitHub answers this runner's address no more ($left requests left)"
    exit 0
}
$latest = (Invoke-RestMethod https://api.github.com/repos/Hamza-Labs-Core/Maktab-Kit/releases/latest).tag_name.TrimStart('v')

$profileArgs = if ($Release) { @('--release') } else { @() }
$built = Join-Path $TargetDir $(if ($Release) { 'release' } else { 'debug' })
$download = New-Item -ItemType Directory (Join-Path $env:RUNNER_TEMP 'maktab old')
if (!$Uninstaller) {
    $env:MAKTAB_UNINSTALL_APP = 'Maktab'
    $env:MAKTAB_UNINSTALL_APP_AR = 'مكتب'
    $env:MAKTAB_UNINSTALL_LAYOUT = 'versioned'
    $env:MAKTAB_UNINSTALL_ICON = (Resolve-Path suite-setup/icons/maktab.ico).Path
    $env:MAKTAB_UNINSTALL_VERSION = $old
    cargo build --locked --target-dir $TargetDir @profileArgs -p maktab-uninstall
    if ($LASTEXITCODE) { throw 'Building the uninstaller failed' }
    $Uninstaller = "$download/uninstall.exe"
    Copy-Item "$built/maktab-uninstall.exe" $Uninstaller
}
$env:MAKTAB_SUITE_VERSION = $old
$env:MAKTAB_SUITE_UNINSTALLER = (Resolve-Path $Uninstaller).Path
cargo build --locked --target-dir $TargetDir @profileArgs -p maktab-suite-setup
if ($LASTEXITCODE) { throw 'Building Maktab Setup failed' }
Copy-Item "$built/maktab-suite-setup.exe" "$download/MaktabSetup.exe"

function Get-Stages { @(Get-ChildItem $temp -Directory -Filter 'maktab-suite-stage-*') }
# Every running copy: installed, first download, or the update.
function Get-Copies {
    @(Get-Process | Where-Object { $_.Path -and ($_.Path -eq $exe -or $_.Path -like "$download\*" -or $_.Path -like '*\maktab-suite-stage-*') })
}
function Wait-For($what, $seconds, [scriptblock]$ready) {
    $clock = [Diagnostics.Stopwatch]::StartNew()
    while (!(& $ready)) {
        if ($clock.Elapsed.TotalSeconds -gt $seconds) {
            throw "$what did not happen in $seconds seconds. Running: $((Get-Copies).Path -join ', ')"
        }
        Start-Sleep -Milliseconds 250
    }
    Write-Host "$what after $([int]$clock.Elapsed.TotalSeconds) s"
}
$before = (Get-Stages).Name
try {
    $p = Start-Process "$download/MaktabSetup.exe" -ArgumentList '--lang=ar' -PassThru
    $null = $p.Handle # keeps the exit code
    if (!$p.WaitForExit(90000)) { throw 'The old version did not hand over' }
    if ($p.ExitCode) { throw "The old version ended with $($p.ExitCode)" }
    Wait-For "The update from $old to $latest" 300 { (Test-Path $marker) -and (Get-Content $marker -Raw).Trim() -eq $latest }
    Wait-For 'One open window' 60 {
        $open = Get-Copies
        $open.Count -eq 1 -and $open[0].Path -eq $exe -and $open[0].MainWindowHandle -ne 0
    }
    $signature = Get-AuthenticodeSignature $exe
    if ($signature.Status -ne 'Valid') { throw "The installed copy is $($signature.Status)" }
    $window = (Get-Copies)[0]
    # It stays that one window and does not start over.
    Start-Sleep 15
    $open = Get-Copies
    if ($open.Count -ne 1 -or $open[0].Id -ne $window.Id) { throw "The window did not stay: $($open.Path -join ', ')" }
    $line = (Get-CimInstance Win32_Process -Filter "ProcessId = $($window.Id)").CommandLine
    if ($line -notmatch '--lang=ar') { throw "The options were lost: $line" }
    # Published versions up to 0.9.36 do not know this folder yet.
    if ([version]$latest -gt [version]'0.9.36') {
        Wait-For 'Deleting the download' 60 { !(Get-Stages | Where-Object Name -notin $before) }
    }
} catch {
    if (Test-Path $log) { Get-Content $log -Tail 60 | Write-Host }
    throw
} finally {
    Get-Copies | Stop-Process -Force
    'APP', 'APP_AR', 'LAYOUT', 'ICON', 'VERSION' | ForEach-Object { Remove-Item "Env:MAKTAB_UNINSTALL_$_" -ErrorAction SilentlyContinue }
    Remove-Item Env:MAKTAB_SUITE_VERSION, Env:MAKTAB_SUITE_UNINSTALLER
}
$p = Start-Process (Join-Path $root 'current\uninstall.exe') -ArgumentList '--quiet' -PassThru
$null = $p.Handle
if (!$p.WaitForExit(90000) -or $p.ExitCode) { throw "The uninstaller did not end well ($($p.ExitCode))" }
@('### Maktab updates itself', '', '| Before | After | Windows |', '|---|---|---|', "| $old | $latest | 1 |", '') |
    Out-File $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
