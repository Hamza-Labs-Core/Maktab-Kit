# SPDX-License-Identifier: MPL-2.0
# Authenticode signing of Windows release files with the owner's Certum
# certificate in SimplySign (Certum's cloud key), for every suite app. Used by
# the certum-sign action (action.yml beside this file). Runs only on
# disposable GitHub-hosted Windows runners: never on a maintainer's machine.
# Taken from Bareed's packaging/simplysign.ps1.
#
#   simplysign.ps1 locate      say where the installer is kept and its cache key
#   simplysign.ps1 take FOLDER take the installer out of the unpacked cache entry
#   simplysign.ps1 fetch       have the checked installer there, from the cache or
#                              from Certum, without installing it
#   simplysign.ps1 install     install the pinned SimplySign Desktop, find signtool
#   simplysign.ps1 connect     log in with CERTUM_USERNAME + CERTUM_TOTP_SECRET and
#                              export MAKTAB_SIGN_THUMBPRINT (skipped when the
#                              certificate is already there from an earlier call)
#   simplysign.ps1 sign F..    sign each file (SIGN_DESCRIPTION, SIGN_URL), timestamped
#   simplysign.ps1 verify F..  check each file has a valid signature by that
#                              certificate and an RFC 3161 timestamp
#   simplysign.ps1 disconnect  close SimplySign Desktop
#
# SimplySign Desktop, once logged in, exposes the cloud key as a virtual smart
# card: the certificate shows up in Cert:\CurrentUser\My and signtool signs
# with it by thumbprint. The login takes the account name and a one-time code
# that this script computes from the TOTP seed of the SimplySign mobile app.
# Neither secret nor any code is ever printed; each is masked before use.
param(
    [Parameter(Mandatory, Position = 0)][ValidateSet('locate', 'take', 'fetch', 'install', 'connect', 'sign', 'verify', 'disconnect')][string]$Action,
    [Parameter(ValueFromRemainingArguments)][string[]]$Files,
    # The most that getting the installer may take.
    [double]$Minutes = 10
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Version = '9.4.3.90'
$Msi = "https://files.certum.eu/software/SimplySignDesktop/Windows/$Version/SimplySignDesktop-$Version-64-bit-en.msi"
$MsiSha256 = 'CE2B38EF0124A574BC08E5558726099CAAC79A7C58B8D3D712F629371FE1BCB7'
$MsiSigner = 'Asseco|Certum'
$MsiFolder = Join-Path $(if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { [IO.Path]::GetTempPath() }) 'simplysign-installer'
$MsiFile = Join-Path $MsiFolder "SimplySignDesktop-$Version.msi"
# 6 tries: about 7 minutes when the host is silent, and never more than $Minutes.
$MsiPauses = 15, 30, 45, 60, 90
$Exe = Join-Path $env:ProgramFiles 'Certum\SimplySign Desktop\SimplySignDesktop.exe'
$CodeSigning = '1.3.6.1.5.5.7.3.3'
$TimestampUrl = 'http://time.certum.pl'

. (Join-Path $PSScriptRoot 'installer.ps1')

function Set-Output([string]$Name, [string]$Value) {
    if ($env:GITHUB_OUTPUT) { "$Name=$Value" | Out-File -FilePath $env:GITHUB_OUTPUT -Append -Encoding utf8 }
}

function Set-Env([string]$Name, [string]$Value) {
    if ($env:GITHUB_ENV) { "$Name=$Value" | Out-File -FilePath $env:GITHUB_ENV -Append -Encoding utf8 }
    Set-Item "env:$Name" $Value
}

function Get-MsiPlace {
    Set-Output folder $MsiFolder
    Set-Output key "simplysign-$Version-$($MsiSha256.ToLowerInvariant())"
    # Not when it is installed already, or a good file is there from the start of
    # the job. Another file goes, so that the cache is asked before Certum.
    $needed = -not (Test-Path -LiteralPath $Exe)
    if ($needed -and (Test-Path -LiteralPath $MsiFile)) {
        $fault = Get-FolderFault $MsiFile $MsiSha256 $MsiSigner
        if ($fault) {
            Write-Host "::warning::The installer from the start of the job is not used: $fault"
            Remove-Item -LiteralPath $MsiFolder -Recurse -Force -ErrorAction SilentlyContinue
        } else { $needed = $false }
    }
    # Everything in the entry goes into one new folder, whatever its path in the
    # entry is. The action for caches unpacks with the tar of Git, which reads
    # these options from TAR_OPTIONS. LC_ALL must be C with them: elsewhere the dot
    # does not match every byte. Another tar does not read them, so without that
    # one the installer comes from Certum.
    $folder = "simplysign-cache-$([guid]::NewGuid().ToString('N'))"
    Set-Output unpacked $folder
    Set-Output tar-options "--transform=s,.*[/\\:],, --transform=s,^,$folder/,"
    if ($needed -and -not (Test-Path -LiteralPath "$env:ProgramFiles\Git\usr\bin\tar.exe")) {
        Write-Host '::warning::This runner has no tar of Git, so the SimplySign installer does not come from the cache'
        $needed = $false
    }
    Set-Output needed $(if ($needed) { 'true' } else { 'false' })
}

# Only the installer is taken from there. It is checked like any other.
function Move-Msi([string]$Unpacked) {
    if (-not (Test-Path -LiteralPath $Unpacked)) { return }
    $file = Join-Path $Unpacked (Split-Path $MsiFile -Leaf)
    if (Test-Path -LiteralPath $file -PathType Leaf) {
        New-Item -ItemType Directory -Path $MsiFolder -Force | Out-Null
        Move-Item -LiteralPath $file -Destination $MsiFile -Force
    }
    Remove-Item -LiteralPath $Unpacked -Recurse -Force
}

# The installer, checked just now, wherever it came from.
function Get-Msi {
    $source = Get-Installer $MsiFile $MsiSha256 $MsiSigner {
        param($to, $seconds)
        # At most 5 minutes each, and 1 without an answer or without data. The
        # curl of Windows: Invoke-WebRequest has no limit for the whole of it.
        & "$env:SystemRoot\System32\curl.exe" --fail --silent --show-error --location --proto '=https' --ssl-revoke-best-effort `
            --connect-timeout 30 --speed-limit 1 --speed-time 60 --max-time $seconds --output $to $Msi
        if ($LASTEXITCODE) { throw "curl ended with $LASTEXITCODE" }
    } $MsiPauses $Minutes
    # A file that is there from the start of the job came from where it says then.
    $from = if ($source -eq 'cache' -and $env:MAKTAB_INSTALLER_FROM) { "$env:MAKTAB_INSTALLER_FROM, at the start of the job" } else { $source }
    Write-Host "SimplySign Desktop $Version installer: $from; hash and signature checked"
    Set-Output source $source
    if (-not $env:MAKTAB_INSTALLER_FROM) { Set-Env MAKTAB_INSTALLER_FROM $source }
    $MsiFile
}

function Set-SignTool {
    $signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\10.*\x64\signtool.exe" -ErrorAction SilentlyContinue |
        Sort-Object { [version]$_.Directory.Parent.Name } -Descending | Select-Object -First 1
    if (-not $signtool) { throw 'signtool.exe from the Windows SDK is not on this runner' }
    Set-Env MAKTAB_SIGNTOOL $signtool.FullName
}

function Install-SimplySign {
    # A later call in the same job: SimplySign is running and logged in.
    # Touching its settings now makes it drop the key from signtool's view.
    if ((Get-Process SimplySignDesktop -ErrorAction SilentlyContinue) -and "$env:MAKTAB_SIGNTOOL") {
        Write-Host 'SimplySign Desktop is already running; leaving it as it is'
        return
    }
    if (-not (Test-Path -LiteralPath $Exe)) {
        $file = Get-Msi
        if ($env:MAKTAB_INSTALLER_FROM -eq 'download') { Write-Host '::warning::The SimplySign installer was not in the cache of this repository, so Certum had to answer. See "Keep the installer in the cache" in docs/RELEASING.md of Maktab-Kit' }
        $p = Start-Process msiexec.exe -ArgumentList @('/i', "`"$file`"", '/qn', '/norestart', 'ALLUSERS=1', 'REBOOT=ReallySuppress') -PassThru -Wait
        if ($p.ExitCode -notin 0, 3010) { throw "SimplySign Desktop installation failed (msiexec exit code $($p.ExitCode))" }
        Remove-Item -LiteralPath $file -Force
    }
    if (-not (Test-Path -LiteralPath $Exe)) { throw "SimplySign Desktop is missing after installation: $Exe" }

    # Unattended: never pop a login dialog when signtool asks for the key (a
    # dropped session then fails the signing instead of hanging the job), and
    # keep the certificate registered in CurrentUser\My while connected.
    $key = 'HKCU:\Software\Certum\SimplySign'
    New-Item -Path $key -Force | Out-Null
    $settings = [ordered]@{
        ShowLoginDialogOnStart = 0; ShowLoginDialogOnAppRequest = 0; RememberLastUserName = 0; Autostart = 0
        UnregisterCertificatesOnDisconnect = 1; RememberPINinCSP = 1; ForgetPINinCSPonDisconnect = 1; LangID = 9
    }
    foreach ($name in $settings.Keys) { New-ItemProperty -Path $key -Name $name -Value $settings[$name] -PropertyType DWord -Force | Out-Null }

    Set-SignTool
    Write-Host "SimplySign Desktop $Version installed; signtool $env:MAKTAB_SIGNTOOL"
}

# RFC 6238. SimplySign codes are HMAC-SHA256, 6 digits, 30 seconds, unless an
# otpauth:// URI says otherwise.
function Get-Totp {
    $raw = "$env:CERTUM_TOTP_SECRET".Trim()
    $otp = @{ Secret = $raw; Algorithm = 'SHA256'; Digits = 6; Period = 30 }
    if ($raw -match '^otpauth://') {
        $query = @{}
        foreach ($pair in ([Uri]$raw).Query.TrimStart('?').Split('&', [StringSplitOptions]::RemoveEmptyEntries)) {
            $kv = $pair.Split('=', 2)
            $query[[Uri]::UnescapeDataString($kv[0]).ToLowerInvariant()] = if ($kv.Count -eq 2) { [Uri]::UnescapeDataString($kv[1]) } else { '' }
        }
        $otp.Secret = [string]$query['secret']
        if ($query['algorithm']) { $otp.Algorithm = ([string]$query['algorithm']).ToUpperInvariant() }
        if ($query['digits']) { $otp.Digits = [int]$query['digits'] }
        if ($query['period']) { $otp.Period = [int]$query['period'] }
    }
    $secret = ($otp.Secret -replace '[\s-]', '').TrimEnd('=').ToUpperInvariant()
    if ($secret) { Write-Host "::add-mask::$secret" }
    if ($secret -notmatch '^[A-Z2-7]{16,}$') { throw 'CERTUM_TOTP_SECRET is neither a base32 TOTP seed nor an otpauth:// URI with one' }
    if ($otp.Algorithm -notin 'SHA1', 'SHA256', 'SHA512' -or $otp.Digits -notin 6, 7, 8) { throw 'Unsupported TOTP parameters in CERTUM_TOTP_SECRET' }
    $bytes = [Collections.Generic.List[byte]]::new()
    $buffer = 0; $bits = 0
    foreach ($c in $secret.ToCharArray()) {
        $buffer = (($buffer -shl 5) -bor 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567'.IndexOf($c)) -band 0xFFFF
        $bits += 5
        if ($bits -ge 8) { $bits -= 8; $bytes.Add([byte](($buffer -shr $bits) -band 0xFF)) }
    }
    $otp.Key = $bytes.ToArray()
    $otp
}

function New-Code($Otp, [long]$Counter) {
    $message = [BitConverter]::GetBytes($Counter)
    if ([BitConverter]::IsLittleEndian) { [Array]::Reverse($message) }
    $hmac = switch ($Otp.Algorithm) {
        'SHA1' { [Security.Cryptography.HMACSHA1]::new($Otp.Key) }
        'SHA256' { [Security.Cryptography.HMACSHA256]::new($Otp.Key) }
        'SHA512' { [Security.Cryptography.HMACSHA512]::new($Otp.Key) }
    }
    try { $hash = $hmac.ComputeHash($message) } finally { $hmac.Dispose() }
    $o = $hash[$hash.Length - 1] -band 0x0F
    $n = (([int]$hash[$o] -band 0x7F) -shl 24) -bor ([int]$hash[$o + 1] -shl 16) -bor ([int]$hash[$o + 2] -shl 8) -bor [int]$hash[$o + 3]
    $code = ($n % [int][Math]::Pow(10, $Otp.Digits)).ToString().PadLeft($Otp.Digits, '0')
    Write-Host "::add-mask::$code"
    $code
}

# A code from a period no earlier attempt used, with at least 20 seconds left:
# Certum refuses a second try within a period whose code it already rejected
# (including when a concurrent release job in another repository just consumed
# the same 30-second code).
$script:LastPeriod = -1L
function Get-FreshCode($Otp) {
    while ($true) {
        $now = [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
        $period = [long][Math]::Floor($now / $Otp.Period)
        $left = $Otp.Period - ($now % $Otp.Period)
        if ($period -gt $script:LastPeriod -and $left -ge 20) { break }
        $wait = $left + 1
        Write-Host "Waiting ${wait}s for the next $($Otp.Period)s TOTP window"
        Start-Sleep -Seconds $wait
    }
    $script:LastPeriod = $period
    New-Code $Otp $period
}

function Stop-SimplySign {
    if (Test-Path -LiteralPath $Exe) {
        Start-Process -FilePath $Exe -ArgumentList '/close' -ErrorAction SilentlyContinue | Out-Null
        Start-Sleep -Seconds 3
    }
    Get-Process SimplySignDesktop -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
}

# The one valid Certum code-signing certificate with a key, or $null.
function Find-Certificate {
    $all = @(Get-ChildItem Cert:\CurrentUser\My -ErrorAction SilentlyContinue | Where-Object {
            $_.HasPrivateKey -and $_.Issuer -match 'Certum' -and $_.NotAfter -gt (Get-Date) -and $_.NotBefore -le (Get-Date) -and
            ($_.EnhancedKeyUsageList | Where-Object { $_.ObjectId -eq $CodeSigning })
        })
    if ($all.Count -gt 1) { throw "Several Certum code-signing certificates are available: $($all.Thumbprint -join ', ')" }
    $all | Select-Object -First 1
}

function Wait-Certificate([int]$Seconds) {
    $deadline = (Get-Date).AddSeconds($Seconds)
    do {
        $cert = Find-Certificate
        if ($cert) { return $cert }
        Start-Sleep -Seconds 2
    } while ((Get-Date) -lt $deadline)
    $null
}

function Connect-SimplySign {
    $user = "$env:CERTUM_USERNAME".Trim()
    if (-not $user -or -not "$env:CERTUM_TOTP_SECRET".Trim()) {
        throw 'CERTUM_USERNAME or CERTUM_TOTP_SECRET is empty: the signing secrets did not reach this job'
    }
    Write-Host "::add-mask::$user"
    $otp = Get-Totp
    if (-not (Test-Path -LiteralPath $Exe)) { throw 'Run "simplysign.ps1 install" first' }

    # Already logged in by an earlier step of this job: no new code needed.
    $cert = Find-Certificate
    if ($cert -and $cert.Thumbprint -eq "$env:MAKTAB_SIGN_THUMBPRINT") {
        Write-Host "SimplySign is already connected; certificate $($cert.Thumbprint)"
        return
    }

    # At most three codes in all (initial login plus up to 2 retries on fresh
    # 30-second TOTP windows): Certum locks the whole account after repeated
    # rejected codes, and cross-repo collisions multiply attempts across
    # runners. Retries recover from an occasional collision; they do not
    # prevent concurrent cross-repo runs from colliding.
    $maxRetries = 2
    $maxAttempts = 1 + $maxRetries
    for ($attempt = 1; $attempt -le $maxAttempts -and -not $cert; $attempt++) {
        if ($attempt -gt 1) {
            # Reset SimplySign Desktop cleanly so a lingering process from the
            # previous failed login cannot interfere with the next /autologin.
            Stop-SimplySign
            # Randomly stagger retries by 0 or 1 extra TOTP window so two
            # concurrent runners that collided on the same window do not stay
            # in lockstep.
            $extraWindows = Get-Random -Minimum 0 -Maximum 2
            if ($extraWindows -gt 0) {
                $extraSeconds = $extraWindows * $otp.Period
                Write-Host "Staggering retry by ${extraSeconds}s before the next TOTP window"
                Start-Sleep -Seconds $extraSeconds
            }
        }
        $code = Get-FreshCode $otp
        Write-Host "SimplySign login attempt $attempt of $maxAttempts (/autologin)"
        Start-Process -FilePath $Exe -ArgumentList @('/autologin', $user, $code) | Out-Null
        $cert = Wait-Certificate 60
        if (-not $cert) {
            if ($attempt -lt $maxAttempts) {
                Write-Host "SimplySign login attempt $attempt of $maxAttempts failed: no Certum code-signing certificate appeared in CurrentUser\My; retrying on the next TOTP window"
            } else {
                Write-Host "SimplySign login attempt $attempt of $maxAttempts failed: no Certum code-signing certificate appeared in CurrentUser\My"
            }
        }
    }
    if (-not $cert) {
        Stop-SimplySign
        throw 'SimplySign login failed: no Certum code-signing certificate appeared in CurrentUser\My. Check CERTUM_USERNAME, CERTUM_TOTP_SECRET and that the certificate is active.'
    }

    # Public facts only: they are in every signature anyway.
    Write-Host "Signing certificate"
    Write-Host "  subject:    $($cert.Subject)"
    Write-Host "  issuer:     $($cert.Issuer)"
    Write-Host "  thumbprint: $($cert.Thumbprint)"
    Write-Host "  expires:    $($cert.NotAfter.ToUniversalTime().ToString('yyyy-MM-dd HH:mm')) UTC"
    if ($cert.NotAfter -lt (Get-Date).AddDays(30)) {
        Write-Host "::warning::The Certum code-signing certificate expires on $($cert.NotAfter.ToString('yyyy-MM-dd')). Renew it."
    }
    Set-Env MAKTAB_SIGN_THUMBPRINT $cert.Thumbprint
}

function Invoke-Sign([string[]]$Paths) {
    $thumbprint = "$env:MAKTAB_SIGN_THUMBPRINT"
    if ($thumbprint -notmatch '^[0-9A-F]{40}$') { throw 'MAKTAB_SIGN_THUMBPRINT is not set: run "simplysign.ps1 connect" first' }
    if (-not $Paths) { throw 'Nothing to sign' }
    $description = "$env:SIGN_DESCRIPTION"
    $url = "$env:SIGN_URL"
    foreach ($path in $Paths) {
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { throw "No file to sign at $path" }
        $arguments = @('sign', '/sha1', $thumbprint, '/fd', 'sha256', '/tr', $TimestampUrl, '/td', 'sha256')
        if ($description) { $arguments += @('/d', $description) }
        if ($url) { $arguments += @('/du', $url) }
        # The timestamp server and the cloud key are remote: retry a few times.
        for ($attempt = 1; ; $attempt++) {
            & $env:MAKTAB_SIGNTOOL @arguments $path
            if ($LASTEXITCODE -eq 0) { break }
            if ($attempt -ge 4) { throw "signtool could not sign $path" }
            $running = [bool](Get-Process SimplySignDesktop -ErrorAction SilentlyContinue)
            $present = [bool](Find-Certificate)
            Write-Host "Signing $path failed (attempt $attempt; SimplySign running: $running; certificate in store: $present); retrying"
            if (-not $present) { [void](Wait-Certificate 30) }
            Start-Sleep -Seconds (10 * $attempt)
        }
        & $env:MAKTAB_SIGNTOOL verify /pa /tw $path
        if ($LASTEXITCODE) { throw "signtool verify failed for $path" }
    }
}

function Test-Signed([string[]]$Paths) {
    $thumbprint = "$env:MAKTAB_SIGN_THUMBPRINT"
    if ($thumbprint -notmatch '^[0-9A-F]{40}$') { throw 'MAKTAB_SIGN_THUMBPRINT is not set' }
    if (-not $Paths) { throw 'Nothing to verify' }
    # A job that only checks has no SimplySign, and needs none.
    if (-not $env:MAKTAB_SIGNTOOL) { Set-SignTool }
    $rows = @()
    foreach ($path in $Paths) {
        & $env:MAKTAB_SIGNTOOL verify /pa /v $path
        if ($LASTEXITCODE) { throw "signtool verify failed for $path" }
        $sig = Get-AuthenticodeSignature -LiteralPath $path
        if ($sig.Status -ne 'Valid') { throw "$path signature is $($sig.Status): $($sig.StatusMessage)" }
        if ($sig.SignerCertificate.Thumbprint -ne $thumbprint) { throw "$path is signed by $($sig.SignerCertificate.Subject), not the Certum certificate" }
        if (-not $sig.TimeStamperCertificate) { throw "$path has no timestamp" }
        $name = Split-Path $path -Leaf
        Write-Host "$name signed by $($sig.SignerCertificate.Subject); timestamp by $($sig.TimeStamperCertificate.Subject)"
        $rows += "| ``$name`` | $($sig.Status) | $($sig.SignerCertificate.Subject) | $($sig.TimeStamperCertificate.Subject) |"
    }
    if ($env:GITHUB_STEP_SUMMARY) {
        @('### Authenticode', '', '| File | Status | Signer | Timestamp |', '|---|---|---|---|') + $rows + '' |
            Out-File -FilePath $env:GITHUB_STEP_SUMMARY -Append -Encoding utf8
    }
}

switch ($Action) {
    'locate' { Get-MsiPlace }
    'take' { Move-Msi $Files[0] }
    'fetch' { Get-Msi | Out-Null }
    'install' { Install-SimplySign }
    'connect' { Connect-SimplySign }
    'sign' { Invoke-Sign $Files }
    'verify' { Test-Signed $Files }
    'disconnect' { Stop-SimplySign }
}
