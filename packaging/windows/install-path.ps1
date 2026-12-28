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
    $files = [ordered]@{
        cli = Join-Path $Bin 'meshy-dcc.exe'
        server = Join-Path $Bin 'meshy-dcc-server.exe'
        launcher = Join-Path $Bin 'meshy-dcc-launcher.exe'
    }
    $present = @($files.Keys | Where-Object { Test-Path -LiteralPath $files[$_] })
    if (!$present.Count) { return $true }
    if (Test-Path -LiteralPath (Join-Path $Bin 'meshy-dcc.package-manager.json')) { return $false }

    # An interrupted cleanup may have removed any subset, including the CLI.
    # Every remaining file must match its role in the same older release.
    $numeric = [version]($NewVersion -split '[-+]', 2)[0]
    $releases = @($Records | Where-Object { [version]$_.version -lt $numeric })
    foreach ($role in $present) {
        $hash = Get-BinaryHash $files[$role]
        $releases = @($releases | Where-Object { $_.$role -eq $hash })
        if (!$releases.Count) { return $false }
    }

    # Probe each image before deleting any name. Close each handle immediately
    # because the CLI and server may be hard links to the same file. A later
    # lock or delete denial is still possible, so retries recheck all survivors.
    foreach ($role in $present) {
        [IO.File]::Open($files[$role], 'Open', 'ReadWrite', 'None').Dispose()
    }
    foreach ($role in $present) {
        [IO.File]::Delete($files[$role])
    }
    return $true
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
    if ($dir.TrimEnd('\') -eq $bin -or (Edit-Path $raw $bin 'remove') -ceq [string]$raw) { return }
    try {
        $records = Get-Content -LiteralPath "$PSScriptRoot\legacy-releases.json" -Raw | ConvertFrom-Json
        if (Remove-ScriptInstall $bin $Version $records) { return }
    } catch {
        Write-Warning $_.Exception.Message
    }
    Write-Warning "Could not verify or remove the old installation in $bin. Close old Meshy DCC processes, retry setup and run the new meshy-dcc doctor."
    exit 2
}
