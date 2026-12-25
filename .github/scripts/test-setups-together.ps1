# SPDX-License-Identifier: MPL-2.0
# Several setups at the same time, as Maktab Setup starts them: a first install,
# an update over it, and all the uninstallers at once.
param([Parameter(Mandatory)][string]$Folder, [int]$Rounds = 3)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'Runner only' }
$setups = @(Get-ChildItem -LiteralPath $Folder -Filter '*Setup.exe')
if ($setups.Count -lt 4) { throw "Only $($setups.Count) setups in $Folder" }
$programs = Join-Path $env:LOCALAPPDATA 'Programs'
$apps = foreach ($setup in $setups) {
    $name = $setup.BaseName -replace 'Setup$', ''
    $root = Join-Path $programs $name
    [pscustomobject]@{
        Name  = $name
        Setup = $setup.FullName
        Dir   = if ($name -match 'Versioned') { Join-Path $root 'current' } else { $root }
        Files = Join-Path $env:RUNNER_TEMP $name
        Link  = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs\$name.lnk"
        Key   = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\HamzaLabs.$name"
    }
}
# Starts one program per app and waits for all of them.
function Invoke-Together([scriptblock]$Program) {
    $running = foreach ($app in $apps) {
        $p = Start-Process (& $Program $app) -ArgumentList '--quiet' -PassThru
        $null = $p.Handle # keeps the exit code
        [pscustomobject]@{ Name = $app.Name; Process = $p }
    }
    $clock = [Diagnostics.Stopwatch]::StartNew()
    foreach ($one in $running) {
        $left = [Math]::Max(1, 120000 - $clock.ElapsedMilliseconds)
        if (!$one.Process.WaitForExit([int]$left)) { throw "$($one.Name) did not end" }
        if ($one.Process.ExitCode) { throw "$($one.Name) ended with $($one.Process.ExitCode)" }
    }
    $begin = ($running.Process.StartTime | Measure-Object -Maximum).Maximum
    $end = ($running.Process.ExitTime | Measure-Object -Minimum).Minimum
    return $begin -lt $end
}
$overlapped = 0
foreach ($round in 1..$Rounds) {
    foreach ($step in 'install', 'update') {
        if (Invoke-Together { param($app) $app.Setup }) { $overlapped++ }
        foreach ($app in $apps) {
            $what = "$($app.Name), $step in round $round"
            foreach ($file in Get-ChildItem -LiteralPath $app.Files -File -Force) {
                $copy = Join-Path $app.Dir $file.Name
                if (!(Test-Path -LiteralPath $copy)) { throw "${what}: no $copy" }
                if ((Get-FileHash $copy).Hash -ne (Get-FileHash $file.FullName).Hash) { throw "${what}: $copy differs" }
            }
            if (!(Test-Path -LiteralPath $app.Link)) { throw "${what}: no Start menu shortcut" }
            $target = (New-Object -ComObject WScript.Shell).CreateShortcut($app.Link).TargetPath
            if ($target -ne (Join-Path $app.Dir "$($app.Name).exe")) { throw "${what}: the shortcut points at $target" }
            $entry = Get-ItemProperty -LiteralPath $app.Key
            if ($entry.DisplayVersion -ne '1.2.3') { throw "${what}: Installed apps shows version $($entry.DisplayVersion)" }
            if (!$entry.UninstallString.Contains($app.Dir)) { throw "${what}: Installed apps removes with $($entry.UninstallString)" }
        }
    }
    $null = Invoke-Together { param($app) Join-Path $app.Dir 'uninstall.exe' }
    # Copies in %TEMP% finish the job.
    $deadline = (Get-Date).AddSeconds(90)
    while ($left = @($apps | ForEach-Object { $_.Dir; $_.Link; $_.Key } | Where-Object { Test-Path -LiteralPath $_ })) {
        if ((Get-Date) -gt $deadline) { throw "Uninstalling in round $round left $($left -join ', ')" }
        Start-Sleep -Milliseconds 500
    }
}
if (!$overlapped) { throw 'The setups never ran at the same time' }
@('### Setups at the same time', '', "$($apps.Count) setups, $Rounds rounds of install, update and uninstall. All ran at the same moment in $overlapped of $(2 * $Rounds) runs.", '') |
    Out-File $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
