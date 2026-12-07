# Local support collector. Run directly or through support-bundle.cmd.
[CmdletBinding()]
param(
    [string]$DataDir = $env:VICTORY_DATA_DIR,
    [string]$VictoryExe
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression

# Accept filesystem paths on local drives only, before probing any inputs.
function Get-LocalPath([string]$Path) {
    if ($Path -notmatch '^[a-z]:[\\/]' -or $Path.Substring(2).Contains(':')) {
        throw 'Use an absolute local drive path.'
    }
    $full = [IO.Path]::GetFullPath($Path)
    $drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($full))
    if ($drive.DriveType -notin 'Fixed','Removable','Ram') { throw 'Use a local drive.' }
    return $full
}

# Inspect parents first so a linked directory is rejected before probing its
# children. Missing tails are permitted only when preparing the output path.
function Test-PlainPath([string]$Path, [switch]$Destination) {
    $parts = [Collections.Generic.Stack[string]]::new()
    $parent = [IO.DirectoryInfo]::new($Path)
    while ($parent) {
        $parts.Push($parent.FullName)
        $parent = $parent.Parent
    }
    foreach ($part in $parts) {
        try {
            $attrs = [IO.File]::GetAttributes($part)
        } catch [IO.FileNotFoundException] {
            return [bool]$Destination
        } catch [IO.DirectoryNotFoundException] {
            return [bool]$Destination
        }
        if ($attrs -band [IO.FileAttributes]::ReparsePoint) { return $false }
        # Standalone counterpart to victory_core::ensure_outside_repo.
        if ($Destination -and (Test-Path -LiteralPath (Join-Path $part '.victory-root') -PathType Leaf)) {
            throw 'Support bundles must be outside the Vicity source tree.'
        }
    }
    return $true
}

function Hide-Profile([string]$Text) {
    # Repeated separators occur in escaped paths. Spaces can be part of a name.
    return $Text -replace '(?i)([/\\](?:users|home|documents and settings)[/\\]+)[^/\\:"<>|?*\r\n]+', '${1}[profile]'
}

function Read-LogTail([string]$Path, [int]$Limit) {
    $stream = [IO.File]::Open($Path, 'Open', 'Read', 'ReadWrite, Delete')
    try {
        $size = $stream.Length
        $count = [int][Math]::Min([long]$Limit, $size)
        $stream.Position = $size - $count
        $buffer = New-Object byte[] $count
        $read = 0
        while ($read -lt $count) {
            $n = $stream.Read($buffer, $read, $count - $read)
            if (!$n) { break }
            $read += $n
        }
        $start = 0
        if ($size -gt $count) {
            # Drop the partial line (including partial profile names and UTF-8).
            while ($start -lt $read -and $buffer[$start] -ne 10) { $start++ }
            $start = [Math]::Min($read, $start + 1)
        }
        $value = [Text.UTF8Encoding]::new($false, $true).GetString($buffer, $start, $read - $start)
        if ($value -match '[\x00-\x08\x0b\x0c\x0e-\x1a]') { throw 'Non-text input' }
        return $value
    } finally { $stream.Dispose() }
}

function Write-Entry([string]$Name, [string]$Value) {
    $entry = $archive.CreateEntry($Name)
    $writer = [IO.StreamWriter]::new($entry.Open(), [Text.UTF8Encoding]::new($false))
    try { $writer.Write($Value) } finally { $writer.Dispose() }
}

function Add-Log($File, [string]$Name) {
    if (!$File) { return 'missing' }
    try {
        if (!(Test-PlainPath $File.FullName)) { return 'skipped' }
        $value = Hide-Profile (Read-LogTail $File.FullName 262144)
    } catch { return 'unreadable' }
    Write-Entry $Name $value
    return 'included'
}

function Get-Hardware([string]$Class, [string[]]$Fields) {
    try {
        Get-CimInstance -ClassName $Class -Property $Fields -OperationTimeoutSec 5 |
            Select-Object -First 8 | ForEach-Object {
                $row = [ordered]@{}
                foreach ($field in $Fields) {
                    $v = [string]$_.$field
                    $row[$field] = Hide-Profile $v.Substring(0, [Math]::Min(256, $v.Length))
                }
                $row
            }
    } catch { Write-Verbose "$Class unavailable" }
}

