# SPDX-License-Identifier: MPL-2.0
# An older installed Maktab updates itself, with nobody clicking anything.
#   Local      to a newer build from a server on this computer, and not to one
#              that ends at once (debug builds, which take unsigned files there)
#   Signed     to the signed file -Setup, from a server on this computer
#   Published  to the release that is really out, from GitHub
param(
    [Parameter(Mandatory, Position = 0)][ValidateSet('Local', 'Signed', 'Published')][string]$Mode,
    [string]$Setup, [string]$Uninstaller, [string]$TargetDir = 'target', [switch]$Release,
    # Wait for GitHub's limit instead of skipping the test.
    [switch]$MustRun
)
$ErrorActionPreference = 'Stop'
if ($env:GITHUB_ACTIONS -ne 'true' -or $env:RUNNER_OS -ne 'Windows') { throw 'Runner only' }
$root = Join-Path $env:LOCALAPPDATA 'Programs\Maktab'
$exe = Join-Path $root 'current\Maktab.exe'
$marker = Join-Path $root 'current\.maktab-version'
$updates = Join-Path $env:LOCALAPPDATA 'MaktabSetup'
$log = Join-Path ([IO.Path]::GetTempPath()) 'maktab-suite-setup.log'
$work = Join-Path $env:RUNNER_TEMP "maktab-update-$Mode"
if (Test-Path $root) { throw "$root is already there" }
New-Item -ItemType Directory $work, "$work\feed" | Out-Null

