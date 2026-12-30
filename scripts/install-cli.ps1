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
    # Leave setup's binaries, startup entry and uninstall record together.
    # An explicit -InstallDir still requests a separate installation.
    if ($env:OS -eq 'Windows_NT') {
        $key = 'HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Uninstall\MeshyDCC'
        $installed = [Microsoft.Win32.Registry]::GetValue($key, 'InstallLocation', $null)
        if ($installed -and (Test-Path -LiteralPath (Join-Path $installed 'meshy-dcc.exe') -PathType Leaf)) {
            Write-Host "Meshy DCC is already installed by the Windows installer in $installed."
            Write-Host "Use the Windows installer to update it, or uninstall it before running this script."
            return
        }
    }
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

# An intermediate process can pass PowerShell 7 module paths to Windows
# PowerShell 5.1, leaving Get-FileHash unavailable. Stream the file with .NET.
function Get-DownloadSha256([string] $file) {
    $sha256 = [System.Security.Cryptography.SHA256]::Create()
    $stream = $null
    try {
        $stream = (Get-Item -LiteralPath $file -Force).OpenRead()
        return [System.BitConverter]::ToString($sha256.ComputeHash($stream)).Replace("-", "")
    } finally {
        if ($stream) { $stream.Dispose() }
        $sha256.Dispose()
    }
}

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$manifestTmp = Join-Path $InstallDir (".meshy-dcc-manifest-" + [System.Guid]::NewGuid() + ".json")
$binaries = @("meshy-dcc")
# Releases >= 0.4.0 ship the single Multi-Call meshy-dcc binary and omit
# meshy-dcc-server; meshy-dcc-launcher runs link and startup commands without a
# console window (releases before 0.3.0 have none). Download a standalone
# server only when the manifest lists a distinct asset.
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
        $actualSha256 = Get-DownloadSha256 $downloads[$binary]
        if ($actualSha256 -ine $expectedSha256) {
            throw "$binary SHA-256 does not match the official release manifest"
        }
    }
    return $manifestVersion
}

function Install-VerifiedBinaries([string[]] $names) {
    # Windows can rename a running image even when it cannot replace it.
    # Move both names aside before putting either new executable in place.
    $saved = @{}
    $placed = @()
    try {
        foreach ($binary in $names) {
            $target = Join-Path $InstallDir "$binary.exe"
            if (Test-Path -LiteralPath $target) {
                $backup = $downloads[$binary] + ".old"
                [System.IO.File]::Move($target, $backup)
                $saved[$target] = $backup
            }
        }
        foreach ($binary in $names) {
            $target = Join-Path $InstallDir "$binary.exe"
            [System.IO.File]::Move($downloads[$binary], $target)
            $placed += $target
        }
    } catch {
        foreach ($target in $placed) { [System.IO.File]::Delete($target) }
        foreach ($target in $saved.Keys) { [System.IO.File]::Move($saved[$target], $target) }
        throw
    }
    # Only a completed replacement can retire backups. A failed rollback
    # keeps its .old files out of automatic cleanup.
    foreach ($backup in $saved.Values) {
        try {
            [System.IO.File]::Move($backup, [System.IO.Path]::ChangeExtension($backup, "retired"))
        } catch {
            Write-Warning "Could not retire the previous executable at $backup."
        }
    }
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

    if ($fetched -notcontains "meshy-dcc-server") {
        # Older callers need the .exe name for Multi-Call dispatch. A hard
        # link needs no administrator privileges or second download. Create
        # it before replacing either installed file.
        # A prior mirror may have left a partial server download.
        [System.IO.File]::Delete($downloads["meshy-dcc-server"])
        try {
            New-Item -ItemType HardLink -Path $downloads["meshy-dcc-server"] -Target $downloads["meshy-dcc"] | Out-Null
        } catch {
            throw "Cannot create the meshy-dcc-server.exe hard link in $InstallDir. $($_.Exception.Message)"
        }
    }
    Install-VerifiedBinaries @("meshy-dcc-server", "meshy-dcc")
    # Before `service install`, which registers the launcher when it is there.
    if ($fetched -contains "meshy-dcc-launcher") {
        try {
            Install-VerifiedBinaries @("meshy-dcc-launcher")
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

# Runs the installed CLI and returns its exit code. It waits only for the CLI:
# the whole process tree would include the background service that the CLI
# starts. Start-Process -Wait does that, and in Windows PowerShell 5.1 it also
# fails when the CLI has already exited.
function Invoke-InstalledCli([string] $Arguments) {
    # Keep the process handle so Windows PowerShell 5.1 can read the exit code.
    $start = [System.Diagnostics.ProcessStartInfo]::new()
    $start.FileName = $cli
    $start.Arguments = $Arguments
    $start.UseShellExecute = $false
    $process = [System.Diagnostics.Process]::Start($start)
    try {
        $process.WaitForExit()
        return $process.ExitCode
    } finally {
        $process.Dispose()
    }
}

Write-Host "Installing the meshy-dcc Skill for the agents on this computer:"
try {
    $skillExit = Invoke-InstalledCli "--output human agent-skill --execute"
} catch {
    $skillExit = 1
}
if ($skillExit -ne 0) {
    Write-Warning "The meshy-dcc Skill was not installed for every agent; run: meshy-dcc agent-skill"
}

$skipService = $NoService.IsPresent -or ($env:MESHY_DCC_NO_SERVICE -in @("1", "true", "TRUE", "yes", "YES"))
if ($skipService) {
    Write-Host "Skipping background service and meshy-dcc:// registration (-NoService / MESHY_DCC_NO_SERVICE=1)."
} elseif ((Invoke-InstalledCli "--output human service install") -ne 0) {
    Write-Warning "Could not finish background service setup. Run: meshy-dcc service install"
}

# A matching service may still hold its image. Retry on subsequent installs.
$retiredName = '^\.meshy-dcc(?:-server|-launcher)?-[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\.exe\.retired$'
foreach ($file in Get-ChildItem -LiteralPath $InstallDir -Filter ".meshy-dcc-*.exe.retired" -File -Force) {
    if ($file.Name -cmatch $retiredName) {
        Remove-Item -LiteralPath $file.FullName -Force -ErrorAction SilentlyContinue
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
Write-Host "Sign in to your Meshy account in the dashboard, then open a model on meshy.ai and click Send to."
