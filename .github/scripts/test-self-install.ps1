# SPDX-License-Identifier: MPL-2.0
# Maktab Setup installs itself: two versions of it, started as a person would.
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'Runner only' }
$root = Join-Path $env:LOCALAPPDATA 'Programs\Maktab'
$dir = Join-Path $root 'current'
$exe = Join-Path $dir 'Maktab.exe'
$link = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs\Maktab.lnk'
$key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\HamzaLabs.Maktab'
$log = Join-Path ([IO.Path]::GetTempPath()) 'maktab-suite-setup.log'
if (Test-Path $root) { throw "$root is already there" }
$downloads = New-Item -ItemType Directory (Join-Path $env:RUNNER_TEMP 'maktab downloads')

$env:MAKTAB_UNINSTALL_APP = 'Maktab'
$env:MAKTAB_UNINSTALL_APP_AR = 'مكتب'
$env:MAKTAB_UNINSTALL_LAYOUT = 'versioned'
$env:MAKTAB_UNINSTALL_ICON = (Resolve-Path suite-setup/icons/maktab.ico).Path
foreach ($version in '7.0.1', '7.0.2') {
    $env:MAKTAB_UNINSTALL_VERSION = $env:MAKTAB_SUITE_VERSION = $version
    cargo build --locked -p maktab-uninstall
    if ($LASTEXITCODE) { throw 'Building the uninstaller failed' }
    Copy-Item target/debug/maktab-uninstall.exe "$downloads/uninstall-$version.exe"
    $env:MAKTAB_SUITE_UNINSTALLER = "$downloads/uninstall-$version.exe"
    cargo build --locked -p maktab-suite-setup
    if ($LASTEXITCODE) { throw 'Building Maktab Setup failed' }
    Copy-Item target/debug/maktab-suite-setup.exe "$downloads/MaktabSetup-$version.exe"
}

