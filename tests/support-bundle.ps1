# Synthetic archive contract test; run with Windows PowerShell 5.1.
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.IO.Compression.FileSystem
$original = $env:LOCALAPPDATA
$temp = Join-Path ([IO.Path]::GetTempPath()) ("vicity-test-" + [Guid]::NewGuid())
$collector = Join-Path $PSScriptRoot '..\scripts\support-bundle.ps1'
try {
    $env:LOCALAPPDATA = $temp
    $root = Join-Path $temp 'revictory'
    $logs = Join-Path $root 'logs'
    $data = Join-Path $root 'data'
    $title = Join-Path $data '1234ABCD'
    foreach ($dir in $logs,$title) { [void][IO.Directory]::CreateDirectory($dir) }
    $line = 'C:\Users\Private Name\a /home/private/b Z:\\home\\private\\c'
    $run = Join-Path $logs 'play-20260101-010203-fast-softpages.log'
    [IO.File]::WriteAllText($run, ('x' * 300000) + "`n" + $line)
    [IO.File]::WriteAllText((Join-Path $title 'crashes.log'), $line)
    [IO.File]::WriteAllText((Join-Path $title 'memory.dmp'), 'excluded')
    [IO.File]::WriteAllText((Join-Path $logs 'play-private.log'), 'excluded')
    [IO.File]::WriteAllText((Join-Path $root 'overlay.txt'), "fsr_profile=quality`nextra=secret`n")
    $before = (Get-FileHash -LiteralPath $run).Hash
    $path = & $collector -DataDir $data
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
                    $summary.play_log -ne 'included' -or $value.Contains('secret')) { throw 'Incorrect summary' }
            } elseif ($value -cne 'C:\Users\[profile]\a /home/[profile]/b Z:\\home\\[profile]\\c') {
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
    $env:LOCALAPPDATA = $original
    if ([IO.Directory]::Exists($temp)) { [IO.Directory]::Delete($temp, $true) }
}
