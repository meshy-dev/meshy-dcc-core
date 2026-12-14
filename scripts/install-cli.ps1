param(
    [string] $Version = $env:MESHY_DCC_VERSION,
    [string] $InstallDir = $env:MESHY_DCC_INSTALL_DIR,
    [switch] $NoService
)

# Installs meshy-dcc and its gateway from the Meshy CDN, or from the GitHub
# Release when the CDN cannot be reached (meshy.ai is not reachable everywhere):
# checks the release manifest's URLs and SHA-256 digests before replacing an
# existing meshy-dcc, installs the meshy-dcc Skill for the agents it finds, and
# registers the HKCU meshy-dcc:// URL handler and startup service (unless
# -NoService or MESHY_DCC_NO_SERVICE=1 is set).
# A download that fails moves on to the next source; a failed check stops.

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
# cdn.meshy.cn serves the same bucket as cdn.meshy.ai, which does not resolve
# in mainland China; manifests on both name the cdn.meshy.ai URLs.
$sources = [ordered]@{
    cdn = "https://cdn.meshy.ai/meshy-dcc-core"
    "cdn-cn" = "https://cdn.meshy.cn/meshy-dcc-core"
    github = "https://github.com/meshy-dev/meshy-dcc-core/releases"
}
$platform = "windows-x86_64"

if ([string]::IsNullOrWhiteSpace($Version)) {
    $Version = "latest"
}
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    $InstallDir = Join-Path $HOME ".local\bin"
}

# The latest version: latest.txt on either CDN host (served uncached), else the
# GitHub Release redirect releases/latest -> releases/tag/v<version>.
if ($Version -eq "latest") {
    $latestTmp = [System.IO.Path]::GetTempFileName()
    foreach ($host_ in @($sources.cdn, $sources["cdn-cn"])) {
        try {
            Invoke-WebRequest -Uri "$host_/latest.txt" -OutFile $latestTmp -TimeoutSec 15
            $Version = (Get-Content -LiteralPath $latestTmp -Raw).Trim()
            break
        } catch {}
    }
    Remove-Item -LiteralPath $latestTmp -Force -ErrorAction SilentlyContinue
}
if ($Version -eq "latest") {
    $latest = $null
    try {
        $request = [System.Net.WebRequest]::Create("$($sources.github)/latest")
        $request.Method = "HEAD"
        $request.Timeout = 15000
        $response = $request.GetResponse()
        $latest = $response.ResponseUri.AbsoluteUri
        $response.Close()
    } catch {}
    if ($latest -notmatch '/releases/tag/(v[^/]+)$') {
        throw "Could not find the latest release on the Meshy CDN or GitHub; set MESHY_DCC_VERSION to install a given version"
    }
    $Version = $Matches[1]
}
if ($Version -notmatch '^v?([0-9]+\.[0-9]+\.[0-9]+([.+-][0-9A-Za-z.-]+)?)$') {
    throw "Invalid release version: $Version"
}
$requestedVersion = $Matches[1]

# CDN names follow the CDN rules (lowercase letters, digits, hyphens): the
# version dir for 0.2.0 is v0-2-0 and the platform is windows-x64. GitHub
# keeps the release names.
$cdnDir = "$($sources.cdn)/v" + ($requestedVersion.ToLowerInvariant() -replace '[^0-9a-z]+', '-')
$githubDir = "$($sources.github)/download/v$requestedVersion"

# Release-Url <source> <name>: where <name> for this platform lives.
function Get-ReleaseUrl([string] $source, [string] $name, [string] $extension) {
    if ($source -like "cdn*") { return "$cdnDir/$name-windows-x64$extension" }
    return "$githubDir/$name-$platform$extension"
}

# The same object on the host that source uses.
function Get-FetchUrl([string] $source, [string] $url) {
    if ($source -eq "cdn-cn") { return $sources["cdn-cn"] + $url.Substring($sources.cdn.Length) }
    return $url
}

