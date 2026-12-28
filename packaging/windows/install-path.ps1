# Called by the per-user installer after the new service has been registered.
param([string] $Action, [string] $Version)

$ErrorActionPreference = 'Stop'

function Edit-Path([string] $Raw, [string] $Dir, [string] $Mode) {
    # Keep the other entries verbatim, including %variables% and empty entries.
    $parts = @()
    if ($Mode -eq 'add') { $parts += $Dir }
    if ($Raw) {
        $parts += @($Raw -split ';' | Where-Object {
            [Environment]::ExpandEnvironmentVariables($_.Trim('"')).TrimEnd('\') -ne $Dir.TrimEnd('\')
        })
    }
    return $parts -join ';'
}

function Get-BinaryHash([string] $File) {
    $item = Get-Item -LiteralPath $File -Force
    if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint -or $item.Length -gt 256MB) {
        throw "Not a regular Meshy DCC executable: $File"
    }
    # Get-FileHash can be missing in Windows PowerShell with inherited module paths.
    $stream = $item.OpenRead()
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        return [BitConverter]::ToString($sha.ComputeHash($stream)).Replace('-', '')
    } finally {
        $sha.Dispose()
        $stream.Dispose()
    }
}

function Remove-ScriptInstall([string] $Bin, [string] $NewVersion, $Records) {
    if (!(Test-Path -LiteralPath $Bin)) { return $true }
    foreach ($dir in @((Split-Path $Bin), $Bin)) {
        if ((Get-Item -LiteralPath $dir -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
            return $false
        }
    }
    $cli = Join-Path $Bin 'meshy-dcc.exe'
    if (!(Test-Path -LiteralPath $cli)) { return $true }
    if (Test-Path -LiteralPath (Join-Path $Bin 'meshy-dcc.package-manager.json')) { return $false }

    # Old scripts left no receipt and these binaries have no version resource.
    # Require the whole release set in the default directory. Never run it.
    $server = Join-Path $Bin 'meshy-dcc-server.exe'
    $launcher = Join-Path $Bin 'meshy-dcc-launcher.exe'
    $hash = Get-BinaryHash $cli
    # Records are stable releases. An equal numeric version (including
    # a prerelease of it) never supersedes the installed stable release.
    $numeric = [version]($NewVersion -split '[-+]', 2)[0]
    foreach ($record in $Records) {
        if ($record.cli -ne $hash -or [version]$record.version -ge $numeric) { continue }
        if ($record.server -ne (Get-BinaryHash $server)) { return $false }
        if ($record.launcher -and $record.launcher -ne (Get-BinaryHash $launcher)) { return $false }
        [IO.File]::Delete($cli)
        [IO.File]::Delete($server)
        if ($record.launcher) { [IO.File]::Delete($launcher) }
        return $true
    }
    return $false
}

if (!$Action) { return }
$dir = $env:MESHY_DCC_INSTDIR
$key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment')
try {
    $raw = $key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $updated = Edit-Path $raw $dir $Action
    if ($updated -cne [string]$raw) {
        $kind = if ($null -eq $raw) { 'ExpandString' } else { $key.GetValueKind('Path') }
        $key.SetValue('Path', $updated, $kind)
    }
} finally {
    $key.Dispose()
}

if ($Action -eq 'add' -and $Version) {
    $bin = Join-Path $HOME '.local\bin'
    # A default script installation also put this directory on the user PATH.
    if ($dir.TrimEnd('\') -eq $bin -or (Edit-Path $raw $bin 'remove') -ceq $raw) { return }
    try {
        $records = Get-Content -LiteralPath "$PSScriptRoot\legacy-releases.json" -Raw | ConvertFrom-Json
        if (Remove-ScriptInstall $bin $Version $records) { return }
    } catch {
        Write-Warning $_.Exception.Message
    }
    Write-Warning "Could not verify or remove the old installation in $bin. Run the new meshy-dcc doctor."
    exit 2
}
