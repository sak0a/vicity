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
    if ($Path -match '(?:^|[\\/])(?:CON|PRN|AUX|NUL|CONIN\$|CONOUT\$|(?:LPT|COM)[0-9])(?:\.|[ \\/]|$)') {
        throw 'Use a regular local filesystem path.'
    }
    $full = [IO.Path]::GetFullPath($Path)
    $drive = [IO.DriveInfo]::new([IO.Path]::GetPathRoot($full))
    if ($drive.DriveType -notin 'Fixed','Removable','Ram') { throw 'Use a local drive.' }
    return $full
}

# Inspect parents first so a linked directory is rejected before probing its
# children. Missing tails are permitted only when preparing the output path.
function Get-PathState([string]$Path, [switch]$Destination) {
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
            return 'missing'
        } catch [IO.DirectoryNotFoundException] {
            return 'missing'
        }
        if ($attrs -band [IO.FileAttributes]::ReparsePoint) { return 'skipped' }
        # Standalone counterpart to victory_core::ensure_outside_repo.
        if ($Destination) {
            if ($part -ne $collectorRoot) {
                try { [void][IO.File]::GetAttributes([IO.Path]::Combine($part, '.victory-root')) }
                catch [IO.FileNotFoundException] { continue }
                catch [IO.DirectoryNotFoundException] { continue }
            }
            throw 'Support bundles must be outside the Vicity source tree.'
        }
    }
    return 'plain'
}

function Hide-Profile([string]$Text) {
    # Repeated separators occur in escaped paths. Spaces can be part of a name.
    $prefix = '([/\\](?:users|home|documents and settings)[/\\]+)'
    # A separator bounds a multi-word component. At an unquoted path end
    # only consume one token, leaving the following diagnostic message intact.
    $word = '[^\s/\\:"<>|?*''()]+'
    $quoted = '(["''](?:[a-z]:)?' + $prefix + ')[^/\\:"<>|?*''\r\n]+(?=["''])'
    $Text = $Text -replace $quoted, '${1}[profile]'
    return $Text -replace ($prefix + $word + '(?: +' + $word + ')*(?=[/\\])|' + $prefix + '[^\s/\\:,"<>|?*''()]+'), '${1}${2}[profile]'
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
        return [pscustomobject]@{ Text = $value; Truncated = ($size -gt $count) }
    } finally { $stream.Dispose() }
}

function Write-Entry([string]$Name, [string]$Value) {
    $entry = $archive.CreateEntry($Name)
    $writer = [IO.StreamWriter]::new($entry.Open(), [Text.UTF8Encoding]::new($false))
    try { $writer.Write($Value) } finally { $writer.Dispose() }
}

function Add-LatestLog([string]$Directory, [string]$Name) {
    $status = 'missing'
    $latest = $null
    try {
        $state = Get-PathState $Directory
        if ($state -ne 'plain') { return $state }
        $items = if ($Name -eq 'play.log') {
            Get-ChildItem -LiteralPath $Directory -File -Filter 'play-*.log' |
                Where-Object { $_.Name -match '^play-\d{8}-\d{6}(?:-(?:cbv|fast|softpages|hwrt))*\.log$' }
        } else {
            Get-ChildItem -LiteralPath $Directory -Directory |
                Where-Object { $_.Name -match '^[0-9a-f]{8}$' }
        }
        foreach ($item in $items) {
            try {
                $candidate = $item.FullName
                if ($Name -eq 'crashes.log') { $candidate = [IO.Path]::Combine($candidate, $Name) }
                $state = Get-PathState $candidate
                if ($state -eq 'missing') { continue }
                if ($state -eq 'skipped') {
                    if ($status -eq 'missing') { $status = 'skipped' }
                    continue
                }
                $info = Get-Item -LiteralPath $candidate -Force
                if ($info -isnot [IO.FileInfo]) {
                    if ($status -eq 'missing') { $status = 'skipped' }
                } elseif (!$latest -or $info.LastWriteTimeUtc -gt $latest.LastWriteTimeUtc) {
                    $latest = $info
                }
            } catch { $status = 'unreadable' }
        }
        if (!$latest) { return $status }
        $state = Get-PathState $latest.FullName
        if ($state -ne 'plain') { return $state }
        $tail = Read-LogTail $latest.FullName 262144
    } catch { return 'unreadable' }
    Write-Entry $Name (Hide-Profile $tail.Text)
    $logMetadata[$Name] = [ordered]@{
        modified_utc = $latest.LastWriteTimeUtc.ToString('o')
        truncated = $tail.Truncated
    }
    return 'included'
}

