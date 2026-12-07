# Synthetic archive contract test; run with Windows PowerShell 5.1.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$original = $env:LOCALAPPDATA
$originalData = $env:VICTORY_DATA_DIR
$temp = Join-Path ([IO.Path]::GetTempPath()) ("vicity test [local]-" + [Guid]::NewGuid())
$junctionTemp = Join-Path ([IO.Path]::GetTempPath()) ([Guid]::NewGuid().ToString())
$link = Join-Path $junctionTemp 'junction'
$target = Join-Path $junctionTemp 'target'
$collector = Join-Path $PSScriptRoot '..\scripts\support-bundle.ps1'
function Read-Summary([string]$Path) {
    $zip = [IO.Compression.ZipFile]::OpenRead($Path)
    try {
        $reader = [IO.StreamReader]::new($zip.GetEntry('summary.json').Open())
        try { return (ConvertFrom-Json $reader.ReadToEnd()) } finally { $reader.Dispose() }
    } finally { $zip.Dispose() }
}

function Assert-Refused($Arguments, [string]$Expected) {
    try { & $collector @Arguments } catch {
        if ($_.Exception.Message -notlike $Expected) { throw }
        return
    }
    throw "Expected collector refusal matching $Expected"
}

try {
    $env:VICTORY_DATA_DIR = $null
    $env:LOCALAPPDATA = $temp
    $root = Join-Path $temp 'revictory'
    $logs = Join-Path $root 'logs'
    $data = Join-Path $root 'data'
    $title = Join-Path $data '1234ABCD'
    foreach ($dir in $logs,$title) { [void][IO.Directory]::CreateDirectory($dir) }
    $line = 'C:\Users\Private Name\a /home/private/b Z:\\home\\private\\c C:\Users\Alice (created) ok "/home/Ada Lovelace" /home/alice, cache D:\cache'
    $run = Join-Path $logs 'play-20260101-010203-fast-softpages.log'
    [IO.File]::WriteAllText($run, ('x' * 300000) + "`n" + $line)
    [IO.File]::WriteAllText((Join-Path $title 'crashes.log'), $line)
    [IO.File]::WriteAllText((Join-Path $title 'memory.dmp'), 'excluded')
    [IO.File]::WriteAllText((Join-Path $logs 'play-private.log'), 'excluded')
    [IO.File]::WriteAllText((Join-Path $root 'overlay.txt'), "$([char]0xfeff) fsr_profile = quality `nframe_interval_ms = 16.666667`nextra=secret`n")
    $before = (Get-FileHash -LiteralPath $run).Hash
    $exe = Join-Path $temp 'VICITY.EXE'
    [IO.File]::WriteAllText($exe, 'synthetic fingerprint input')
    $path = & $collector -DataDir $data -VictoryExe $exe
    if ((Get-FileHash -LiteralPath $run).Hash -ne $before) { throw 'Modified source log' }
    $archive = [IO.Compression.ZipFile]::OpenRead($path)
    try {
        if (($archive.Entries.FullName | Sort-Object) -join ',' -ne 'crashes.log,play.log,summary.json') {
            throw 'Unexpected archive members'
        }
        foreach ($entry in $archive.Entries) {
            $reader = [IO.StreamReader]::new($entry.Open())
            try { $value = $reader.ReadToEnd() } finally { $reader.Dispose() }
            if ($entry.Name -eq 'summary.json') {
                $summary = ConvertFrom-Json $value
                if ($summary.schema_version -ne 1 -or $summary.saved_overlay.fsr_profile -ne 'quality' -or
                    $summary.play_log -ne 'included' -or $summary.crash_log -ne 'included' -or
                    $summary.victory_exe_sha256 -ne (Get-FileHash -LiteralPath $exe).Hash -or
                    $summary.saved_overlay.frame_interval_ms -ne '16.666667' -or
                    $summary.log_metadata.'play.log'.truncated -ne $true -or
                    $summary.log_metadata.'crashes.log'.truncated -ne $false -or
                    $summary.log_metadata.'play.log'.modified_utc -ne [IO.File]::GetLastWriteTimeUtc($run).ToString('o') -or $value.Contains('secret')) { throw 'Incorrect summary' }
            } elseif ($value -cne 'C:\Users\[profile]\a /home/[profile]/b Z:\\home\\[profile]\\c C:\Users\[profile] (created) ok "/home/[profile]" /home/[profile], cache D:\cache') {
                throw 'Tail selection or redaction failed'
            }
        }
    } finally { $archive.Dispose() }
    [IO.File]::WriteAllBytes($run, [byte[]](0, 1, 2))
    $next = & $collector -DataDir $data
    if ($next -eq $path) { throw 'Reused archive name' }
    $archive = [IO.Compression.ZipFile]::OpenRead($next)
    try { if ($archive.GetEntry('play.log')) { throw 'Included binary input' } }
    finally { $archive.Dispose() }
    if ((Read-Summary $next).play_log -ne 'unreadable') { throw 'Expected unreadable binary input' }
    $empty = Join-Path $temp 'victory.exe'
    [void][IO.Directory]::CreateDirectory($empty)
    Assert-Refused @{ VictoryExe = $empty } '*regular victory.exe*'
    foreach ($bad in 'relative', '\\invalid.invalid\share', '\\?\C:\device', '\\.\pipe\name') {
        Assert-Refused @{ DataDir = $bad } '*absolute local drive*'
        Assert-Refused @{ VictoryExe = $bad } '*absolute local drive*'
    }
    $missing = Read-Summary (& $collector -DataDir (Join-Path $temp 'absent'))
    if ($missing.crash_log -ne 'missing') { throw 'Absent crash directory reported incorrectly' }
    $acl = Get-Acl -LiteralPath $data
    $denied = Get-Acl -LiteralPath $data
    $rule = [Security.AccessControl.FileSystemAccessRule]::new(
        [Security.Principal.WindowsIdentity]::GetCurrent().User, 'ListDirectory', 'Deny')
    $denied.AddAccessRule($rule)
    try {
        Set-Acl -LiteralPath $data -AclObject $denied
        $summary = Read-Summary (& $collector -DataDir $data)
        if ($summary.crash_log -ne 'unreadable') { throw 'Denied enumeration reported incorrectly' }
    } finally { Set-Acl -LiteralPath $data -AclObject $acl }
    [void][IO.Directory]::CreateDirectory($target)
    [void](New-Item -ItemType Junction -Path $link -Target $target)
    if (![IO.Directory]::Exists($link) -or
        !([IO.File]::GetAttributes($link) -band [IO.FileAttributes]::ReparsePoint)) {
        throw 'Expected a directory reparse point for the junction fixture'
    }
    $summary = Read-Summary (& $collector -DataDir $link)
    if ($summary.crash_log -ne 'skipped') { throw 'Linked crash directory reported incorrectly' }
    $env:LOCALAPPDATA = Join-Path $link 'new directory'
    Assert-Refused @{} '*Linked support directory*'
    if ([IO.Directory]::GetFileSystemEntries($target).Length -ne 0) { throw 'Wrote through junction' }
    foreach ($invalidRoot in '', 'relative') {
        $env:LOCALAPPDATA = $invalidRoot
        Assert-Refused @{} '*absolute local drive*'
    }
    $fakeRepo = Join-Path $temp 'fake-repo'
    [void][IO.Directory]::CreateDirectory($fakeRepo)
    [IO.File]::WriteAllText((Join-Path $fakeRepo '.victory-root'), '')
    $env:LOCALAPPDATA = Join-Path $fakeRepo 'missing'
    $refused = $false
    try { & $collector -DataDir $data } catch {
        if ($_.Exception.Message -notlike '*outside the Vicity source tree*') { throw }
        $refused = $true
    }
    if (!$refused -or [IO.Directory]::Exists($env:LOCALAPPDATA)) { throw 'Repository output guard failed' }
} finally {
    $env:VICTORY_DATA_DIR = $originalData
    $env:LOCALAPPDATA = $original
    foreach ($dir in $link,$target,$junctionTemp,$temp) {
        try {
            if ([IO.Directory]::Exists($dir)) {
                $recursive = $dir -eq $target -or $dir -eq $temp
                [IO.Directory]::Delete($dir, $recursive)
            }
        } catch { Write-Warning "Could not remove fixture '$dir' ($($_.Exception.Message))" -WarningAction Continue }
    }
}
