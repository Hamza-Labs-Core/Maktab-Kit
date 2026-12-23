# SPDX-License-Identifier: MPL-2.0
param(
    [Parameter(Mandatory)][string]$Setup,
    [switch]$UnsignedFixture,
    [switch]$Versioned,
    [switch]$Recovery
)
$ErrorActionPreference = 'Stop'
$setup = (Resolve-Path -LiteralPath $Setup).Path
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'Runner only' }
if ($UnsignedFixture -and $env:APP -notin 'KitFlatTest','KitVersionedTest') { throw 'Expected a CI fixture' }
$dir = Join-Path $env:LOCALAPPDATA "Programs\$env:APP"
$root = $dir
if ($Versioned) { $dir = Join-Path $root 'current' }
$link = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\$env:APP.lnk"
$key = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\HamzaLabs.$env:APP"
function Install-Quietly {
  $p = Start-Process $setup -ArgumentList '--quiet' -Wait -PassThru
  if ($p.ExitCode) { throw "Setup exited with $($p.ExitCode)" }
}
$rows = @()
Install-Quietly
foreach ($file in "$env:APP.exe", "$env:APP.ico", 'uninstall.exe') {
  if (-not (Test-Path -LiteralPath (Join-Path $dir $file))) { throw "$file is not in $dir" }
}
if (-not (Test-Path -LiteralPath $link)) { throw 'No Start menu shortcut' }
$target = (New-Object -ComObject WScript.Shell).CreateShortcut($link).TargetPath
if ($target -ne (Join-Path $dir "$env:APP.exe")) { throw "The shortcut points at $target" }
$entry = Get-ItemProperty -LiteralPath $key
if ($entry.DisplayVersion -ne $env:VERSION) { throw "Installed apps shows version $($entry.DisplayVersion)" }
# Text values keep their slashes; only paths get backslashes.
if ($entry.URLInfoAbout -cne $env:HOMEPAGE) { throw "Installed apps shows the home page $($entry.URLInfoAbout), not $env:HOMEPAGE" }
$rows += "| Install | $dir; shortcut; Installed apps: $($entry.DisplayName) $($entry.DisplayVersion) |"
if (!$UnsignedFixture) {
    # The copies setup put in place carry the signatures: check them there.
    & "$PSScriptRoot/../actions/certum-sign/simplysign.ps1" verify (Join-Path $dir "$env:APP.exe") (Join-Path $dir 'uninstall.exe') $setup
    $rows += "| Signatures | installed $env:APP.exe, installed uninstall.exe and the setup: valid, timestamped |"
}
# Running it again is the update path: it replaces the folder in place.
Install-Quietly
$rows += '| Update | setup over an existing install |'
$exe = Join-Path $dir 'uninstall.exe'
if ($Recovery) {
    $copy = Join-Path (Split-Path $dir) ".$env:APP-uninstall-recovery.exe"
    [IO.File]::Copy($exe, $copy, $false)
    $exe = $copy
    if (!$Versioned) {
        Set-ItemProperty -LiteralPath $key -Name UninstallString -Value ('"' + $copy + '"')
        Set-ItemProperty -LiteralPath $key -Name QuietUninstallString -Value ('"' + $copy + '" --quiet')
    }
}
$p = Start-Process $exe -ArgumentList '--quiet' -Wait -PassThru
if ($p.ExitCode) { throw "The uninstaller exited with $($p.ExitCode)" }
# The uninstaller hands over to a copy in %TEMP% that waits for it to exit.
$deadline = (Get-Date).AddSeconds(90)
while ((Test-Path -LiteralPath $dir) -or (Test-Path -LiteralPath $link) -or (Test-Path -LiteralPath $key)) {
  if ((Get-Date) -gt $deadline) { throw "Uninstall left: folder $(Test-Path $dir), shortcut $(Test-Path $link), entry $(Test-Path $key)" }
  Start-Sleep -Seconds 1
}
$allowedLocks = @(".$env:APP-setup.lock", ".$($env:APP.ToLowerInvariant())-install.lock")
Start-Sleep -Seconds 5
$left = @(Get-ChildItem (Join-Path $env:LOCALAPPDATA 'Programs') -Force -Filter ".$env:APP-*" -ErrorAction SilentlyContinue | Where-Object { $_.Name -notin $allowedLocks })
if ($Versioned) {
    if (Test-Path -LiteralPath $root) { throw "Uninstall left $root" }
    $workers = Get-ChildItem ([IO.Path]::GetTempPath()) -Directory -Filter "$($env:APP)Uninstall-*"
    foreach ($worker in $workers) {
        $left += @(Get-ChildItem $worker.FullName -Force -Filter "$($env:APP)Uninstall-*.exe")
    }
}
if ($left) { throw "Uninstall left $($left.Name -join ', ')" }
$copies = @(Get-ChildItem ([IO.Path]::GetTempPath()) -Filter "$env:APP-uninstall-*.exe" -ErrorAction SilentlyContinue)
if ($copies) { Write-Host "::warning::The uninstaller's temporary copy is still there: $($copies.Name -join ', ')" }
$rows += '| Uninstall | folder, shortcut and Installed apps entry removed |'
@('### Setup on the runner', '', '| Step | Result |', '|---|---|') + $rows + '' | Out-File $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