function Get-Hardware([string]$Class, [string[]]$Fields) {
    try {
        Get-CimInstance -ClassName $Class -Property $Fields -OperationTimeoutSec 5 |
            Select-Object -First 8 | ForEach-Object {
                $row = [ordered]@{}
                foreach ($field in $Fields) {
                    $v = $_.$field
                    if ($v -isnot [string]) { $row[$field] = $v; continue }
                    $row[$field] = Hide-Profile $v.Substring(0, [Math]::Min(256, $v.Length))
                }
                $row
            }
    } catch { Write-Verbose "$Class unavailable" }
}

$collectorRoot = [IO.Directory]::GetParent($PSScriptRoot).FullName
if ([string]::IsNullOrWhiteSpace($env:LOCALAPPDATA)) { throw 'LOCALAPPDATA must specify an absolute local drive path.' }
$root = [IO.Path]::Combine((Get-LocalPath $env:LOCALAPPDATA), 'revictory')
$dir = [IO.Path]::Combine($root, 'support')
if (!$DataDir) { $DataDir = [IO.Path]::Combine($root, 'data') }
$DataDir = Get-LocalPath $DataDir
if ($VictoryExe) { $VictoryExe = Get-LocalPath $VictoryExe }
if ((Get-PathState $dir -Destination) -eq 'skipped') { throw 'Linked support directory.' }
$logs = [IO.Path]::Combine($root, 'logs')

$settings = [ordered]@{}
$overlay = Join-Path $root 'overlay.txt'
try {
    if ((Get-PathState $overlay) -eq 'plain') {
        foreach ($line in ((Read-LogTail $overlay 16384).Text.TrimStart([char]0xfeff) -split '\r?\n')) {
            $line = $line.Trim()
            if ($line -cmatch '^(fsr_profile)\s*=\s*(off|nativeaa|quality|balanced|performance)$' -or
                $line -cmatch '^(fsr_version|fsr_framegen|frame_interval_ms)\s*=\s*([0-9]+(?:\.[0-9]+)?)$') {
                $settings[$Matches[1]] = $Matches[2]
            }
        }
    }
} catch { Write-Verbose 'Saved menu settings unavailable' }
$hash = $null
if ($VictoryExe) {
    if ((Get-PathState $VictoryExe) -ne 'plain') { throw 'Missing or linked runtime executable.' }
    $exe = Get-Item -LiteralPath $VictoryExe
    if ($exe -isnot [IO.FileInfo] -or $exe.Name -notin 'victory.exe','vicity.exe') {
        throw 'Specify a regular victory.exe or vicity.exe file.'
    }
    $inputFile = [IO.File]::Open($VictoryExe, 'Open', 'Read', 'Read')
    try {
        if ($inputFile.Length -gt 512MB) { throw 'Runtime executable exceeds 512 MiB.' }
        $hash = (Get-FileHash -InputStream $inputFile -Algorithm SHA256).Hash
    } finally { $inputFile.Dispose() }
}

if ((Get-PathState $dir -Destination) -eq 'skipped') { throw 'Linked support directory.' }
[void][IO.Directory]::CreateDirectory($dir)
if ((Get-PathState $dir -Destination) -ne 'plain') { throw 'Support directory must be a regular local directory.' }
$path = Join-Path $dir ("vicity-support-" + [Guid]::NewGuid().ToString('N') + ".zip")
$complete = $false
$logMetadata = [ordered]@{}
$archive = $null
$file = [IO.File]::Open($path, 'CreateNew', 'Write', 'None')
try {
    $archive = [IO.Compression.ZipArchive]::new($file, 'Create', $true)
    $summary = [ordered]@{
        schema_version = 1
        created_utc = [DateTime]::UtcNow.ToString('o')
        os = @(Get-Hardware Win32_OperatingSystem Caption,Version,BuildNumber,OSArchitecture)
        cpu = @(Get-Hardware Win32_Processor Name,NumberOfCores,NumberOfLogicalProcessors)
        memory = @(Get-Hardware Win32_ComputerSystem TotalPhysicalMemory)
        gpu = @(Get-Hardware Win32_VideoController Name,DriverVersion)
        victory_exe_sha256 = $hash
        saved_overlay = $settings
        play_log = Add-LatestLog $logs 'play.log'
        crash_log = Add-LatestLog $DataDir 'crashes.log'
    }
    $summary.log_metadata = $logMetadata
    Write-Entry 'summary.json' (ConvertTo-Json $summary -Depth 5)
    $archive.Dispose()
    $file.Dispose()
    $complete = $true
} finally {
    if (!$complete) {
        if ($archive) { try { $archive.Dispose() } catch {} }
        try { $file.Dispose() } catch {}
        try { [IO.File]::Delete($path) } catch { Write-Warning 'Could not remove incomplete archive.' }
    }
}
Write-Host 'Open the ZIP and review every entry before sharing it manually.'
Write-Output $path
