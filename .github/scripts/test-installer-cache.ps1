# SPDX-License-Identifier: MPL-2.0
# Tests how the signing action chooses, checks and throws away an installer. It
# needs no secret and no network, and installs nothing: a signed program of the
# system stands for the installer.
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$action = Join-Path $PSScriptRoot '../actions/certum-sign'
. (Join-Path $action 'installer.ps1')

$dir = Join-Path ([IO.Path]::GetTempPath()) "installer-cache-$PID"
$source = (Get-Process -Id $PID).Path
$sha = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
$file = Join-Path $dir 'cached/installer.exe'
$script:calls = 0

function Assert($Is, $Expected, [string]$What) {
    if ("$Is" -cne "$Expected") { throw "${What}: '$Is' and not '$Expected'" }
    Write-Host "ok: $What"
}
# An empty cache, or one with this in it.
function Reset([scriptblock]$Put = {}) {
    if (Test-Path -LiteralPath $dir) { Remove-Item -LiteralPath $dir -Recurse -Force }
    New-Item -ItemType Directory -Path (Split-Path $file) -Force | Out-Null
    $script:calls = 0
    & $Put
}
function Get-It([scriptblock]$Download, [string]$Hash = $sha, [string]$Signer = 'Microsoft', [double]$Minutes = 1) {
    try { Get-Installer $file $Hash $Signer $Download @(0, 0, 0, 0, 0) $Minutes } catch { "refused: $($_.Exception.Message)" }
}
$good = { param($to) $script:calls++; Copy-Item -LiteralPath $source -Destination $to }
$altered = { param($to) $script:calls++; Copy-Item -LiteralPath $source -Destination $to; Add-Content -LiteralPath $to -Value 'x' }
$silent = { param($to) $script:calls++; Set-Content -LiteralPath $to -Value 'a part'; throw 'no answer' }

