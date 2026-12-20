# Install Reformed Agent on Windows from GitHub Releases.
[CmdletBinding(PositionalBinding = $false)]
param(
    [Parameter(Position = 0)]
    [string]$Version = $(if ($env:HERMES_VERSION) { $env:HERMES_VERSION } elseif ($env:VERSION) { $env:VERSION } else { 'latest' }),
    [string]$InstallDir = $(if ($env:HERMES_INSTALL_DIR) { $env:HERMES_INSTALL_DIR } elseif ($env:INSTALL_DIR) { $env:INSTALL_DIR } else { '' }),
    [ValidateScript({ -not [string]::IsNullOrWhiteSpace($_) })]
    [string]$HermesHome = '',
    [ValidatePattern('^[a-zA-Z0-9][a-zA-Z0-9._-]*\.exe$')]
    [string]$ArchiveMember,
    [string]$Repo = $(if ($env:REPO) { $env:REPO } else { 'yungSNAT/reformed-agent' }),
    [string]$ReleaseBaseUrl = $(if ($env:HERMES_RELEASE_BASE_URL) { $env:HERMES_RELEASE_BASE_URL } else { '' }),
    [switch]$LegacyAlias,
    [switch]$NoModifyPath,
    [switch]$Setup,
    [switch]$SkipSetup,
    [switch]$Help
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$commonHome = $PSBoundParameters.ContainsKey('HermesHome') -or -not [string]::IsNullOrWhiteSpace($env:HERMES_HOME)
if (-not $PSBoundParameters.ContainsKey('HermesHome')) {
    foreach ($setting in @($env:HERMES_HOME, $env:REFORMED_AGENT_HOME, $env:HERMES_AGENT_ULTRA_HOME)) {
        if (-not [string]::IsNullOrWhiteSpace($setting)) {
            $HermesHome = $setting
            break
        }
    }
}
$explicitHome = -not [string]::IsNullOrWhiteSpace($HermesHome)

$script:DefaultSoulMd = "You are Reformed Agent, an intelligent AI assistant. You are helpful, knowledgeable, and direct. You assist users with a wide range of tasks including answering questions, writing and editing code, analyzing information, creative work, and executing actions via your tools. You communicate clearly, admit uncertainty when appropriate, and prioritize being genuinely useful over being verbose unless otherwise directed below. Be targeted and efficient in your exploration and investigations. When the user asks for an actionable task, execute immediately: run the first concrete step with available tools, then continue until completion. Do not stop at intent-only narration such as 'I'll proceed' without performing work."

function Show-Usage {
    @'
Usage: scripts/install.ps1 [-Version TAG] [-InstallDir PATH] [-HermesHome PATH] [options]

Install Reformed Agent on Windows (x86_64, aarch64 or i686) from GitHub Releases.
Downloads reformed-agent-windows-<arch>.zip and verifies SHA256SUMS (plus its cosign signature
when cosign is on PATH) before extracting.

Options:
  -Version TAG           Release tag to install (default: latest)
  -InstallDir PATH       Destination folder (default: %LOCALAPPDATA%\Programs\ReformedAgent)
  -HermesHome PATH       Hermes home directory for SOUL.md bootstrap (default: ~\.reformed-agent)
  -ArchiveMember NAME    Select one root executable from a verified archive
  -LegacyAlias           Also install legacy hermes.exe alias (default: off)
  -NoModifyPath          Do not add -InstallDir to user PATH
  -Setup                 Run post-install verification probes (doctor, auth status)
  -SkipSetup             Skip post-install verification and setup prompt
  -Help                  Show this help

Environment variables:
  REPO                   GitHub repo slug (default: yungSNAT/reformed-agent)
  HERMES_VERSION         Release tag override (same as -Version)
  HERMES_INSTALL_DIR     Destination folder override (same as -InstallDir)
  HERMES_HOME            Config dir override (default: $REFORMED_AGENT_HOME, then $HERMES_AGENT_ULTRA_HOME, else ~\.reformed-agent or an earlier ~\.hermes-agent-ultra)
  HERMES_RELEASE_BASE_URL
                         HTTPS folder URL (or loopback HTTP for tests) holding release assets
  HERMES_REQUIRE_SIGNATURE
                         Refuse to install unless cosign verifies SHA256SUMS (default: false)
  HERMES_NO_MODIFY_PATH  Set to 1/true to skip modifying user PATH
  INSTALL_LEGACY_ALIAS   Set to 1/true to also install hermes.exe
  RUN_SETUP_MODE         auto|always|never for post-install setup (default: auto)
'@
}

function Invoke-NativeCaptured {
    param(
        [Parameter(Mandatory = $true)][string]$FilePath,
        [string[]]$ArgumentList = @()
    )
    $prevEap = $ErrorActionPreference
    # Windows PowerShell 5.1 converts native stderr under 2>&1 into terminating errors when
    # ErrorActionPreference is 'Stop', even on exit 0 (e.g. cosign writing "Verified OK" to stderr).
    $ErrorActionPreference = 'Continue'
    try {
        $raw = & $FilePath @ArgumentList 2>&1
        $code = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEap
    }
    $lines = @($raw | ForEach-Object { if ($null -ne $_) { $_.ToString() } })
    return [pscustomobject]@{
        ExitCode = $code
        Lines    = $lines
    }
}

function Test-Truthy {
    param([string]$Value)
    return $Value -in @('1', 'true', 'TRUE', 'True', 'yes', 'YES', 'Yes', 'on', 'ON', 'On')
}

function Test-TrustedUri {
    param(
        [Uri]$Uri,
        [Uri]$LoopbackBase
    )
    if ($null -eq $Uri -or -not $Uri.IsAbsoluteUri) { return $false }
    if ($Uri.Scheme -eq 'https') { return $true }
    if ($null -ne $LoopbackBase -and $LoopbackBase.Scheme -eq 'http' -and $LoopbackBase.IsLoopback) {
        return $Uri.Scheme -eq 'http' -and $Uri.IsLoopback -and $Uri.Authority -eq $LoopbackBase.Authority
    }
    return $false
}

function Resolve-LocalPath {
    param([Parameter(Mandatory = $true)][string]$Path)
    $provider = $null
    $resolved = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path, [ref]$provider, [ref]$null)
    if ($null -eq $provider -or $provider.Name -ne 'FileSystem') {
        throw "Refusing to install: path '$Path' must resolve to a filesystem location."
    }
    return $resolved
}