# A failed download is a NetworkFailure, so the caller tries the next source.
class NetworkFailure : System.Exception {
    NetworkFailure([string] $message) : base($message) {}
}
function Get-File([string] $uri, [string] $outFile) {
    Write-Host "Downloading $uri"
    try {
        Invoke-WebRequest -Uri $uri -OutFile $outFile -TimeoutSec 60
    } catch {
        throw [NetworkFailure]::new("download failed: $uri")
    }
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$manifestTmp = Join-Path $InstallDir (".meshy-dcc-manifest-" + [System.Guid]::NewGuid() + ".json")
$binaries = @("meshy-dcc")
# Releases >= 0.4.0 ship the single Multi-Call meshy-dcc binary and omit
# meshy-dcc-server; meshy-dcc-launcher runs link and startup commands without a
# console window (releases before 0.3.0 have none). Both are installed only when
# listed in the release manifest.
$optionalBinaries = @("meshy-dcc-server", "meshy-dcc-launcher")
$fetched = @()
$downloads = @{}
foreach ($binary in $binaries + $optionalBinaries) {
    $downloads[$binary] = Join-Path $InstallDir (".$binary-" + [System.Guid]::NewGuid() + ".exe")
}

function Get-VerifiedBinaries([string] $source) {
    Get-File (Get-FetchUrl $source (Get-ReleaseUrl $source "meshy-dcc-update-manifest" ".json")) $manifestTmp
    $manifestText = Get-Content -LiteralPath $manifestTmp -Raw
    try {
        $manifest = $manifestText | ConvertFrom-Json
    } catch {
        throw "Official release manifest is not valid JSON: $($_.Exception.Message)"
    }

    $listed = @($optionalBinaries | Where-Object {
        [regex]::Matches($manifestText, '"' + $_ + '"\s*:').Count -gt 0
    })
    # Transitional Multi-Call manifests keep a `meshy-dcc-server` entry pointing
    # at the exact same `meshy-dcc` asset URL and SHA-256 so older 0.3.x
    # installs can self-update. Skip installing a duplicate file when aliased.
    if ($listed -contains "meshy-dcc-server" `
        -and [regex]::Matches($manifestText, '"meshy-dcc-server"\s*:').Count -eq 1 `
        -and [regex]::Matches($manifestText, '"meshy-dcc"\s*:').Count -eq 1) {
        $cliEntry = $manifest."meshy-dcc"
        $srvEntry = $manifest."meshy-dcc-server"
        $expectedCliUrl = Get-ReleaseUrl $source "meshy-dcc" ".exe"
        if ([string] $srvEntry.version -eq $requestedVersion `
            -and [string] $srvEntry.url -ceq $expectedCliUrl `
            -and [string] $srvEntry.sha256 -ieq [string] $cliEntry.sha256) {
            $listed = @($listed | Where-Object { $_ -ne "meshy-dcc-server" })
        }
    }
    $script:fetched = @($binaries) + $listed
    foreach ($binary in $script:fetched) {
        if ([regex]::Matches($manifestText, '"' + $binary + '"\s*:').Count -ne 1) {
            throw "Official release manifest must contain one $binary entry"
        }
        $entry = $manifest.$binary
        $manifestVersion = [string] $entry.version
        $assetUrl = [string] $entry.url
        $expectedSha256 = [string] $entry.sha256
        if ($manifestVersion -notmatch '^[0-9]+\.[0-9]+\.[0-9]+([.+-][0-9A-Za-z.-]+)?$') {
            throw "Official release manifest contains an invalid $binary version"
        }
        if ($manifestVersion -ne $requestedVersion) {
            throw "Official release manifest version does not match requested version $requestedVersion"
        }
        $expectedUrl = Get-ReleaseUrl $source $binary ".exe"
        if ($assetUrl -cne $expectedUrl) {
            throw "Official release manifest contains a non-official $binary URL"
        }
        if ($expectedSha256 -notmatch '^[0-9A-Fa-f]{64}$') {
            throw "Official release manifest contains an invalid SHA-256"
        }

        Get-File (Get-FetchUrl $source $assetUrl) $downloads[$binary]
        $actualSha256 = (Get-FileHash -LiteralPath $downloads[$binary] -Algorithm SHA256).Hash
        if ($actualSha256 -ine $expectedSha256) {
            throw "$binary SHA-256 does not match the official release manifest"
        }
    }
    return $manifestVersion
}

try {
    # Both are verified before either replaces an installed file.
    $manifestVersion = $null
    foreach ($source in $sources.Keys) {
        try {
            $manifestVersion = Get-VerifiedBinaries $source
            break
        } catch [NetworkFailure] {
            Write-Warning "Could not download from $source; trying the next source."
        }
    }
    if (-not $manifestVersion) {
        throw "meshy-dcc could not be downloaded from the Meshy CDN (cdn.meshy.ai, cdn.meshy.cn) or GitHub"
    }

    if ($fetched -contains "meshy-dcc-server") {
        $serverTarget = Join-Path $InstallDir "meshy-dcc-server.exe"
        if (Test-Path -LiteralPath $serverTarget) {
            [System.IO.File]::Replace($downloads["meshy-dcc-server"], $serverTarget, $null)
        } else {
            [System.IO.File]::Move($downloads["meshy-dcc-server"], $serverTarget)
        }
    }
    $target = Join-Path $InstallDir "meshy-dcc.exe"
    if (Test-Path -LiteralPath $target) {
        [System.IO.File]::Replace($downloads["meshy-dcc"], $target, $null)
    } else {
        [System.IO.File]::Move($downloads["meshy-dcc"], $target)
    }
    if (-not ($fetched -contains "meshy-dcc-server")) {
        $legacyServer = Join-Path $InstallDir "meshy-dcc-server.exe"
        if (Test-Path -LiteralPath $legacyServer) {
            Remove-Item -LiteralPath $legacyServer -Force -ErrorAction SilentlyContinue
        }
    }
    # Before `service install`, which registers the launcher when it is there.
    if ($fetched -contains "meshy-dcc-launcher") {
        $target = Join-Path $InstallDir "meshy-dcc-launcher.exe"
        try {
            if (Test-Path -LiteralPath $target) {
                [System.IO.File]::Replace($downloads["meshy-dcc-launcher"], $target, $null)
            } else {
                [System.IO.File]::Move($downloads["meshy-dcc-launcher"], $target)
            }
        } catch {
            Write-Warning "Could not replace meshy-dcc-launcher.exe (in use?); links keep the previous one."
        }
    }
} finally {
    foreach ($path in @($manifestTmp) + @($downloads.Values)) {
        if (Test-Path -LiteralPath $path) {
            Remove-Item -LiteralPath $path -Force
        }
    }
}

$cli = Join-Path $InstallDir "meshy-dcc.exe"
Write-Host "Installed verified meshy-dcc $manifestVersion to $InstallDir"

Write-Host "Installing the meshy-dcc Skill for the agents on this computer:"
$skill = Start-Process -FilePath $cli -ArgumentList @(
    "--output", "human", "agent-skill", "--execute"
) -Wait -PassThru -NoNewWindow
if ($skill.ExitCode -ne 0) {
    Write-Warning "The meshy-dcc Skill was not installed for every agent; run: meshy-dcc agent-skill"
}

$skipService = $NoService.IsPresent -or ($env:MESHY_DCC_NO_SERVICE -in @("1", "true", "TRUE", "yes", "YES"))
if ($skipService) {
    Write-Host "Skipping background service and meshy-dcc:// registration (-NoService / MESHY_DCC_NO_SERVICE=1)."
} else {
    Write-Host "Registering the background gateway service and meshy-dcc:// URL handler:"
    $svc = Start-Process -FilePath $cli -ArgumentList @(
        "--output", "human", "service", "install"
    ) -Wait -PassThru -NoNewWindow
    if ($svc.ExitCode -ne 0) {
        Write-Warning "Could not register the background service automatically; run: meshy-dcc service install"
    }
}

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
$pathParts = @()
if ($userPath) {
    $pathParts = $userPath -split ";"
}
if ($pathParts -notcontains $InstallDir) {
    $newPath = if ($userPath) { "$userPath;$InstallDir" } else { $InstallDir }
    [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    Write-Host "Added $InstallDir to the user PATH. Open a new terminal before running meshy-dcc."
}
Write-Host ""
Write-Host "Next: run 'meshy-dcc ui' in a new terminal to pick the apps to connect."