$root = Join-Path (Get-LocalPath $env:LOCALAPPDATA) 'revictory'
$dir = Join-Path $root 'support'
if (!(Test-PlainPath $dir -Destination)) { throw 'Linked support directory.' }
if (!$DataDir) { $DataDir = Join-Path $root 'data' }
$DataDir = Get-LocalPath $DataDir
$logs = Join-Path $root 'logs'
$play = if (Test-PlainPath $logs) {
    Get-ChildItem -LiteralPath $logs -File -Filter 'play-*.log' |
        Where-Object { $_.Name -match '^play-\d{8}-\d{6}(?:-(?:cbv|fast|softpages|hwrt))*\.log$' -and (Test-PlainPath $_.FullName) } |
        Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
}
$crash = if (Test-PlainPath $DataDir) {
    Get-ChildItem -LiteralPath $DataDir -Directory |
        Where-Object { $_.Name -match '^[0-9a-f]{8}$' -and (Test-PlainPath $_.FullName) } |
        ForEach-Object { Get-Item -LiteralPath (Join-Path $_.FullName 'crashes.log') -ErrorAction SilentlyContinue } |
        Where-Object { $_ -is [IO.FileInfo] -and (Test-PlainPath $_.FullName) } |
        Sort-Object LastWriteTimeUtc -Descending | Select-Object -First 1
}

$settings = [ordered]@{}
$overlay = Join-Path $root 'overlay.txt'
if (Test-PlainPath $overlay) {
    try {
        foreach ($line in ((Read-LogTail $overlay 16384) -split '\r?\n')) {
            if ($line -cmatch '^(fsr_profile)=(off|nativeaa|quality|balanced|performance)$' -or
                $line -cmatch '^(fsr_version|fsr_framegen|frame_interval_ms)=([0-9]{1,3}(?:\.[0-9]{1,4})?)$') {
                $settings[$Matches[1]] = $Matches[2]
            }
        }
    } catch { Write-Verbose 'Saved menu settings unavailable' }
}
$hash = $null
if ($VictoryExe) {
    $VictoryExe = Get-LocalPath $VictoryExe
    if (!(Test-PlainPath $VictoryExe)) { throw 'Missing or linked runtime executable.' }
    $exe = Get-Item -LiteralPath $VictoryExe
    if ($exe.Name -ine 'victory.exe' -or !(Test-PlainPath $exe.FullName) -or $exe.Length -gt 512MB) {
        throw 'Specify the regular victory.exe used for this run (maximum 512 MiB).'
    }
    $hash = (Get-FileHash -LiteralPath $exe.FullName -Algorithm SHA256).Hash
}

if (!(Test-PlainPath $dir -Destination)) { throw 'Linked support directory.' }
[void][IO.Directory]::CreateDirectory($dir)
if (!(Test-PlainPath $dir)) { throw 'Support directory must be a regular local directory.' }
$path = Join-Path $dir ("vicity-support-" + [Guid]::NewGuid().ToString('N') + ".zip")
$file = [IO.File]::Open($path, 'CreateNew', 'Write', 'None')
try {
    try {
        $archive = [IO.Compression.ZipArchive]::new($file, 'Create', $true)
        try {
            $summary = [ordered]@{
                schema_version = 1
                created_utc = [DateTime]::UtcNow.ToString('o')
                os = @(Get-Hardware Win32_OperatingSystem Caption,Version,BuildNumber,OSArchitecture)
                cpu = @(Get-Hardware Win32_Processor Name,NumberOfCores,NumberOfLogicalProcessors)
                memory = @(Get-Hardware Win32_ComputerSystem TotalPhysicalMemory)
                gpu = @(Get-Hardware Win32_VideoController Name,DriverVersion)
                victory_exe_sha256 = $hash
                saved_overlay = $settings
                play_log = Add-Log $play 'play.log'
                crash_log = Add-Log $crash 'crashes.log'
            }
            Write-Entry 'summary.json' (ConvertTo-Json $summary -Depth 5)
        } finally { $archive.Dispose() }
    } finally { $file.Dispose() }
} catch {
    [IO.File]::Delete($path)
    throw
}
Write-Host 'Open the ZIP and review every entry before sharing it manually.'
Write-Output $path