function Invoke-VerifiedWebRequest {
    param(
        [Parameter(Mandatory = $true)][string]$Url,
        [ValidateSet('GET', 'HEAD')][string]$Method = 'GET',
        [string]$OutFile,
        [Uri]$LoopbackBase,
        [int]$TimeoutSec = 120,
        [int]$MaxRedirects = 5
    )
    $currentUri = $null
    if (-not [Uri]::TryCreate($Url, [UriKind]::Absolute, [ref]$currentUri) -or -not (Test-TrustedUri -Uri $currentUri -LoopbackBase $LoopbackBase)) {
        throw "Refusing to install: untrusted download URI '$Url' (HTTPS required)."
    }

    for ($hop = 0; $hop -le $MaxRedirects; $hop++) {
        $req = [Net.HttpWebRequest]::Create($currentUri)
        $req.Method = $Method
        $req.AllowAutoRedirect = $false
        $req.Timeout = $TimeoutSec * 1000
        $req.ReadWriteTimeout = $TimeoutSec * 1000
        $req.UserAgent = 'ReformedAgent-Installer'

        $resp = $null
        try {
            $resp = [Net.HttpWebResponse]$req.GetResponse()
            $code = [int]$resp.StatusCode
            if ($code -in @(301, 302, 303, 307, 308)) {
                $location = $resp.Headers['Location']
                $resp.Close()
                $resp = $null
                if ($hop -eq $MaxRedirects) {
                    throw "Refusing to install: too many redirects for '$Url'."
                }
                $nextUri = $null
                if ([string]::IsNullOrWhiteSpace($location) -or -not [Uri]::TryCreate($currentUri, $location, [ref]$nextUri)) {
                    throw "Refusing to install: invalid redirect target '$location' from '$currentUri'."
                }
                if (-not (Test-TrustedUri -Uri $nextUri -LoopbackBase $LoopbackBase)) {
                    throw "Refusing to install: '$Url' redirected to untrusted URI '$nextUri'."
                }
                if ($code -eq 303 -and $Method -eq 'HEAD') {
                    $Method = 'GET'
                }
                $currentUri = $nextUri
                continue
            }
            if ($OutFile) {
                $stream = $resp.GetResponseStream()
                $file = [IO.File]::Create($OutFile)
                try {
                    $stream.CopyTo($file)
                } finally {
                    $file.Dispose()
                    $stream.Dispose()
                }
            }
            return $currentUri
        } catch [Net.WebException] {
            if ($_.Exception.Response) { $_.Exception.Response.Close() }
            if ($OutFile -and (Test-Path -LiteralPath $OutFile)) {
                Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
            }
            throw "Refusing to install: failed downloading $currentUri ($($_.Exception.Message))."
        } finally {
            if ($null -ne $resp) { $resp.Close() }
        }
    }
}

