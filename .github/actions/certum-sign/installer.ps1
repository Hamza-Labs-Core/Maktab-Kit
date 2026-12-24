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

# Leaves the checked installer at $Path and returns where it came from: 'cache'
# or 'download'. $Download gets the path to write to. There is one try more than
# there are pauses (in seconds). Throws, with no file left, when none succeeds.
function Get-Installer([string]$Path, [string]$Sha256, [string]$Signer, [scriptblock]$Download, [int[]]$Pauses) {
    if (Test-Path -LiteralPath $Path) {
        $fault = Get-InstallerFault $Path $Sha256 $Signer
        if (-not $fault) { return 'cache' }
        Write-Host "::warning::The installer in the cache is thrown away: $fault"
        Remove-Item -LiteralPath $Path -Recurse -Force
    }
    New-Item -ItemType Directory -Path (Split-Path $Path) -Force | Out-Null
    $tries = $Pauses.Count + 1
    for ($i = 1; ; $i++) {
        try {
            & $Download $Path | Out-Null
            $fault = Get-InstallerFault $Path $Sha256 $Signer
        } catch { $fault = $_.Exception.Message }
        if (-not $fault) { return 'download' }
        if (Test-Path -LiteralPath $Path) { Remove-Item -LiteralPath $Path -Force }
        if ($i -eq $tries) { throw "No installer after $tries tries: $fault" }
        Write-Host "Download try $i of $tries failed: $fault. The next one is in $($Pauses[$i - 1]) s"
        Start-Sleep -Seconds $Pauses[$i - 1]
    }
}