try {
    Reset { & $good $file; $script:calls = 0 }
    Assert (Get-It $silent) 'cache' 'a good file in the cache is taken'
    Assert $calls 0 'and nothing is downloaded'

    Reset
    Assert (Get-It $good) 'download' 'with an empty cache it is downloaded'
    Assert $calls 1 'once'
    Assert (Get-InstallerFault $file $sha 'Microsoft') '' 'and is there, checked'

    Reset { & $altered $file; $script:calls = 0 }
    Assert (Get-It $good) 'download' 'an altered file in the cache is replaced'
    Assert $calls 1 'by one download'
    Assert (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash $sha 'with the right file'

    Reset { & $altered $file; $script:calls = 0 }
    Assert ((Get-It $silent) -like 'refused: *no answer') True 'an altered file is not used when the site is silent'
    Assert $calls 6 'after 6 tries'
    Assert (Test-Path -LiteralPath $file) False 'and no file is left'

    Reset
    Assert ((Get-It $altered) -like 'refused: *is not the pinned*') True 'an altered download is refused'
    Assert $calls 6 'each time'
    Assert (Test-Path -LiteralPath $file) False 'and no file is left'

    Reset
    $late = { param($to) if ($script:calls -lt 5) { & $silent $to } else { & $good $to } }
    Assert (Get-It $late) 'download' 'the sixth try can succeed'
    Assert $calls 6 'and is the last'

    # All tries together have a limit, and each gets what is left of it.
    Reset
    Assert ((Get-It $silent -Minutes 0) -like 'refused: No installer after 1 tries*') True 'without time left there is no other try'
    Reset
    $times = { param($to, $seconds) $script:left = $seconds; & $good $to }
    Assert (Get-It $times -Minutes 60) 'download' 'a long limit'
    Assert $script:left 300 'gives a try 5 minutes'
    Reset
    Assert (Get-It $times -Minutes 1) 'download' 'a short limit'
    Assert ($script:left -gt 30 -and $script:left -le 60) True 'gives it what is left'

    # Only the installer stays in its folder.
    Reset { & $good $file; Set-Content -LiteralPath (Join-Path (Split-Path $file) 'other.dll') -Value 'x'
        New-Item -ItemType Directory -Path (Join-Path (Split-Path $file) 'more/inside') | Out-Null; $script:calls = 0 }
    Assert (Get-It $silent) 'cache' 'a good file is taken with others beside it'
    Assert ((Get-ChildItem -LiteralPath (Split-Path $file) -Force).Name -join ',') 'installer.exe' 'and the others are deleted'

    # What cannot be checked counts as a bad file.
    Reset { New-Item -ItemType Directory -Path (Join-Path $file 'inside') | Out-Null }
    Assert (Get-It $good) 'download' 'a folder of that name is replaced'
    Assert (Get-InstallerFault $file $sha 'Microsoft') '' 'by the right file'
    Reset { & $good $file; $script:calls = 0 }
    $lock = [IO.File]::Open($file, 'Open', 'Read', 'None')
    try { Assert ((Get-It $good) -like 'refused: *') True 'a locked file is not used' } finally { $lock.Dispose() }
    Assert $calls 0 'and nothing is downloaded over it'
    Assert (Get-It $good) 'cache' 'when it is free again it is taken'

    # The hash alone is not enough.
    Reset { & $good $file; $script:calls = 0 }
    Assert ((Get-It $good -Signer 'Asseco|Certum') -like 'refused: *it is signed by *Microsoft*') True 'another signer is refused'
    Assert (Test-Path -LiteralPath $file) False 'and no file is left'
    $unsigned = { param($to) Set-Content -LiteralPath $to -Value 'no signature' }
    Reset { & $unsigned $file }
    $plain = (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash
    Assert ((Get-It $unsigned -Hash $plain) -like 'refused: *signature is not valid*') True 'a file without a signature is refused'
    Assert (Test-Path -LiteralPath $file) False 'and no file is left'

    # What the workflow steps get to find the cache.
    Reset
    $env:GITHUB_OUTPUT = Join-Path $dir 'output'
    & (Join-Path $action 'simplysign.ps1') locate
    $output = Get-Content -LiteralPath $env:GITHUB_OUTPUT
    Assert ([bool]($output -cmatch '^key=simplysign-[0-9.]+-[0-9a-f]{64}$')) True 'the key has the version and the hash'
    Assert ([bool]($output -cmatch '^folder=.+')) True 'there is a folder'
    Assert ([bool]($output -cmatch '^needed=(true|false)$')) True 'it says whether the installer is needed'

    # A damaged copy from the start of the job is not one: the cache is asked.
    $temp = $env:RUNNER_TEMP
    try {
        $env:RUNNER_TEMP = $dir
        $copy = Join-Path $dir 'simplysign-installer'
        New-Item -ItemType Directory -Path $copy | Out-Null
        $version = ((Get-Content -LiteralPath $env:GITHUB_OUTPUT) -cmatch '^key=')[0].Split('-')[1]
        Set-Content -LiteralPath (Join-Path $copy "SimplySignDesktop-$version.msi") -Value 'damaged'
        Remove-Item -LiteralPath $env:GITHUB_OUTPUT
        & (Join-Path $action 'simplysign.ps1') locate
        Assert ([bool]((Get-Content -LiteralPath $env:GITHUB_OUTPUT) -cmatch '^needed=true$')) True 'a damaged copy does not count'
        Assert (Test-Path -LiteralPath $copy) False 'and is deleted'

        # An entry is unpacked as the action for caches does it, with the options
        # from locate. Names with other folders in them stay in the one folder.
        $tar = "$env:ProgramFiles\Git\usr\bin\tar.exe"
        $entry = Join-Path $dir 'entry.tar'
        $names = "SimplySignDesktop-$version.msi"
        python (Join-Path $PSScriptRoot 'make_test_entry.py') $entry (Join-Path $dir 'outside') $names
        if ($LASTEXITCODE) { throw 'No test entry' }
        $output = Get-Content -LiteralPath $env:GITHUB_OUTPUT
        $options = ($output -cmatch '^tar-options=')[0].Substring('tar-options='.Length)
        $unpacked = ($output -cmatch '^unpacked=')[0].Substring('unpacked='.Length)
        $seen = @{}
        # Without the options, with them in another locale, and as the action does.
        foreach ($case in @('none', '', 'C'), @('utf8', $options, 'C.UTF-8'), @('action', $options, 'C')) {
            $work = Join-Path $dir "work/a/$($case[0])"
            New-Item -ItemType Directory -Path $work, (Join-Path $dir 'outside') -Force | Out-Null
            $env:TAR_OPTIONS = $case[1]
            $env:LC_ALL = $case[2]
            $env:MSYS = 'winsymlinks:nativestrict'
            # Its messages are no errors here: some entries cannot be made.
            & $tar -xf $entry.Replace('\', '/') -P -C $work.Replace('\', '/') --force-local *> (Join-Path $dir 'tar.txt')
            $env:TAR_OPTIONS = $env:LC_ALL = $env:MSYS = $null
            $outside = @(Get-ChildItem -LiteralPath (Join-Path $dir 'outside') -Recurse -File) + @(Get-ChildItem -LiteralPath (Join-Path $dir 'work') -Recurse -File |
                Where-Object { -not $_.FullName.Contains($unpacked) })
            $seen[$case[0]] = @($outside | ForEach-Object Name) -join ','
            Write-Host "$($case[0]): $($seen[$case[0]])"
            foreach ($file in $outside) { Remove-Item -LiteralPath $file.FullName -Force }
        }
        Assert ($seen['none'] -match 'above.txt' -and $seen['none'] -match 'drive.txt') True 'without the options, the test entry writes in other folders'
        Assert ($seen['utf8'] -match 'byte.txt') True 'in another locale, one name still does'
        Assert $seen['action'] '' 'as the action does it, none does'
        $last = $work
        # They did land, in the one folder: the test is not of an empty one.
        $inside = @(Get-ChildItem -LiteralPath (Join-Path $last $unpacked) -File -Force | ForEach-Object Name)
        Write-Host "inside: $($inside -join ',')"
        foreach ($name in $names, 'above.txt', 'drive.txt', 'byte.txt') { Assert ($inside -ccontains $name) True "$name is in the one folder" }
        & (Join-Path $action 'simplysign.ps1') take (Join-Path $last $unpacked)
        Assert (@(Get-ChildItem -LiteralPath $copy -Force | ForEach-Object Name) -join ',') $names 'only the installer is taken from it'
        Assert (Test-Path -LiteralPath (Join-Path $last $unpacked)) False 'and the rest is deleted'
        $global:LASTEXITCODE = 0
    } finally { $env:RUNNER_TEMP = $temp }
} finally {
    if (Test-Path -LiteralPath $dir) { Remove-Item -LiteralPath $dir -Recurse -Force }
}