function Invoke-VerifiedDownload {
    param(
        [Parameter(Mandatory = $true)][string]$Url,
        [Parameter(Mandatory = $true)][string]$OutFile,
        [Uri]$LoopbackBase
    )
    [void](Invoke-VerifiedWebRequest -Url $Url -Method 'GET' -OutFile $OutFile -LoopbackBase $LoopbackBase -TimeoutSec 120)
}

function Resolve-LatestTag {
    param([Parameter(Mandatory = $true)][string]$RepoSlug)
    $latestUrl = "https://github.com/$RepoSlug/releases/latest"
    $finalUri = Invoke-VerifiedWebRequest -Url $latestUrl -Method 'HEAD' -LoopbackBase $null -TimeoutSec 60
    if (-not (Test-TrustedUri -Uri $finalUri -LoopbackBase $null) -or $finalUri.Host -ne 'github.com') {
        throw "Refusing to install: unexpected redirect target '$finalUri' resolving latest release."
    }
    if ($finalUri.AbsolutePath -match '/releases/tag/([^/?#]+)$') {
        $tag = $Matches[1]
        if ($tag -match '^[A-Za-z0-9][A-Za-z0-9._+-]*$') {
            return $tag
        }
    }
    throw "Refusing to install: could not extract valid release tag from '$finalUri'."
}

function Get-ExpectedAssetHash {
    param(
        [Parameter(Mandatory = $true)][string]$SumsPath,
        [Parameter(Mandatory = $true)][string[]]$AssetNames
    )
    $expected = [System.Collections.Generic.Dictionary[string,string]]::new([StringComparer]::Ordinal)
    $lines = (Get-Content -LiteralPath $SumsPath -Raw) -split "`r?`n"
    foreach ($line in $lines) {
        if ([string]::IsNullOrWhiteSpace($line)) { continue }
        if ($line -notmatch '^\s*([0-9a-fA-F]{64})\s+\*?([^\s]+)\s*$') {
            throw "Refusing to install: malformed line in SHA256SUMS."
        }
        $hash = $Matches[1].ToLowerInvariant()
        $name = $Matches[2]
        if ($name -cin $AssetNames) {
            if ($expected.ContainsKey($name) -and $expected[$name] -cne $hash) {
                throw "Refusing to install: conflicting SHA256SUMS entries for $name."
            }
            $expected[$name] = $hash
        }
    }
    foreach ($name in $AssetNames) {
        if ($expected.ContainsKey($name)) {
            return @{ Name = $name; Hash = $expected[$name] }
        }
    }
    throw "Refusing to install: $($AssetNames[0]) is not listed in SHA256SUMS."
}