function Get-Limit { (Invoke-RestMethod https://api.github.com/rate_limit).resources.core }
if ($Mode -eq 'Published') {
    $headers = if ($env:GH_TOKEN) { @{ Authorization = "Bearer $env:GH_TOKEN" } } else { @{} }
    $latest = (Invoke-RestMethod https://api.github.com/repos/Hamza-Labs-Core/Maktab-Kit/releases/latest -Headers $headers).tag_name.TrimStart('v')
    $bad = Get-Content .github/known-bad-releases.txt | ForEach-Object { ($_ -replace '#.*').Trim().TrimStart('v') } | Where-Object { $_ }
    if ($latest -in $bad) {
        Write-Output "::warning::Not tested: the published $latest is listed in .github/known-bad-releases.txt"
        exit 0
    }
    # The program itself asks without a token, which GitHub limits for each address.
    $limit = Get-Limit
    if ($limit.remaining -lt 5 -and !$MustRun) {
        Write-Output "::warning::Not tested: GitHub's limit for this runner's address is used up"
        exit 0
    }
    if ($limit.remaining -lt 5) {
        $seconds = $limit.reset - [DateTimeOffset]::UtcNow.ToUnixTimeSeconds() + 10
        Write-Host "GitHub's limit is used up. Waiting $seconds s"
        Start-Sleep ([Math]::Max(1, [Math]::Min($seconds, 3700)))
        if ((Get-Limit).remaining -lt 5) { throw "GitHub's limit for this runner's address is still used up. Run the job again" }
    }
}

# @() around it: a list of one would come out as text, and be passed letter by letter.
$profileArgs = @(if ($Release) { '--release' })
$built = Join-Path $TargetDir $(if ($Release) { 'release' } else { 'debug' })
function Build-Setup($version) {
    $env:MAKTAB_SUITE_VERSION = $version
    if (!$script:Uninstaller) {
        $env:MAKTAB_UNINSTALL_APP = 'Maktab'
        $env:MAKTAB_UNINSTALL_APP_AR = 'مكتب'
        $env:MAKTAB_UNINSTALL_LAYOUT = 'versioned'
        $env:MAKTAB_UNINSTALL_ICON = (Resolve-Path suite-setup/icons/maktab.ico).Path
        $env:MAKTAB_UNINSTALL_VERSION = $version
        cargo build --locked --target-dir $TargetDir @profileArgs -p maktab-uninstall | Out-Host
        if ($LASTEXITCODE) { throw 'Building the uninstaller failed' }
        $script:Uninstaller = "$work\uninstall.exe"
        Copy-Item "$built/maktab-uninstall.exe" $script:Uninstaller
    }
    $env:MAKTAB_SUITE_UNINSTALLER = (Resolve-Path $script:Uninstaller).Path
    cargo build --locked --target-dir $TargetDir @profileArgs -p maktab-suite-setup | Out-Host
    if ($LASTEXITCODE) { throw 'Building Maktab Setup failed' }
    Copy-Item "$built/maktab-suite-setup.exe" "$work\MaktabSetup-$version.exe"
    "$work\MaktabSetup-$version.exe"
}
# What GitHub would say if $file were the latest release.
function Publish-Locally($version, $file) {
    New-Item -ItemType Directory -Force "$work\feed\v$version" | Out-Null
    Copy-Item $file "$work\feed\v$version\MaktabSetup-windows-x64.exe"
    $asset = @{
        name = 'MaktabSetup-windows-x64.exe'; size = (Get-Item $file).Length
        digest = 'sha256:' + (Get-FileHash $file).Hash.ToLowerInvariant()
    }
    @{ tag_name = "v$version"; prerelease = $false; draft = $false; assets = @($asset) } |
        ConvertTo-Json -Depth 4 | Out-File "$work\feed\latest" -Encoding ascii
}
# Only builds for the test server may contain such an address.
function Assert-TestAddress($file, $expected) {
    $text = [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes((Resolve-Path $file)))
    if ($text.Contains('http://127.0.0.1:') -ne $expected) {
        throw "$file $(if ($expected) { 'has no' } else { 'contains a' }) test address"
    }
}
function Get-Stages { @(Get-ChildItem $updates -Directory -Filter 'maktab-suite-stage-*' -ErrorAction SilentlyContinue) }
# Every running copy: installed, first download, or the update.
function Get-Copies {
    @(Get-Process | Where-Object { $_.Path -and ($_.Path -eq $exe -or $_.Path -like "$work\*" -or $_.Path -like '*\maktab-suite-stage-*') })
}
function Test-OneWindow {
    $open = Get-Copies
    $open.Count -eq 1 -and $open[0].Path -eq $exe -and $open[0].MainWindowHandle -ne 0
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
function Remove-Installed {
    Get-Copies | Stop-Process -Force
    if (!(Test-Path "$root\current\uninstall.exe")) { return }
    $p = Start-Process "$root\current\uninstall.exe" -ArgumentList '--quiet' -PassThru
    $null = $p.Handle
    if (!$p.WaitForExit(90000) -or $p.ExitCode) { throw "The uninstaller did not end well ($($p.ExitCode))" }
    Wait-For 'Uninstalling' 60 { !(Test-Path $root) }
}
# Installs $old and expects it to become $latest by itself.
function Test-Update($old, $from, $latest) {
    if (Test-Path $log) { Remove-Item $log }
    $p = Start-Process $old -ArgumentList '--lang=ar' -PassThru
    $null = $p.Handle # keeps the exit code
    if (!$p.WaitForExit(90000)) { throw "$from did not hand over to its installed copy" }
    if ($p.ExitCode) { throw "$from ended with $($p.ExitCode)" }
    Wait-For "The update from $from to $latest" 300 {
        $problem = if (Test-Path $log) { Select-String -LiteralPath $log -Pattern "updating to $([regex]::Escape($latest))" | Select-Object -Last 1 }
        if ($problem -and $problem.Line -match 'the new version (ended|did not take over)') {
            throw "The PUBLISHED release $latest is broken: it starts and does not take over. This is not about the change under test. See 'A published version is broken' in docs/RELEASING.md. $($problem.Line)"
        }
        if ($problem) {
            $about = if ($Mode -eq 'Published') { "This is about the PUBLISHED release $latest or the network, not about the change under test. See 'A published version is broken' in docs/RELEASING.md. " }
            throw "The update to $latest was refused or could not be downloaded. $about$($problem.Line)"
        }
        (Test-Path $marker) -and (Get-Content $marker -Raw -ErrorAction SilentlyContinue) -match "^\s*$([regex]::Escape($latest))\s*$"
    }
    Wait-For 'One open window' 60 { Test-OneWindow }
    $window = (Get-Copies)[0]
    # It stays that one window and does not start over.
    Start-Sleep 15
    $open = Get-Copies
    if ($open.Count -ne 1 -or $open[0].Id -ne $window.Id) { throw "The window did not stay: $($open.Path -join ', ')" }
    $line = (Get-CimInstance Win32_Process -Filter "ProcessId = $($window.Id)").CommandLine
    if ($line -notmatch '--lang=ar') { throw "The options were lost: $line" }
}

$server = $null
$rows = @()
try {
    if ($Mode -ne 'Published') {
        $listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
        $listener.Start(); $port = $listener.LocalEndpoint.Port; $listener.Stop()
        $server = Start-Process python -ArgumentList '-m', 'http.server', $port, '--bind', '127.0.0.1', '--directory', "`"$work\feed`"" -PassThru -WindowStyle Hidden
        $env:MAKTAB_SETUP_TEST_FEED = "http://127.0.0.1:$port"
    }
    $old = Build-Setup '0.0.1'
    Assert-TestAddress $old ($Mode -ne 'Published')
    if ($Mode -eq 'Signed') { Assert-TestAddress $Setup $false }
    if ($Mode -eq 'Local') {
        # A program with a version of its own that ends at once.
        $broken = "$env:SystemRoot\System32\where.exe"
        $info = (Get-Item $broken).VersionInfo
        $version = "$($info.FileMajorPart).$($info.FileMinorPart).$($info.FileBuildPart)"
        Publish-Locally $version $broken
        $said = ''
        try { Test-Update $old '0.0.1' $version } catch { $said = "$_" }
        if ($said -notmatch 'PUBLISHED release .* is broken') { throw "A broken release was not recognized: $said" }
        if ((Get-Content $marker -Raw).Trim() -ne '0.0.1') { throw 'A broken release changed the installed copy' }
        Wait-For 'The old window stays' 30 { Test-OneWindow }
        Wait-For 'Deleting the broken download' 30 { !(Get-Stages) }
        Remove-Installed
        $rows += "| 0.0.1 | $version, which ends at once | keeps 0.0.1 open |"
        $latest = '0.0.2'
        $Setup = Build-Setup $latest
    } elseif ($Mode -eq 'Signed') {
        $info = (Get-Item $Setup).VersionInfo
        $latest = "$($info.FileMajorPart).$($info.FileMinorPart).$($info.FileBuildPart)"
    }
    if ($Mode -ne 'Published') { Publish-Locally $latest $Setup }
    Test-Update $old '0.0.1' $latest
    if ($Mode -ne 'Local') {
        $signature = Get-AuthenticodeSignature $exe
        if ($signature.Status -ne 'Valid') { throw "The installed copy is $($signature.Status)" }
    }
    # The published version may be older than the code that cleans up.
    if ($Mode -ne 'Published') { Wait-For 'Deleting the download' 60 { !(Get-Stages) } }
    $rows += "| 0.0.1 | $latest | updated, one window |"
} catch {
    if (Test-Path $log) { Get-Content $log -Tail 60 | Write-Host }
    throw
} finally {
    if ($server) { $server | Stop-Process -Force -ErrorAction SilentlyContinue }
    'UNINSTALL_APP', 'UNINSTALL_APP_AR', 'UNINSTALL_LAYOUT', 'UNINSTALL_ICON', 'UNINSTALL_VERSION', 'SUITE_VERSION', 'SUITE_UNINSTALLER', 'SETUP_TEST_FEED' |
        ForEach-Object { Remove-Item "Env:MAKTAB_$_" -ErrorAction SilentlyContinue }
    Remove-Installed
}
@("### Maktab updates itself: $Mode", '', '| Installed | Latest | Result |', '|---|---|---|') + $rows + '' |
    Out-File $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
