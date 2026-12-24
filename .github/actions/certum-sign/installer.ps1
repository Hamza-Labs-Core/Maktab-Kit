# SPDX-License-Identifier: MPL-2.0
# An installer from the cache or from its maker's site. Whichever it is, it is
# checked anew each time, and one that fails the check is deleted. Used by
# simplysign.ps1; tested by .github/scripts/test-installer-cache.ps1.

# Why this file must not be installed, or nothing when it is the pinned one.
function Get-InstallerFault([string]$Path, [string]$Sha256, [string]$Signer) {
    $hash = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash
    if ($hash -ne $Sha256) { return "its hash $hash is not the pinned $Sha256" }
    $sig = Get-AuthenticodeSignature -LiteralPath $Path
    if ($sig.Status -ne 'Valid') { return "its signature is not valid ($($sig.Status))" }
    if ($sig.SignerCertificate.Subject -notmatch $Signer) { return "it is signed by $($sig.SignerCertificate.Subject)" }
}

# The same, for a file that may be anything or nothing. Nothing but that file
# stays in its folder, so that nothing beside it is there when it is installed.
function Get-FolderFault([string]$Path, [string]$Sha256, [string]$Signer) {
    try {
        Get-ChildItem -LiteralPath (Split-Path $Path) -Force | Where-Object { $_.Name -ne (Split-Path $Path -Leaf) } |
            Remove-Item -Recurse -Force
        Get-InstallerFault $Path $Sha256 $Signer
    } catch { "it cannot be checked: $($_.Exception.Message)" }
}

# Leaves the checked installer at $Path, alone in its folder, and returns where
# it came from: 'cache' or 'download'. $Download gets the path to write to and the
# seconds it may take. There is one try more than there are pauses (in seconds),
# and all of them end within $Minutes. Throws when none succeeds.
function Get-Installer([string]$Path, [string]$Sha256, [string]$Signer, [scriptblock]$Download, [int[]]$Pauses, [double]$Minutes) {
    $folder = Split-Path $Path
    if (Test-Path -LiteralPath $Path) {
        $fault = Get-FolderFault $Path $Sha256 $Signer
        if (-not $fault) { return 'cache' }
        Write-Host "::warning::The installer in the cache is thrown away: $fault"
    }
    $tries = $Pauses.Count + 1
    $end = (Get-Date).AddMinutes($Minutes)
    for ($i = 1; ; $i++) {
        try {
            if (Test-Path -LiteralPath $folder) { Remove-Item -LiteralPath $folder -Recurse -Force }
            New-Item -ItemType Directory -Path $folder -Force | Out-Null
            & $Download $Path ([int][Math]::Max(1, [Math]::Min(300, ($end - (Get-Date)).TotalSeconds))) | Out-Null
            $fault = Get-FolderFault $Path $Sha256 $Signer
        } catch { $fault = $_.Exception.Message }
        if (-not $fault) { return 'download' }
        # No time for another try is the same as no try left.
        if ($i -eq $tries -or (Get-Date).AddSeconds($Pauses[$i - 1]) -ge $end) {
            Remove-Item -LiteralPath $folder -Recurse -Force -ErrorAction SilentlyContinue
            throw "No installer after $i tries: $fault"
        }
        Write-Host "Download try $i of $tries failed: $fault. The next one is in $($Pauses[$i - 1]) s"
        Start-Sleep -Seconds $Pauses[$i - 1]
    }
}