function Get-FileSha256Hex {
    param([Parameter(Mandatory = $true)][string]$Path)
    $sha = [Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($Path)
    try {
        return ([BitConverter]::ToString($sha.ComputeHash($stream))).Replace('-', '').ToLowerInvariant()
    } finally {
        $stream.Dispose()
        $sha.Dispose()
    }
}

function Install-BinariesWithRollback {
    param(
        [Parameter(Mandatory = $true)][string]$StagedExe,
        [Parameter(Mandatory = $true)][string]$DestDir,
        [Parameter(Mandatory = $true)][string[]]$Targets
    )
    New-Item -ItemType Directory -Force -Path $DestDir | Out-Null
    $replaced = @()
    try {
        foreach ($name in $Targets) {
            Copy-Item -LiteralPath $StagedExe -Destination (Join-Path $DestDir "$name.new") -Force
        }
        foreach ($name in $Targets) {
            $target = Join-Path $DestDir $name
            $old = if (Test-Path -LiteralPath $target) { "$target.$([Guid]::NewGuid().ToString('N')).old" } else { $null }
            $replaced += , @($target, $old)
            if ($old) {
                Move-Item -LiteralPath $target -Destination $old
            }
            Move-Item -LiteralPath "$target.new" -Destination $target
        }
    } catch {
        $failure = $_
        [array]::Reverse($replaced)
        foreach ($pair in $replaced) {
            $target, $old = $pair
            try {
                if (-not $old) {
                    Remove-Item -LiteralPath $target -Force -ErrorAction SilentlyContinue
                } elseif (Test-Path -LiteralPath $old) {
                    $new = "$target.$([Guid]::NewGuid().ToString('N')).old"
                    if (Test-Path -LiteralPath $target) {
                        Move-Item -LiteralPath $target -Destination $new
                    }
                    Move-Item -LiteralPath $old -Destination $target
                    Remove-Item -LiteralPath $new -Force -ErrorAction SilentlyContinue
                }
            } catch {
                Write-Warning "Failed restoring previous binary at ${target}: old copy kept at $old"
            }
        }
        throw $failure
    } finally {
        foreach ($name in $Targets) {
            Remove-Item -LiteralPath (Join-Path $DestDir "$name.new") -Force -ErrorAction SilentlyContinue
        }
    }
    foreach ($pair in $replaced) {
        if ($pair[1]) {
            Remove-Item -LiteralPath $pair[1] -Force -ErrorAction SilentlyContinue
        }
    }
}

function Add-ToUserPath {
    param(
        [Parameter(Mandatory = $true)][string]$Dir,
        [string]$RegSubKey = 'Environment'
    )
    $normDir = $Dir.TrimEnd('\', '/')
    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($RegSubKey)
    $addedRegistry = $false
    try {
        $userPath = $key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        $entries = @($userPath -split ';' | Where-Object { $_ })
        $alreadyPresent = $entries | Where-Object { $_.TrimEnd('\', '/') -ieq $normDir }
        if (-not $alreadyPresent) {
            $kind = if ($key.GetValueNames() -contains 'Path') { $key.GetValueKind('Path') } else { 'ExpandString' }
            $key.SetValue('Path', (($entries + $Dir) -join ';'), $kind)
            $notify = "HERMES_INSTALL_$([Guid]::NewGuid().ToString('N'))"
            [Environment]::SetEnvironmentVariable($notify, '1', 'User')
            [Environment]::SetEnvironmentVariable($notify, $null, 'User')
            $addedRegistry = $true
        }
    } finally {
        $key.Close()
    }
    $inProcessPath = @($env:Path -split ';' | Where-Object { $_ -and $_.TrimEnd('\', '/') -ieq $normDir })
    if (-not $inProcessPath) {
        $env:Path = if ($env:Path) { "$Dir;$env:Path" } else { $Dir }
    }
    if ($addedRegistry) {
        Write-Output "Added $Dir to your user PATH; open a new terminal to use it elsewhere."
    }
}

function Confirm-InteractiveStep {
    param([Parameter(Mandatory = $true)][string]$Prompt)
    try {
        $reply = Read-Host $Prompt
    } catch {
        return $false
    }
    return [string]::IsNullOrWhiteSpace($reply) -or $reply -match '^(?i)y(es)?$'
}

function Invoke-PostInstall {
    param(
        [Parameter(Mandatory = $true)][string]$BinPath,
        [Parameter(Mandatory = $true)][string]$Mode,
        [Parameter(Mandatory = $true)][bool]$Interactive
    )
    if ($Mode -eq 'never') {
        Write-Output 'Post-install setup skipped (-SkipSetup).'
        return
    }
    if ($Mode -eq 'auto') {
        if (-not $Interactive) {
            Write-Output 'Post-install setup skipped (non-interactive install). Run later:'
            Write-Output "  & `"$BinPath`" setup"
            return
        }
        if (-not (Confirm-InteractiveStep 'Run post-install setup flow (doctor + auth status + setup)? [Y/n]')) {
            Write-Output 'Post-install setup skipped. Run later:'
            Write-Output "  & `"$BinPath`" setup"
            return
        }
    }
    $saved = @{}
    foreach ($var in @('PYTHONHOME', 'PYTHONPATH', 'PYTHONSTARTUP', 'VIRTUAL_ENV', 'CONDA_PREFIX', 'CONDA_DEFAULT_ENV', 'PIP_REQUIRE_VIRTUALENV', 'PYTHONUSERBASE')) {
        $saved[$var] = [Environment]::GetEnvironmentVariable($var, 'Process')
        [Environment]::SetEnvironmentVariable($var, $null, 'Process')
    }
    try {
        Write-Output ''
        Write-Output 'Running post-install verification...'
        & $BinPath doctor
        Write-Output ''
        Write-Output 'Current auth/platform status:'
        & $BinPath auth status
        if ($Interactive) {
            if (Confirm-InteractiveStep 'Run interactive setup now? [Y/n]') {
                & $BinPath setup
            }
        } else {
            Write-Output 'Interactive setup skipped (non-interactive shell). Run later:'
            Write-Output "  & `"$BinPath`" setup"
        }
    } finally {
        foreach ($var in $saved.Keys) {
            [Environment]::SetEnvironmentVariable($var, $saved[$var], 'Process')
        }
    }
}

if ($MyInvocation.InvocationName -ne '.') {
    if ($Help) {
        Show-Usage
        return
    }
    if ($PSVersionTable.Platform -and $PSVersionTable.Platform -ne 'Win32NT') {
        throw 'Refusing to install: scripts/install.ps1 supports Windows only. Use scripts/install.sh on Linux/macOS.'
    }
    # A 32-bit PowerShell on 64-bit Windows reports x86 in PROCESSOR_ARCHITECTURE
    # and the machine's architecture in PROCESSOR_ARCHITEW6432.
    $cpu = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    $assetNames = switch ($cpu) {
        'AMD64' { @('reformed-agent-windows-x86_64.zip', 'hermes-windows-x86_64.zip') }
        'ARM64' { @('reformed-agent-windows-aarch64.zip') }
        'x86' { @('reformed-agent-windows-i686.zip') }
        default { throw "Refusing to install: no prebuilt Windows release for processor architecture '$cpu'." }
    }
    $Repo = $Repo.Trim()
    if ($Repo -notmatch '^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$') {
        throw "Refusing to install: invalid repository slug '$Repo'."
    }
    $Version = $Version.Trim()
    if ($Version -ne 'latest' -and $Version -notmatch '^[A-Za-z0-9][A-Za-z0-9._+-]*$') {
        throw "Refusing to install: invalid version tag '$Version'."
    }

    $loopbackBase = $null
    if (-not [string]::IsNullOrWhiteSpace($ReleaseBaseUrl)) {
        $ReleaseBaseUrl = $ReleaseBaseUrl.Trim().TrimEnd('/')
        if (-not [Uri]::TryCreate($ReleaseBaseUrl, [UriKind]::Absolute, [ref]$loopbackBase) -or
            -not ($loopbackBase.Scheme -eq 'https' -or ($loopbackBase.Scheme -eq 'http' -and $loopbackBase.IsLoopback))) {
            throw "Refusing to install: ReleaseBaseUrl '$ReleaseBaseUrl' must use HTTPS (or loopback HTTP for tests)."
        }
    }

    $rawInstallDir = if (-not [string]::IsNullOrWhiteSpace($InstallDir)) {
        $InstallDir
    } elseif ($env:LOCALAPPDATA) {
        Join-Path $env:LOCALAPPDATA 'Programs\ReformedAgent'
    } else {
        Join-Path $HOME '.local\bin'
    }
    $resolvedInstallDir = Resolve-LocalPath -Path $rawInstallDir
    $homeRoot = if ($env:HOME) { $env:HOME } elseif ($env:USERPROFILE) { $env:USERPROFILE } else { $HOME }
    # As the CLI selects its home at start: an install from before the rename keeps
    # its earlier home whilst the new one holds no profile. Nothing is moved.
    $earlierHome = Join-Path $homeRoot '.hermes-agent-ultra'
    $newHome = Join-Path $homeRoot '.reformed-agent'
    $newHomeHoldsData = @('config.yaml', 'cli-config.yaml', 'gateway.json', 'state.db', 'auth.json', '.env', 'profiles') |
        Where-Object { Test-Path -LiteralPath (Join-Path $newHome $_) }
    $rawHermesHome = if (-not [string]::IsNullOrWhiteSpace($HermesHome)) {
        $HermesHome
    } elseif ((Test-Path -PathType Container -LiteralPath $earlierHome) -and -not $newHomeHoldsData) {
        $earlierHome
    } else {
        $newHome
    }
    $resolvedHermesHome = Resolve-LocalPath -Path $rawHermesHome
    $installLegacy = $LegacyAlias.IsPresent -or (Test-Truthy $env:INSTALL_LEGACY_ALIAS)
    $skipPathUpdate = $NoModifyPath.IsPresent -or (Test-Truthy $env:HERMES_NO_MODIFY_PATH)
    $requireSig = Test-Truthy $env:HERMES_REQUIRE_SIGNATURE
    $setupMode = if ($SkipSetup) {
        'never'
    } elseif ($Setup) {
        'always'
    } elseif ($env:RUN_SETUP_MODE) {
        $env:RUN_SETUP_MODE
    } else {
        'auto'
    }
    if ($setupMode -notin @('auto', 'always', 'never')) {
        throw "Invalid RUN_SETUP_MODE '$setupMode' (expected auto|always|never)."
    }

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("hermes-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    $savedProtocols = [Net.ServicePointManager]::SecurityProtocol
    try {
        [Net.ServicePointManager]::SecurityProtocol = $savedProtocols -bor [Net.SecurityProtocolType]::Tls12

        $resolvedVersion = $Version
        if ($resolvedVersion -eq 'latest' -and -not $loopbackBase) {
            $resolvedVersion = Resolve-LatestTag -RepoSlug $Repo
        }
        $baseUrl = if ($loopbackBase) {
            $ReleaseBaseUrl
        } else {
            "https://github.com/$Repo/releases/download/$resolvedVersion"
        }

        $sumsPath = Join-Path $tmp 'SHA256SUMS'
        Invoke-VerifiedDownload -Url "$baseUrl/SHA256SUMS" -OutFile $sumsPath -LoopbackBase $loopbackBase

        $cosign = Get-Command cosign -ErrorAction SilentlyContinue
        if ($cosign) {
            if ($resolvedVersion -eq 'latest') {
                throw 'Refusing to install: cannot verify cosign signature without a concrete release tag; pass -Version.'
            }
            $bundlePath = Join-Path $tmp 'SHA256SUMS.sigstore.json'
            Invoke-VerifiedDownload -Url "$baseUrl/SHA256SUMS.sigstore.json" -OutFile $bundlePath -LoopbackBase $loopbackBase
            $identityRegex = "^https://github\.com/$([regex]::Escape($Repo))/\.github/workflows/release\.yml@refs/tags/$([regex]::Escape($resolvedVersion))`$"
            $cosignRes = Invoke-NativeCaptured -FilePath $cosign.Source -ArgumentList @(
                'verify-blob',
                '--bundle', $bundlePath,
                '--certificate-identity-regexp', $identityRegex,
                '--certificate-oidc-issuer', 'https://token.actions.githubusercontent.com',
                $sumsPath
            )
            if ($cosignRes.ExitCode -ne 0) {
                foreach ($line in $cosignRes.Lines) {
                    if (-not [string]::IsNullOrWhiteSpace($line)) {
                        [Console]::Error.WriteLine($line)
                    }
                }
                $versionRes = Invoke-NativeCaptured -FilePath $cosign.Source -ArgumentList @('version')
                $cosignMajor = $versionRes.Lines |
                    ForEach-Object { if ($_ -match '^GitVersion:\s*v?(\d+)\.') { [int]$Matches[1] } } |
                    Select-Object -First 1
                if ($null -ne $cosignMajor -and $cosignMajor -lt 3) {
                    [Console]::Error.WriteLine("cosign $cosignMajor is older than the cosign 3 that signs current releases; update cosign to 3.0 or later and retry before treating this as a bad signature.")
                }
                throw "Refusing to install: SHA256SUMS is not signed by $Repo's release workflow for $resolvedVersion."
            }
            Write-Output 'Verified the signature on SHA256SUMS.'
        } elseif ($requireSig) {
            throw 'Refusing to install: HERMES_REQUIRE_SIGNATURE is set but cosign is not on PATH.'
        } else {
            Write-Output 'cosign not found; checking SHA256SUMS without its signature. Install cosign to verify it.'
        }

        $releaseAsset = Get-ExpectedAssetHash -SumsPath $sumsPath -AssetNames $assetNames
        $asset = $releaseAsset.Name
        $zipPath = Join-Path $tmp $asset
        $expectedHash = $releaseAsset.Hash
        Write-Output "Installing reformed from $baseUrl/$asset"
        Invoke-VerifiedDownload -Url "$baseUrl/$asset" -OutFile $zipPath -LoopbackBase $loopbackBase
        $actualHash = Get-FileSha256Hex -Path $zipPath
        if ($actualHash -cne $expectedHash) {
            throw "Refusing to install: $asset does not match SHA256SUMS (expected $expectedHash, got $actualHash)."
        }
        Write-Output "Verified $asset against SHA256SUMS."

        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $stagedExe = Join-Path $tmp 'hermes-staged.exe'
        $archive = [IO.Compression.ZipFile]::OpenRead($zipPath)
        try {
            $candidates = if ($ArchiveMember) { @($ArchiveMember) } else { @('reformed.exe', 'reformed-agent.exe', 'hermes.exe') }
            $entry = $null
            foreach ($candidate in $candidates) {
                $members = @($archive.Entries | Where-Object {
                    $_.FullName -ceq $candidate -and $_.FullName -notmatch '[/\\]' -and $_.FullName -notmatch '\.\.'
                })
                if ($members.Count -gt 1) { throw "Refusing to install: ambiguous archive member $candidate." }
                if ($members.Count -eq 1) {
                    $entry = $members[0]
                    if (($entry.ExternalAttributes -band 0x10) -ne 0 -or (($entry.ExternalAttributes -shr 16) -band 0xF000) -notin @(0,0x8000) -or $entry.Length -eq 0) {
                        throw "Refusing to install: $candidate is not a regular executable file."
                    }
                    break
                }
            }
            if ($null -eq $entry) {
                throw "Refusing to install: no recognized executable found inside $asset."
            }
            $inStream = $entry.Open()
            $outStream = [IO.File]::Create($stagedExe)
            try {
                $inStream.CopyTo($outStream)
            } finally {
                $outStream.Dispose()
                $inStream.Dispose()
            }
        } finally {
            $archive.Dispose()
        }

        $earlierProfile = $candidate -cnotin @('reformed.exe', 'reformed-agent.exe')
        if ($earlierProfile) { $explicitHome = $commonHome }
        if ($earlierProfile -and -not $explicitHome -and $setupMode -eq 'always') {
            throw 'Refusing to install: set HERMES_HOME or -HermesHome before requesting setup with this archive.'
        }
        $versionRes = Invoke-NativeCaptured -FilePath $stagedExe -ArgumentList @('--version')
        if ($versionRes.ExitCode -ne 0) {
            foreach ($line in $versionRes.Lines) {
                if (-not [string]::IsNullOrWhiteSpace($line)) {
                    [Console]::Error.WriteLine($line)
                }
            }
            throw "Refusing to install: extracted binary failed '--version' check."
        }
        $versionOut = ($versionRes.Lines -join ' ').Trim()

        $targets = @('reformed.exe')
        if ($installLegacy) {
            $targets += 'hermes.exe'
        } else {
            Write-Output 'Legacy hermes.exe alias not installed by default; existing upstream hermes commands are left untouched.'
        }
        Install-BinariesWithRollback -StagedExe $stagedExe -DestDir $resolvedInstallDir -Targets $targets
        $canonicalPath = Join-Path $resolvedInstallDir 'reformed.exe'
        Write-Output "Installed to $canonicalPath ($versionOut)"

        $soulPath = Join-Path $resolvedHermesHome 'SOUL.md'
        $profileSelected = $explicitHome -or $setupMode -eq 'always'
        if ($earlierProfile -and -not $explicitHome) {
            $profileSelected = $false
            Write-Output 'This archive uses the earlier CLI profile. Set HERMES_HOME to select a profile for both the installer and the CLI.'
        } elseif (-not $profileSelected) {
            foreach ($marker in @('config.yaml', 'cli-config.yaml', 'gateway.json', 'state.db', 'auth.json')) {
                if (Test-Path -PathType Leaf -LiteralPath (Join-Path $resolvedHermesHome $marker)) {
                    $profileSelected = $true
                    break
                }
            }
        }
        if (-not $profileSelected) {
            Write-Output 'Set HERMES_HOME to your existing profile directory before starting the CLI, or run reformed setup to create a new profile.'
            if (Test-Path -PathType Container -LiteralPath $earlierHome) {
                Write-Output "Your earlier home $earlierHome is still there; set HERMES_HOME=$earlierHome to keep using it."
            }
        } elseif ($explicitHome -and -not (Test-Path -LiteralPath $soulPath)) {
            New-Item -ItemType Directory -Force -Path $resolvedHermesHome | Out-Null
            [IO.File]::WriteAllText($soulPath, $script:DefaultSoulMd, [Text.UTF8Encoding]::new($false))
            Write-Output "Created $soulPath (edit to customize personality)."
        }

        if ($skipPathUpdate) {
            $onPath = ($env:Path -split ';' | Where-Object { $_.TrimEnd('\', '/') -ieq $resolvedInstallDir.TrimEnd('\', '/') })
            if (-not $onPath) {
                Write-Output "PATH left unmodified; add $resolvedInstallDir to run reformed from any terminal."
            }
        } else {
            Add-ToUserPath -Dir $resolvedInstallDir
        }

        $nonInteractiveFlag = @([Environment]::GetCommandLineArgs() | Where-Object { $_ -match '^[-/]noni(?:n(?:t(?:e(?:r(?:a(?:c(?:t(?:i(?:ve)?)?)?)?)?)?)?)?)?$' }).Count -gt 0
        $interactive = [Environment]::UserInteractive -and -not [Console]::IsInputRedirected -and -not $nonInteractiveFlag
        if ($profileSelected) {
            $previousHomeSetting = $env:HERMES_HOME
            try {
                if ($explicitHome) { $env:HERMES_HOME = $resolvedHermesHome }
                Invoke-PostInstall -BinPath $canonicalPath -Mode $setupMode -Interactive $interactive
            } finally {
                $env:HERMES_HOME = $previousHomeSetting
            }
        }
    } finally {
        [Net.ServicePointManager]::SecurityProtocol = $savedProtocols
        Remove-Item -Recurse -Force -LiteralPath $tmp -ErrorAction SilentlyContinue
    }
}