# Every running copy, installed or downloaded.
function Get-Copies { @(Get-Process | Where-Object { $_.Path -and ($_.Path -eq $exe -or $_.Path -like "$downloads\MaktabSetup*") }) }
# Start a copy and wait until it hands over. The process ID of the one window.
function Start-Copy($path, $what) {
    $p = Start-Process $path -ArgumentList '--lang=en' -PassThru
    $null = $p.Handle # keeps the exit code
    if (!$p.WaitForExit(90000)) { throw "$what did not hand over" }
    if ($p.ExitCode) { throw "$what ended with $($p.ExitCode)" }
    $open = Get-Copies
    if ($open.Count -ne 1) { throw "$what left $($open.Count) copies running: $($open.Path -join ', ')" }
    if ($open[0].Path -ne $exe) { throw "$what left $($open[0].Path) running" }
    if ($open[0].MainWindowHandle -eq 0) { throw "$what left no window" }
    Write-Host "$what`: window of process $($open[0].Id)"
    $open[0].Id
}
function Assert-Version($version) {
    $entry = Get-ItemProperty -LiteralPath $key
    if ($entry.DisplayName -ne 'Maktab' -or $entry.DisplayVersion -ne $version) { throw "Installed apps shows $($entry.DisplayName) $($entry.DisplayVersion)" }
    if ($entry.UninstallString -ne "`"$dir\uninstall.exe`"") { throw "Installed apps would run $($entry.UninstallString)" }
    $target = (New-Object -ComObject WScript.Shell).CreateShortcut($link).TargetPath
    if ($target -ne $exe) { throw "The shortcut points at $target" }
    if ((Get-FileHash $exe).Hash -ne (Get-FileHash "$downloads/MaktabSetup-$version.exe").Hash) { throw "The installed copy is not $version" }
}
$rows = @()
# An app that Maktab installed, and which it must not touch.
$app = New-Item -ItemType Directory (Join-Path $env:LOCALAPPDATA 'Programs\MaktabNeighbour')
Set-Content "$app/app.exe" 'an app'
try {
    # A folder with this name that is not ours: the download opens itself.
    New-Item -ItemType Directory $dir | Out-Null
    Set-Content $exe 'not ours'
    $p = Start-Process "$downloads/MaktabSetup-7.0.1.exe" -ArgumentList '--lang=en' -PassThru
    $clock = [Diagnostics.Stopwatch]::StartNew()
    do {
        Start-Sleep -Milliseconds 200
        $p.Refresh()
        if ($p.HasExited) { throw 'The download did not carry on by itself' }
        if ($clock.Elapsed.TotalSeconds -gt 60) { throw 'The download opened no window' }
    } while ($p.MainWindowHandle -eq 0)
    if ((Get-Content $exe) -ne 'not ours' -or (Test-Path $key) -or (Test-Path $link)) { throw 'A folder that is not ours was changed' }
    $p.Kill(); $p.WaitForExit()
    Remove-Item -Recurse $root
    $rows += '| Cannot install itself | opens from the download |'

    $first = Start-Copy "$downloads/MaktabSetup-7.0.1.exe" 'The first run'
    Assert-Version '7.0.1'
    foreach ($again in "$downloads/MaktabSetup-7.0.1.exe", $exe) {
        if ((Start-Copy $again "Starting $again again") -ne $first) { throw 'The open window was not used' }
    }
    $rows += '| First run, and again | one window, of the installed copy |'

    $second = Start-Copy "$downloads/MaktabSetup-7.0.2.exe" 'A newer download'
    if ($second -eq $first) { throw 'The old window is still open' }
    Assert-Version '7.0.2'
    if ((Start-Copy "$downloads/MaktabSetup-7.0.1.exe" 'An older download') -ne $second) { throw 'The open window was not used' }
    Assert-Version '7.0.2'
    $rows += '| Newer, then older download | updated and opened again; the older one changes nothing |'

    # The Start menu entry and the Installed apps row come back.
    Remove-Item $link
    Set-ItemProperty -LiteralPath $key DisplayVersion '7.0.1'
    if ((Start-Copy "$downloads/MaktabSetup-7.0.2.exe" 'After losing the shortcut') -ne $second) { throw 'The open window was not used' }
    Assert-Version '7.0.2'
    Remove-Item -LiteralPath $key
    if ((Start-Copy "$downloads/MaktabSetup-7.0.1.exe" 'After losing the entry') -ne $second) { throw 'The open window was not used' }
    Assert-Version '7.0.2'
    $rows += '| Shortcut or Installed apps row missing or outdated | put back |'

    $p = Start-Process "$dir\uninstall.exe" -ArgumentList '--quiet' -PassThru
    $null = $p.Handle
    if (!$p.WaitForExit(90000)) { throw 'The uninstaller did not end' }
    if ($p.ExitCode) { throw "The uninstaller ended with $($p.ExitCode)" }
    if (Get-Copies) { throw 'The window is still open' }
    $clock.Restart()
    while ((Test-Path $root) -or (Test-Path $link) -or (Test-Path $key)) {
        if ($clock.Elapsed.TotalSeconds -gt 60) { throw "Uninstall left: folder $(Test-Path $root), shortcut $(Test-Path $link), entry $(Test-Path $key)" }
        Start-Sleep -Milliseconds 500
    }
    if ((Get-Content "$app/app.exe") -ne 'an app') { throw 'Another app was changed' }
    $rows += '| Uninstall | closes the window, removes only Maktab |'
} catch {
    if (Test-Path $log) { Get-Content $log -Tail 30 | Write-Host }
    throw
} finally {
    Get-Copies | Stop-Process -Force
    Remove-Item -Recurse -Force $app
    'APP', 'APP_AR', 'LAYOUT', 'ICON', 'VERSION' | ForEach-Object { Remove-Item "Env:MAKTAB_UNINSTALL_$_" }
    Remove-Item Env:MAKTAB_SUITE_VERSION, Env:MAKTAB_SUITE_UNINSTALLER
}
@('### Maktab Setup installs itself', '', '| Step | Result |', '|---|---|') + $rows + '' | Out-File $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
