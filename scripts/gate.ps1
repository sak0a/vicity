# The gate (docs/gate.md): one run of a fixed length with a given build and settings, stopped the way a
# user closes the window, judged by "victory gate-report". The run is started by scripts\play.ps1 with
# its settings (not a copy of them); everything it writes goes to
# %LOCALAPPDATA%\revictory\gate\<time>-<label> (outside the repository: logs and pictures hold game data).
#   scripts\gate.ps1 -RayTracing -AutoAdvance                 (420 s, the diag build, the launcher's game)
#   scripts\gate.ps1 -Victory D:\old\victory.exe -Label old   (another build, the same settings)
#   scripts\gate.ps1 -RayTracing -DryRun                      (what it would run and the checks; starts nothing)
#   scripts\gate.ps1 -Adapter 'RX 9070' -RayTracing           (render on the adapter whose name holds RX 9070)
# Where running scripts is disabled (PSSecurityException), from cmd or PowerShell:
#   powershell -ExecutionPolicy Bypass -File .\scripts\gate.ps1 -RayTracing -AutoAdvance
# -Exe           the game's executable (default: the one the launcher was last given, launcher.txt)
# -Seconds       how long the run lasts from its start, boot and menus included (default 420)
# -FrameCap      the title's frame cap in fps, 0 uncapped (default 30, the project's target): pins
#                VICTORY_FRAME_INTERVAL_MS, so the menu's last cap (overlay.txt) does not decide
# -Build, -Victory, -RayTracing, -HwRt, -More   as in play.ps1 (-HwRt alone: hardware ray tracing in place
#                of the title's builder; with -RayTracing: beside it); -PlayArgs @{SkipIntro=$true; Fsr4K='quality'}
#                passes any other play.ps1 switch
# -InputPlay <file>     a recording to play back (VICTORY_INPUT_PLAY)
# -InputScript <text>   a timed script or its file (VICTORY_INPUT_SCRIPT)
#                       Both are recorded by their SHA-256 (gate-compare refuses runs that played others).
# -AutoAdvance          tap a button through the boot screens until the play clock starts
#                       (VICTORY_INPUT_AUTOADVANCE; -AutoAdvanceWith 'A,3' is the button and period)
#                       docs\input-scripts.md has the formats; builds without scripted input ignore them.
# -Label         a name for the run folder (default: the build, -rt with -RayTracing, -hwrt with -HwRt)
# -Screenshots 60,180,400   the game window's client area to PNG at those seconds into the run
# -NeedCommitMB  the system's commit left a run needs at its start (default 32768: the title commits about
#                30 GB, and complete runs on a 40 GB commit limit ended with 2.4 to 3.8 GB left); with less
#                it does not start, says why and what uses the memory, and leaves a summary with ERROR
# -IgnoreMemoryCheck    start anyway
# -MemoryStopMB  end the run early (and say so) when the system's commit left stays under this for
#                -MemoryStopSeconds (20); default 5% of the physical memory, 1024 to 4096 MB
# -MemoryHardStopMB     end it at once under this (default 2% of the physical memory, 256 to 1024 MB);
#                the commit left is read twice a second
# -Adapter <name or index>   the adapter to render on (VICTORY_D3D12_ADAPTER: an index DXGI gives, else part
#                of its name, 'RX 9070'); wins over a -More naming VICTORY_D3D12_ADAPTER, which counts when
#                -Adapter is not given. Before it starts, the gate asks "victory adapters --json" (no device is
#                made) which adapter the run would render on, and does not start (ERROR, as the memory check)
#                when none would be picked, when it has under -MinAdapterMB of its own memory (default 4096:
#                not an integrated adapter), or when the desktop's primary output is another adapter's
#                (presenting across adapters: a run like that froze the PC) unless -AllowCrossAdapter
# -NoStallStop   do not end the run at once when its log shows the layer's hang line ("no frame begun for
#                N s (still frame M)": the title stalled, FAIL) or "no host D3D12 device" (it renders nothing,
#                ERROR); both stops are on by default
# -CloseTimeout  seconds the title has to end after the close before it is killed (default 60; 10 after
#                a hard memory stop or a no-device stop; a stall stop kills at once)
# -MinPlayS, -SkipS     passed to gate-report (--min-play-s, --skip-s)
# -Reporter      the victory.exe that runs gate-report (default: the newest build here that has it)
# -DryRun (-WhatIf)     print the resolved command line, settings, limits and the memory check; start nothing
# Only processes the gate started (its PowerShell and what that starts: a job object) are ever closed or killed.
param(
    [string]$Exe,
    [int]$Seconds = 420,
    [double]$FrameCap = 30,
    [ValidateSet('diag', 'release')][string]$Build = 'diag',
    [string]$Victory,
    [switch]$RayTracing,
    [switch]$HwRt,
    [hashtable]$More = @{},
    [hashtable]$PlayArgs = @{},
    [string]$InputPlay,
    [string]$InputScript,
    [switch]$AutoAdvance,
    [string]$AutoAdvanceWith = 'A',
    [string]$Label,
    [string]$Screenshots,
    [int]$NeedCommitMB = 32768,
    [switch]$IgnoreMemoryCheck,
    [int]$MemoryStopMB = 0,
    [int]$MemoryStopSeconds = 20,
    [int]$MemoryHardStopMB = 0,
    [string]$Adapter,
    [int]$MinAdapterMB = 4096,
    [switch]$AllowCrossAdapter,
    [switch]$NoStallStop,
    [int]$CloseTimeout = 60,
    [double]$MinPlayS = 300,
    [double]$SkipS = 0,
    [string]$Reporter,
    [Alias('WhatIf')][switch]$DryRun
)
$repo =(Resolve-Path (Join-Path $PSScriptRoot '..')).Path
$play = Join-Path $PSScriptRoot 'play.ps1'

Add-Type -ReferencedAssemblies System.Drawing -TypeDefinition @'
using System;
using System.Drawing;
using System.Drawing.Imaging;
using System.Runtime.InteropServices;

public static class GateNative {
    [StructLayout(LayoutKind.Sequential)]
    struct PerformanceInformation {
        public uint cb;
        public UIntPtr CommitTotal, CommitLimit, CommitPeak, PhysicalTotal, PhysicalAvailable, SystemCache,
            KernelTotal, KernelPaged, KernelNonpaged, PageSize;
        public uint HandleCount, ProcessCount, ThreadCount;
    }
    [StructLayout(LayoutKind.Sequential)] struct Rect { public int Left, Top, Right, Bottom; }
    [StructLayout(LayoutKind.Sequential)] struct Point { public int X, Y; }
    delegate bool EnumProc(IntPtr window, IntPtr data);

    [DllImport("psapi.dll")] static extern bool GetPerformanceInfo(ref PerformanceInformation p, uint cb);
    [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc f, IntPtr data);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr w, out uint pid);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr w);
    [DllImport("user32.dll")] static extern IntPtr GetWindow(IntPtr w, uint cmd);
    [DllImport("user32.dll")] public static extern bool IsIconic(IntPtr w);
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr w, out Rect r);
    [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr w, ref Point p);
    [DllImport("user32.dll")] static extern bool PostMessage(IntPtr w, uint msg, IntPtr wp, IntPtr lp);
    [DllImport("user32.dll")] static extern bool PrintWindow(IntPtr w, IntPtr dc, uint flags);
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("kernel32.dll", CharSet = CharSet.Unicode)] static extern IntPtr CreateJobObject(IntPtr attributes, string name);
    [DllImport("kernel32.dll")] static extern bool AssignProcessToJobObject(IntPtr job, IntPtr process);
    [DllImport("kernel32.dll")] static extern IntPtr OpenProcess(uint access, bool inherit, int pid);
    [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")] static extern bool QueryInformationJobObject(IntPtr job, int infoClass, IntPtr info, int length, IntPtr returned);

    // A job object holding the process `pid` (and, from then on, every process it starts: they
    // join it unless they ask to break away). Zero when that cannot be done.
    public static IntPtr Job(int pid) {
        IntPtr job = CreateJobObject(IntPtr.Zero, null);
        if (job == IntPtr.Zero) return IntPtr.Zero;
        IntPtr process = OpenProcess(0x0100 | 0x0001, false, pid);   // PROCESS_SET_QUOTA | PROCESS_TERMINATE
        bool ok = process != IntPtr.Zero && AssignProcessToJobObject(job, process);
        if (process != IntPtr.Zero) CloseHandle(process);
        if (!ok) { CloseHandle(job); return IntPtr.Zero; }
        return job;
    }

    // The ids of the processes in the job now (JobObjectBasicProcessIdList); null on failure.
    public static int[] Members(IntPtr job) {
        const int room = 1024;
        int size = 8 + IntPtr.Size * room;
        IntPtr buffer = Marshal.AllocHGlobal(size);
        try {
            if (!QueryInformationJobObject(job, 3, buffer, size, IntPtr.Zero)) return null;
            int n = Math.Min(Marshal.ReadInt32(buffer, 4), room);
            var ids = new int[n];
            for (int i = 0; i < n; i++) ids[i] = (int)Marshal.ReadIntPtr(buffer, 8 + i * IntPtr.Size).ToInt64();
            return ids;
        } finally { Marshal.FreeHGlobal(buffer); }
    }

    // The system's commit left, its limit and the physical memory, in MB.
    public static long[] Memory() {
        var p = new PerformanceInformation();
        p.cb = (uint)Marshal.SizeOf(typeof(PerformanceInformation));
        if (!GetPerformanceInfo(ref p, p.cb)) return null;
        ulong page = (ulong)p.PageSize;
        ulong total = (ulong)p.CommitTotal, limit = (ulong)p.CommitLimit, physical = (ulong)p.PhysicalTotal;
        return new long[] { (long)((limit - total) * page >> 20), (long)(limit * page >> 20), (long)(physical * page >> 20) };
    }

    // The largest visible top-level window without an owner of any of these processes.
    public static IntPtr MainWindow(int[] pids) {
        IntPtr best = IntPtr.Zero;
        long bestArea = -1;
        EnumWindows(delegate (IntPtr w, IntPtr data) {
            uint pid;
            GetWindowThreadProcessId(w, out pid);
            if (Array.IndexOf(pids, (int)pid) < 0 || !IsWindowVisible(w) || GetWindow(w, 4) != IntPtr.Zero) return true;
            Rect r;
            GetClientRect(w, out r);
            long area = (long)(r.Right - r.Left) * (r.Bottom - r.Top);
            if (area > bestArea) { best = w; bestArea = area; }
            return true;
        }, IntPtr.Zero);
        return best;
    }

    // What the close button sends (WM_SYSCOMMAND, SC_CLOSE): the runtime's window procedure suspends
    // the title and ends the process on it (victory-hle lifecycle.rs). A bare WM_CLOSE would go to
    // the title's own procedure.
    public static bool Close(IntPtr w) {
        return PostMessage(w, 0x0112, (IntPtr)0xF060, IntPtr.Zero);
    }

    static bool Black(Bitmap b) {
        for (int y = 0; y < 8; y++)
            for (int x = 0; x < 8; x++) {
                Color c = b.GetPixel(b.Width * (2 * x + 1) / 16, b.Height * (2 * y + 1) / 16);
                if (c.R != 0 || c.G != 0 || c.B != 0) return false;
            }
        return true;
    }

    // The client area to a PNG: PrintWindow first (the window's own picture, also when other
    // windows cover it), the screen where that gives nothing (then what covers it shows).
    // A minimised window is not captured. Returns how it was taken, or why not, starting "not".
    public static string Capture(IntPtr w, string file) {
        if (w == IntPtr.Zero) return "not taken: no window";
        if (IsIconic(w)) return "not taken: the window is minimised";
        Rect r;
        if (!GetClientRect(w, out r) || r.Right - r.Left <= 0 || r.Bottom - r.Top <= 0) return "not taken: no client area";
        int width = r.Right - r.Left, height = r.Bottom - r.Top;
        using (var bitmap = new Bitmap(width, height, PixelFormat.Format32bppArgb)) {
            bool printed;
            using (var g = Graphics.FromImage(bitmap)) {
                IntPtr dc = g.GetHdc();
                printed = PrintWindow(w, dc, 1 | 2);
                g.ReleaseHdc(dc);
            }
            string how = "the window's own picture (PrintWindow)";
            if (!printed || Black(bitmap)) {
                var p = new Point();
                ClientToScreen(w, ref p);
                using (var g = Graphics.FromImage(bitmap)) g.CopyFromScreen(p.X, p.Y, 0, 0, new Size(width, height));
                how = "the screen where the window is (windows over it show)";
            }
            bitmap.Save(file, ImageFormat.Png);
            return how;
        }
    }
}
'@
[void][GateNative]::SetProcessDPIAware()

# --- What the run is ----------------------------------------------------------------------------------
if (-not $Exe) {
    $kept = Join-Path $env:LOCALAPPDATA 'revictory\launcher.txt'
    if (Test-Path $kept) {
        $line = Select-String -Path $kept -Pattern '^exe=(.+)$' | Select-Object -First 1
        if ($line) { $Exe = $line.Matches[0].Groups[1].Value.Trim() }
    }
}
if (-not $Exe) { Write-Host '-Exe <path of your own copy''s executable> is needed (the launcher has not been given one).'; exit 1 }
if (-not $Victory) { $Victory = Join-Path $repo "target\$Build\victory.exe" }
if (-not $Label) { $Label = $Build + $(if ($RayTracing) { '-rt' } else { '' }) + $(if ($HwRt) { '-hwrt' } else { '' }) }
$Label = $Label -replace '[^A-Za-z0-9._-]', '_'
$runDir = Join-Path $env:LOCALAPPDATA ('revictory\gate\' + (Get-Date -Format 'yyyyMMdd-HHmmss') + "-$Label")
if ($runDir.StartsWith($repo + '\', [StringComparison]::OrdinalIgnoreCase)) { Write-Host "The run folder $runDir is inside the repository."; exit 1 }
$log = Join-Path $runDir 'victory.log'

$settingsMore = @{}
foreach ($k in $More.Keys) { $settingsMore[$k] = $More[$k] }
$settingsMore['VICTORY_LOG_FILE'] = $log
if ($InputPlay) {
    if (-not (Test-Path -PathType Leaf $InputPlay)) { Write-Host "No $InputPlay."; exit 1 }
    $settingsMore['VICTORY_INPUT_PLAY'] = (Resolve-Path $InputPlay).Path
}
if ($InputScript) {
    $settingsMore['VICTORY_INPUT_SCRIPT'] = $(if (Test-Path -PathType Leaf $InputScript) { (Resolve-Path $InputScript).Path } else { $InputScript })
}
if ($AutoAdvance) { $settingsMore['VICTORY_INPUT_AUTOADVANCE'] = $AutoAdvanceWith }
# The frame cap, pinned: else play.ps1 takes the menu's last one (overlay.txt). -More naming it wins
# when -FrameCap is not given.
if ($FrameCap -lt 0) { Write-Host '-FrameCap is frames a second, or 0 for none.'; exit 1 }
if ($PSBoundParameters.ContainsKey('FrameCap') -or -not $More.ContainsKey('VICTORY_FRAME_INTERVAL_MS')) {
    $settingsMore['VICTORY_FRAME_INTERVAL_MS'] = $(if ($FrameCap -eq 0) { '0' } else { (1000.0 / $FrameCap).ToString('0.###', [Globalization.CultureInfo]::InvariantCulture) })
}
# The adapter, pinned the same way: -Adapter wins, else a -More naming it ('' unpins). play.ps1 passes
# the run no VICTORY_ setting of this window, so this is the only pin the run can have.
if ($PSBoundParameters.ContainsKey('Adapter')) {
    if ($Adapter.Trim()) { $settingsMore['VICTORY_D3D12_ADAPTER'] = $Adapter.Trim() } else { $settingsMore.Remove('VICTORY_D3D12_ADAPTER') }
}
$capMs = "$($settingsMore['VICTORY_FRAME_INTERVAL_MS'])"
$capValue = 0.0
$capShown = $(if ([double]::TryParse($capMs, [Globalization.NumberStyles]::Float, [Globalization.CultureInfo]::InvariantCulture, [ref]$capValue) -and $capValue -gt 0) {
        (1000.0 / $capValue).ToString('0.#', [Globalization.CultureInfo]::InvariantCulture) + " fps (VICTORY_FRAME_INTERVAL_MS=$capMs)"
    } else { "uncapped (VICTORY_FRAME_INTERVAL_MS=$capMs)" })

# What the run plays, by content: the recording's and the script's SHA-256 (a script given inline is
# hashed as its text), so runs that played other input are not compared (gate-compare).
function Hash-Of([string]$what) {
    if (Test-Path -PathType Leaf -LiteralPath $what) { return (Get-FileHash -Algorithm SHA256 -LiteralPath $what).Hash.ToLowerInvariant() }
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return (($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($what)) | ForEach-Object { $_.ToString('x2') }) -join '') } finally { $sha.Dispose() }
}
$inputParts = @()
if ($settingsMore['VICTORY_INPUT_PLAY']) { $inputParts += 'play:' + (Hash-Of "$($settingsMore['VICTORY_INPUT_PLAY'])") }
if ($settingsMore['VICTORY_INPUT_SCRIPT']) { $inputParts += 'script:' + (Hash-Of "$($settingsMore['VICTORY_INPUT_SCRIPT'])") }
$inputId = $(if ($inputParts) { $inputParts -join ' ' } else { 'none' })

$splat = @{}
foreach ($k in $PlayArgs.Keys) { $splat[$k] = $PlayArgs[$k] }
$splat['Exe'] = $Exe
$splat['Build'] = $Build
$splat['Victory'] = $Victory
$splat['Log'] = $true
$splat['More'] = $settingsMore
if ($RayTracing) { $splat['RayTracing'] = $true }
if ($HwRt) { $splat['HwRt'] = $true }

$memory = [GateNative]::Memory()
if ($MemoryStopMB -le 0) {
    $MemoryStopMB = [int][Math]::Min(4096, [Math]::Max(1024, $memory[2] * 0.05))
}
# Under this the run is ended at once: DirectStorage's reads already failed (error 1450) with 554 MB
# left (gate run explore-1), and at the limit the title dies without a word.
if ($MemoryHardStopMB -le 0) {
    $MemoryHardStopMB = [int][Math]::Min(1024, [Math]::Max(256, $memory[2] * 0.02))
}
$MemoryHardStopMB = [Math]::Min($MemoryHardStopMB, $MemoryStopMB)

# --- Before anything starts: is there memory for a run? ------------------------------------------------
# The title commits about 30 GB. A run started with 8.3 GB of commit left reached its first present,
# fell to 554 MB left and lost its reads in 4 s (explore-1); complete runs on this 40 GB limit ended
# with 2.4 to 3.8 GB left. So: -NeedCommitMB left at the start, and a limit that can give it.
function Memory-Check {
    if (-not $memory) { return [pscustomobject]@{ ok = $true; lines = @('The commit left could not be read (GetPerformanceInfo): not checked.'); fix = $null } }
    $left, $limit = $memory[0], $memory[1]
    $lines = @(('Commit left {0} MB of a limit of {1} MB (in use {2} MB); a run needs {3} MB left at its start (-NeedCommitMB).' -f $left, $limit, ($limit - $left), $NeedCommitMB))
    if ($left -ge $NeedCommitMB) { return [pscustomobject]@{ ok = $true; lines = $lines; fix = $null } }
    $short = $NeedCommitMB - $left
    # The largest users of commit by private bytes, by program (several processes of one program summed).
    $programs = @(Get-Process -ErrorAction SilentlyContinue | Group-Object ProcessName | ForEach-Object {
            [pscustomobject]@{ name = $_.Name; count = $_.Count; mb = [long](($_.Group | Measure-Object PrivateMemorySize64 -Sum).Sum / 1MB) }
        } | Sort-Object mb -Descending)
    $users = @($programs | Select-Object -First 10)
    $lines += 'The largest users by private bytes (commit), by program:'
    $lines += @($users | ForEach-Object { '  {0,7} MB  {1}{2}' -f $_.mb, $_.name, $(if ($_.count -gt 1) { " ($($_.count) processes)" } else { '' }) })
    $private = ($programs | Measure-Object mb -Sum).Sum
    $lines += ('  {0,7} MB  the rest of the commit in use, in no program''s private bytes: shared memory, the kernel''s and the drivers'' (often only a restart frees it)' -f [Math]::Max(0, ($limit - $left) - $private))
    # About 4 GB is the system's own even with every program closed.
    $room = $limit - 4096
    if ($room -lt $NeedCommitMB) {
        $fix = 'Enlarge the pagefile by at least {0} MB (System > About > Advanced system settings > Performance > Advanced > Virtual memory; a restart may be needed): this limit cannot give {1} MB even with every program closed.' -f ($NeedCommitMB - $room), $NeedCommitMB
    } else {
        $fix = 'Close programs to free {0} MB of commit (the largest above), or enlarge the pagefile by as much; then start the gate again. -IgnoreMemoryCheck starts anyway.' -f $short
    }
    [pscustomobject]@{ ok = $false; lines = $lines; fix = $fix; reason = ('{0} MB of commit left at the start, {1} needed (-NeedCommitMB): the run would run out of memory' -f $left, $NeedCommitMB); users = $users }
}

# --- Before anything starts: which adapter would the run render on? -----------------------------------
# Three runs of one morning (2026-12-02) went wrong without a word until their logs were read: unpinned,
# a run took the integrated adapter (485 MB) and lost its device; pinned with VICTORY_D3D12_ADAPTER=9070
# (read then as an index) a run made no device and rendered nothing for 420 s; pinned to the RX 9070 XT
# while the desktop's only output was the integrated adapter's, a run stopped presenting 4 s in and the
# PC froze. "victory adapters --json" says which adapter the layer would take with the run's pin, and
# whose output the desktop's primary one is, from DXGI alone (no device is made).
# The builds of this tree, the newest first (an older diag build would judge with older rules).
function Repo-Builds {
    @('diag', 'release') | ForEach-Object { Join-Path $repo "target\$_\victory.exe" } | Where-Object { Test-Path $_ } |
        Sort-Object { (Get-Item $_).LastWriteTimeUtc } -Descending
}
function Find-Lister {
    $candidates = @(@($Victory, $Reporter) + @(Repo-Builds)) | Where-Object { $_ -and (Test-Path $_) }
    foreach ($c in $candidates) {
        & $c adapters --help *> $null
        if ($LASTEXITCODE -eq 0) { return $c }
    }
    return $null
}
function Adapter-Check {
    $pin = "$($settingsMore['VICTORY_D3D12_ADAPTER'])".Trim()
    $info = [ordered]@{ requested = $(if ($pin) { $pin } else { $null }); min_adapter_mb = $MinAdapterMB; allow_cross_adapter = [bool]$AllowCrossAdapter }
    $lister = Find-Lister
    if (-not $lister) {
        return [pscustomobject]@{ ok = $false; info = $info; lines = @()
            reason = 'no victory.exe here has the adapters command, so the adapter the run would render on cannot be checked (build one: cargo build --release -p victory)' }
    }
    $info.lister = $lister
    # The run's own pin and nothing else: play.ps1 drops what this window has.
    $saved = $env:VICTORY_D3D12_ADAPTER
    try {
        if ($pin) { $env:VICTORY_D3D12_ADAPTER = $pin } else { Remove-Item Env:VICTORY_D3D12_ADAPTER -ErrorAction SilentlyContinue }
        $text = (& $lister adapters --json 2>$null) -join "`n"
        $code = $LASTEXITCODE
    } finally {
        if ($null -ne $saved) { $env:VICTORY_D3D12_ADAPTER = $saved } else { Remove-Item Env:VICTORY_D3D12_ADAPTER -ErrorAction SilentlyContinue }
    }
    $j = $null
    if ($code -eq 0) { try { $j = $text | ConvertFrom-Json } catch { $j = $null } }
    if (-not $j) {
        return [pscustomobject]@{ ok = $false; info = $info; lines = @()
            reason = "the adapters could not be listed (`"$lister`" adapters --json ended with $code), so the adapter the run would render on cannot be checked" }
    }
    $lines = @($j.adapters | ForEach-Object {
            $outs = @($_.outputs | ForEach-Object { '{0} at {1}{2}' -f $_.device_name, ($_.desktop -join ','), $(if ($_.primary) { ' (primary)' } elseif (-not $_.attached_to_desktop) { ' (not on the desktop)' } else { '' }) })
            'adapter {0} "{1}": {2} MB of its own{3}; outputs: {4}' -f $_.index, $_.name, $_.dedicated_mb, $(if ($_.software) { ', software' } else { '' }), $(if ($outs) { $outs -join ', ' } else { 'none' })
        })
    $p = $j.pick
    $owner = $j.primary_output
    $ownerText = $(if ($owner) { '"{0}" ({1})' -f $owner.adapter, $owner.device_name } else { 'no adapter (no output holds the desktop''s 0,0)' })
    $lines += "The desktop's primary output: $ownerText."
    $info.gate_pick = $p.name; $info.gate_pick_index = $p.index; $info.gate_pick_dedicated_mb = $p.dedicated_mb
    $info.gate_pick_owns_primary_output = $p.owns_primary_output; $info.how = $p.how; $info.expected = $p.expected
    $info.primary_output_adapter = $(if ($owner) { $owner.adapter } else { $null })
    if ($null -eq $p.index) {
        $lines += "Picked: none: $($p.how)."
        return [pscustomobject]@{ ok = $false; info = $info; lines = $lines; reason = "no hardware adapter would be picked: $($p.how)" }
    }
    $lines += ('Picked: adapter {0} "{1}", {2} MB of its own: {3}.' -f $p.index, $p.name, $p.dedicated_mb, $p.how)
    $owns = [bool]$p.owns_primary_output
    $info.gate_check = ('picked "{0}" (adapter {1}), {2} MB dedicated, owns the desktop''s primary output: {3}; {4}; the primary output belongs to {5}' -f
        $p.name, $p.index, $p.dedicated_mb, $(if ($owns) { 'yes' } else { 'no' }), $p.how, $ownerText)
    if ([long]$p.dedicated_mb -lt $MinAdapterMB) {
        return [pscustomobject]@{ ok = $false; info = $info; lines = $lines
            reason = ('the run would render on "{0}", {1} MB of its own memory, under {2} MB (-MinAdapterMB): an integrated adapter? Pin the discrete one with -Adapter' -f $p.name, $p.dedicated_mb, $MinAdapterMB) }
    }
    if (-not $owns -and -not $AllowCrossAdapter) {
        return [pscustomobject]@{ ok = $false; info = $info; lines = $lines
            reason = ('presenting across adapters: the desktop''s primary output belongs to {0}, the title would render on "{1}" (a run like this froze the PC on 2026-12-02). Connect the display to "{1}" and make it the primary one, or pin the adapter that owns it with -Adapter; -AllowCrossAdapter starts anyway' -f $ownerText, $p.name) }
    }
    if (-not $owns) { $info.gate_check += '; started anyway (-AllowCrossAdapter)' }
    [pscustomobject]@{ ok = $true; info = $info; lines = $lines; reason = $null }
}

# Not started: a summary with ERROR and the reason in the run folder, for whoever runs the gate
# unattended (the same file and exit code as a run that cannot be judged).
function Write-Refusal([string]$reason, [string[]]$lines, $extra) {
    New-Item -ItemType Directory -Force $runDir | Out-Null
    $summary = [ordered]@{
        schema = 'victory-gate-summary/1'; log = $null; verdict = 'ERROR'
        reasons = @("not started: $reason"); notes = @($lines)
        identity = [ordered]@{ label = $Label; nominal_seconds = $Seconds; frame_cap_setting = $capShown }
        # The adapter the run would have rendered on (gate-report's "adapter" fields).
        adapter = $(if ($adapterCheck) { $adapterCheck.info } else { $null })
        preflight = $extra
    }
    $utf8 = New-Object Text.UTF8Encoding $false
    [IO.File]::WriteAllText((Join-Path $runDir 'summary.json'), ($summary | ConvertTo-Json -Depth 6), $utf8)
    [IO.File]::WriteAllLines((Join-Path $runDir 'report.txt'), [string[]](@("ERROR  not started: $reason") + @($lines | ForEach-Object { "  $_" })), $utf8)
    Write-Host "ERROR  not started: $reason"
    $lines | ForEach-Object { Write-Host "  $_" }
    Write-Host "Run folder: $runDir"
    exit 3
}
$shots = @()
if ($Screenshots) { $shots = @($Screenshots -split '[,; ]+' | Where-Object { $_ } | ForEach-Object { [double]$_ } | Sort-Object) }

# The victory.exe that judges the log: one that knows gate-report (an older build under test may not).
function Find-Reporter {
    $candidates = @(@($Reporter) + @(Repo-Builds) + @($Victory)) | Where-Object { $_ -and (Test-Path $_) }
    foreach ($c in $candidates) {
        & $c gate-report --help *> $null
        if ($LASTEXITCODE -eq 0) { return $c }
    }
    return $null
}
$reportArgs = @('gate-report', $log, '--json', (Join-Path $runDir 'summary.json'), '--min-play-s', "$MinPlayS", '--skip-s', "$SkipS")
$names = @('victory') + @([IO.Path]::GetFileNameWithoutExtension($Exe))
$running = @(Get-Process -Name $names -ErrorAction SilentlyContinue)
$check = Memory-Check
$adapterCheck = Adapter-Check

if ($DryRun) {
    Write-Host "Run folder (not made): $runDir"
    Write-Host "Would run for $Seconds s from its start, then close the window (WM_SYSCOMMAND SC_CLOSE), killing after $CloseTimeout s more."
    Write-Host "Frame cap: $capShown. Input played: $inputId."
    Write-Host ("Memory: {0} MB left to commit of {1} MB, {2} MB physical; the memory stop ends the run under {3} MB for {4} s, or at once under {5} MB (read twice a second)." -f $memory[0], $memory[1], $memory[2], $MemoryStopMB, $MemoryStopSeconds, $MemoryHardStopMB)
    $check.lines | ForEach-Object { Write-Host "  $_" }
    if (-not $check.ok) {
        Write-Host "  A real run would not start$(if ($IgnoreMemoryCheck) { ' without -IgnoreMemoryCheck (given: it would start)' }): $($check.reason)."
        Write-Host "  $($check.fix)"
    }
    $asked = $(if ($adapterCheck.info.lister) { ' ("{0}" adapters --json)' -f $adapterCheck.info.lister } else { '' })
    Write-Host "Adapter$($asked):"
    $adapterCheck.lines | ForEach-Object { Write-Host "  $_" }
    if ($adapterCheck.ok) {
        Write-Host "  The adapter check passes$(if ($adapterCheck.info.gate_pick_owns_primary_output -eq $false) { ' (presenting across adapters: -AllowCrossAdapter given)' })."
    } else {
        Write-Host "  A real run would not start: $($adapterCheck.reason)."
    }
    Write-Host $(if ($NoStallStop) { 'Stall and no-device stops: off (-NoStallStop).' } else { 'Stall and no-device stops: on (the log is read twice a second; the layer''s hang line kills the run at once, "no host D3D12 device" closes it).' })
    if ($shots) { Write-Host "Screenshots at $($shots -join ', ') s." }
    if ($running) { Write-Host "Running now (a real run would refuse to start): $(($running | ForEach-Object { "$($_.Name) $($_.Id)" }) -join ', ')" }
    $shown = ($splat.Keys | Sort-Object | ForEach-Object {
            $v = $splat[$_]
            if ($v -is [hashtable]) { "-$_ @{" + (($v.Keys | Sort-Object | ForEach-Object { "$_='$($v[$_])'" }) -join '; ') + '}' }
            elseif ($v -is [bool]) { "-$_" }
            else { "-$_ '$v'" }
        }) -join ' '
    Write-Host "Through: $play $shown"
    & $play @splat -DryRun
    $r = Find-Reporter
    if (-not $r) { $r = '(no victory.exe with gate-report built yet)' }
    Write-Host ('Then: "{0}" {1}' -f $r, ($reportArgs -join ' '))
    exit 0
}

if (-not (Test-Path $Victory)) { Write-Host "No $Victory. Build it first (README.md)."; exit 1 }
if (-not (Test-Path $Exe)) { Write-Host "No $Exe."; exit 1 }
if ($running) {
    $who = ($running | ForEach-Object { "$($_.Name) $($_.Id)" }) -join ', '
    Write-Refusal "already running: $who (one run at a time; the gate closes only what it started)" @() ([ordered]@{ running = @($running | ForEach-Object { [ordered]@{ name = $_.Name; id = $_.Id } }) })
}
if (-not $check.ok) {
    if ($IgnoreMemoryCheck) {
        Write-Host "Starting anyway (-IgnoreMemoryCheck): $($check.reason)."
    } else {
        Write-Refusal $check.reason (@($check.lines) + @($check.fix)) ([ordered]@{
                commit_left_mb = $memory[0]; commit_limit_mb = $memory[1]; physical_mb = $memory[2]; need_commit_mb = $NeedCommitMB
                largest_users = @($check.users | ForEach-Object { [ordered]@{ program = $_.name; processes = $_.count; private_mb = $_.mb } })
                what_to_do = $check.fix
            })
    }
}
if (-not $adapterCheck.ok) {
    Write-Refusal $adapterCheck.reason $adapterCheck.lines ([ordered]@{ adapter_check = $adapterCheck.reason })
}
New-Item -ItemType Directory -Force $runDir | Out-Null
Write-Host "Run folder: $runDir"

$events = New-Object System.Collections.Generic.List[string]
function Note([string]$text) {
    $stamp = (Get-Date).ToUniversalTime().ToString("yyyy-MM-dd'T'HH:mm:ss.ffffff'Z'")
    $events.Add("$stamp  INFO gate.ps1: $text")
    Write-Host "gate: $text"
}

# --- Identity: which build, which game, which tree ---------------------------------------------------
$vfile = Get-Item $Victory
Note "run label=$Label seconds=$Seconds frame_interval_ms=$capMs"
Note "frame cap: $capShown"
Note "build victory=$($vfile.FullName)"
Note "build victory_sha256=$((Get-FileHash -Algorithm SHA256 $vfile.FullName).Hash.ToLowerInvariant())"
Note "build victory_size=$($vfile.Length)"
Note "build victory_modified=$($vfile.LastWriteTimeUtc.ToString("yyyy-MM-dd'T'HH:mm:ss'Z'"))"
Note "build title_sha256=$((Get-FileHash -Algorithm SHA256 $Exe).Hash.ToLowerInvariant())"
$git = (& git -C $repo rev-parse --short HEAD 2>$null)
if ($git) {
    $dirty = (& git -C $repo status --porcelain 2>$null)
    Note "build source_tree=$git$(if ($dirty) { '-dirty' })"
}
Note "build input=$inputId"
Note ("build machine=physical {0} MB, commit limit {1} MB; memory stop under {2} MB for {3} s, at once under {4} MB" -f $memory[2], $memory[1], $MemoryStopMB, $MemoryStopSeconds, $MemoryHardStopMB)
$check.lines | Select-Object -First 1 | ForEach-Object { Note "memory check: $_$(if (-not $check.ok) { ' Started anyway (-IgnoreMemoryCheck).' })" }
# gate-report reads this line into its "adapter" fields (gate_pick, ...).
Note "adapter check: $($adapterCheck.info.gate_check)"
if ($NoStallStop) { Note 'the stall and no-device stops are off (-NoStallStop)' }

# Crash records go beside the log of each title's data (victory run: <data_dir>\<title id>\crashes.log).
$dataDir = Join-Path $env:LOCALAPPDATA 'revictory\data'
$cfg = (& $Victory config 2>$null) | Select-String -Pattern '^data_dir\s*:\s*(.+?)\s*$' | Select-Object -First 1
if ($cfg) { $dataDir = $cfg.Matches[0].Groups[1].Value }
$crashLogs = @{}
Get-ChildItem -Path $dataDir -Filter crashes.log -Recurse -Depth 1 -ErrorAction SilentlyContinue | ForEach-Object { $crashLogs[$_.FullName] = $_.Length }

# --- The run -----------------------------------------------------------------------------------------
$splat['SettingsOut'] = Join-Path $runDir 'settings.txt'
$splat | Export-Clixml -LiteralPath (Join-Path $runDir 'play-args.xml')
$q = { param($s) "'" + ($s -replace "'", "''") + "'" }
$starter = Join-Path $runDir 'start.ps1'
$go = Join-Path $runDir 'go'
# play.ps1 starts once the gate has put this PowerShell in its job object (the file "go"), so every
# process of the run is in it from its start.
Set-Content -Path $starter -Encoding utf8 -Value @(
    "for (`$i = 0; `$i -lt 600 -and -not (Test-Path -LiteralPath $(& $q $go)); `$i++) { Start-Sleep -Milliseconds 50 }",
    "`$a = Import-Clixml -LiteralPath $(& $q (Join-Path $runDir 'play-args.xml'))",
    "& $(& $q $play) @a",
    'exit $LASTEXITCODE'
)
$ps = (Get-Process -Id $PID).Path
$started = Get-Date
$child = Start-Process -FilePath $ps -ArgumentList @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$starter`"") `
    -WorkingDirectory $repo -WindowStyle Hidden -PassThru `
    -RedirectStandardOutput (Join-Path $runDir 'stdout.txt') -RedirectStandardError (Join-Path $runDir 'stderr.txt')
$job = [GateNative]::Job($child.Id)
# Without a job object: the processes whose parent chain leads to the child, each started after its
# parent (a reused process id does not count), remembered by id and start.
$tree = @{ $child.Id = $child.StartTime }
Set-Content -Path $go -Value '' -Encoding ascii
Note ("started play.ps1 (process {0}) at {1}; its processes are followed {2}" -f $child.Id, $started.ToUniversalTime().ToString('o'),
    $(if ($job -ne [IntPtr]::Zero) { 'in a job object' } else { 'by their parent process ids (no job object)' }))

# The process ids of the run now: the child PowerShell and what it started, only those.
function Tree-Ids {
    if ($job -ne [IntPtr]::Zero) {
        $ids = [GateNative]::Members($job)
        if ($null -ne $ids) { return @($ids) }
    }
    $all = @(Get-CimInstance Win32_Process -Property ProcessId, ParentProcessId, CreationDate -ErrorAction SilentlyContinue)
    do {
        $grew = $false
        foreach ($p in $all) {
            $id = [int]$p.ProcessId; $parent = [int]$p.ParentProcessId
            if (-not $tree.ContainsKey($id) -and $tree.ContainsKey($parent) -and $p.CreationDate -ge $tree[$parent]) {
                $tree[$id] = $p.CreationDate; $grew = $true
            }
        }
    } while ($grew)
    @($all | Where-Object { $tree.ContainsKey([int]$_.ProcessId) -and $_.CreationDate -eq $tree[[int]$_.ProcessId] } | ForEach-Object { [int]$_.ProcessId })
}
# The run's processes other than the child PowerShell and its console host: victory.exe (and what it
# starts). Only these are ever closed or killed.
$seen = @{}
function Ours {
    $ids = @(Tree-Ids | Where-Object { $_ -ne $child.Id })
    $procs = @(if ($ids) { Get-Process -Id $ids -ErrorAction SilentlyContinue | Where-Object { $_.ProcessName -ne 'conhost' } })
    foreach ($p in $procs) {
        if (-not $seen.ContainsKey($p.Id)) { $seen[$p.Id] = $true; Note "the run's process $($p.ProcessName) $($p.Id)" }
    }
    $procs
}
# The run's log read as it grows (victory.exe writes it, VICTORY_LOG_FILE): the complete lines added
# since the last read. For the stall and no-device stops.
$logAt = 0L; $logRest = ''
function Read-NewLog {
    if (-not (Test-Path -LiteralPath $log)) { return @() }
    try {
        $stream = [IO.File]::Open($log, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]'ReadWrite, Delete')
    } catch { return @() }
    try {
        if ($stream.Length -lt $script:logAt) { $script:logAt = 0L; $script:logRest = '' }
        if ($stream.Length -eq $script:logAt) { return @() }
        [void]$stream.Seek($script:logAt, [IO.SeekOrigin]::Begin)
        $buffer = New-Object byte[] ([int][Math]::Min($stream.Length - $script:logAt, 64MB))
        $n = $stream.Read($buffer, 0, $buffer.Length)
        $script:logAt += $n
    } finally { $stream.Dispose() }
    $text = $script:logRest + [Text.Encoding]::UTF8.GetString($buffer, 0, $n)
    $cut = $text.LastIndexOf("`n")
    if ($cut -lt 0) { $script:logRest = $text; return @() }
    $script:logRest = $text.Substring($cut + 1)
    return @($text.Substring(0, $cut) -split "`r?`n")
}
# The layer's lines that end a run at once (unless -NoStallStop): victory-loader minidump.rs' hang line
# (no frame begun for VICTORY_HANG_DUMP seconds, 20 by default: the title stalled; the PC froze 13 s
# after one) and victory-gpu host.rs' "no host D3D12 device" (nothing will be drawn).
$stallLine = 'no frame begun for \d+ s \(still frame \d+\)'
$noDeviceLine = 'victory_gpu::host: no host D3D12 device'
$stopAt = $null; $lowSince = $null; $lowest = [long]::MaxValue; $lowestAt = 0.0; $shot = 0; $finished = $false
$closeTimeout = $CloseTimeout
try {
    while ($true) {
        # The commit left twice a second: the hard stop must come before the limit.
        Start-Sleep -Milliseconds 500
        $elapsed = ((Get-Date) - $started).TotalSeconds
        $procs = Ours
        if ($child.HasExited -and $procs.Count -eq 0) {
            if (-not $stopAt) { Note ("ended by itself at {0:F0} s, before the gate's stop" -f $elapsed) }
            break
        }
        $m = [GateNative]::Memory()
        if ($m) {
            if ($m[0] -lt $lowest) { $lowest = $m[0]; $lowestAt = $elapsed }
            if ($m[0] -lt $MemoryStopMB) { if (-not $lowSince) { $lowSince = Get-Date } } else { $lowSince = $null }
        }
        while ($shot -lt $shots.Count -and $shots[$shot] -le $elapsed -and -not $stopAt) {
            $file = Join-Path $runDir ('shot-{0:000}s.png' -f $shots[$shot])
            $window = [GateNative]::MainWindow(@($procs | ForEach-Object { $_.Id }))
            $how = try { [GateNative]::Capture($window, $file) } catch { "not taken: $($_.Exception.Message)" }
            Note ("screenshot at {0:F0} s: {1}: {2}" -f $elapsed, $(if ($how.StartsWith('not')) { '-' } else { $file }), $how)
            $shot++
        }
        $logStop = $null
        if (-not $NoStallStop -and -not $stopAt) {
            foreach ($l in (Read-NewLog)) {
                if ($l -match $stallLine) { $logStop = @('stall', $l.Substring($l.IndexOf('no frame begun'))); break }
                if ($l -match $noDeviceLine) { $logStop = @('no-device', $l.Substring($l.IndexOf('no host D3D12 device'))); break }
            }
        }
        $why = $null
        if (-not $stopAt -and $logStop -and $logStop[0] -eq 'stall') {
            # The title makes no frames; a polite close buys nothing, and the PC may not last.
            Note ("stall stop: the title stalled at {0:F0} s: {1}" -f $elapsed, $logStop[1])
            $why = 'stall stop'
            $closeTimeout = 0
        } elseif (-not $stopAt -and $logStop) {
            Note ("no-device stop: the layer made no host D3D12 device, so the run renders nothing, at {0:F0} s: {1}" -f $elapsed, $logStop[1])
            $why = 'no-device stop'
            $closeTimeout = [Math]::Min($CloseTimeout, 10)
        } elseif (-not $stopAt -and $m -and $m[0] -lt $MemoryHardStopMB) {
            Note ("memory stop (hard): commit left {0} MB, under {1} MB, at {2:F0} s" -f $m[0], $MemoryHardStopMB, $elapsed)
            $why = 'memory stop (hard)'
            $closeTimeout = [Math]::Min($CloseTimeout, 10)
        } elseif (-not $stopAt -and $lowSince -and ((Get-Date) - $lowSince).TotalSeconds -ge $MemoryStopSeconds) {
            Note ("memory stop: commit left under {0} MB for {1} s (now {2} MB, lowest {3} MB) at {4:F0} s" -f $MemoryStopMB, $MemoryStopSeconds, $m[0], $lowest, $elapsed)
            $why = 'memory stop'
        } elseif (-not $stopAt -and $elapsed -ge $Seconds) {
            $why = "$Seconds s"
        }
        if ($why) {
            # Gameplay is measured to here, before the close: the shutdown never counts.
            Note ("measurement ends at {0:F0} s: {1}" -f $elapsed, $why)
            $stopAt = Get-Date
            $window = [GateNative]::MainWindow(@($procs | ForEach-Object { $_.Id }))
            if ($window -ne [IntPtr]::Zero -and [GateNative]::Close($window)) {
                Note ("stop requested (WM_SYSCOMMAND SC_CLOSE to the main window 0x{0:X}) at {1:F0} s: {2}" -f $window.ToInt64(), $elapsed, $why)
            } else {
                Note ("stop requested (no window to close: killing) at {0:F0} s: {1}" -f $elapsed, $why)
                $stopAt = $stopAt.AddSeconds(-$closeTimeout)
            }
        }
        if ($stopAt -and ((Get-Date) - $stopAt).TotalSeconds -ge $closeTimeout -and $procs.Count -gt 0) {
            $procs | Stop-Process -Force -ErrorAction SilentlyContinue
            Note ("killed: {0} had not ended {1:F0} s after the close" -f (($procs | ForEach-Object { "$($_.ProcessName) $($_.Id)" }) -join ', '), ((Get-Date) - $stopAt).TotalSeconds)
            $stopAt = (Get-Date).AddDays(1)
        }
    }
    if (-not $child.WaitForExit(30000)) {
        # play.ps1 has not ended 30 s after victory.exe: its PowerShell is ours too.
        Stop-Process -Id $child.Id -Force -ErrorAction SilentlyContinue
        Note "killed: the gate's PowerShell (process $($child.Id)) had not ended 30 s after the run"
    }
    $finished = $true
} finally {
    if (-not $finished) {
        # The gate itself was stopped (Ctrl+C): close the title rather than leave it running.
        $window = [GateNative]::MainWindow(@(Ours | ForEach-Object { $_.Id }))
        if ($window -ne [IntPtr]::Zero) { [void][GateNative]::Close($window) }
        Note 'the gate was interrupted; the window was asked to close'
    }
    if ($lowest -ne [long]::MaxValue) {
        $lowStamp = $started.AddSeconds($lowestAt).ToUniversalTime().ToString("yyyy-MM-dd'T'HH:mm:ss.fff'Z'")
        Note ("commit left lowest {0} MB at {1} s into the run ({2}; the system's, read twice a second)" -f $lowest, $lowestAt.ToString('0.0', [Globalization.CultureInfo]::InvariantCulture), $lowStamp)
    }
}

# --- What the run left: settings, stdout, stderr, crash records, all into the log --------------------
$settingsFile = Join-Path $runDir 'settings.txt'
if (Test-Path $settingsFile) { Get-Content $settingsFile | Where-Object { $_ } | ForEach-Object { Note "setting $_" } }
$stdout = Join-Path $runDir 'stdout.txt'
if (Test-Path $stdout) { Get-Content $stdout -TotalCount 200 | Where-Object { $_.Trim() } | ForEach-Object { Note "stdout: $_" } }
$stderr = Join-Path $runDir 'stderr.txt'
if (Test-Path $stderr) {
    # Not the log's lines (stderr has them all, coloured): panics, crash reports, refused settings.
    $logLine = '^\d{4}-\d\d-\d\dT\S+Z\s+(TRACE|DEBUG|INFO|WARN|ERROR)\s'
    $n = 0
    foreach ($l in [IO.File]::ReadLines($stderr)) {
        $plain = ($l -replace "\x1b\[[0-9;]*[A-Za-z]", '').TrimEnd()
        if ($plain -and $plain -notmatch $logLine) { Note "stderr: $plain"; $n++; if ($n -ge 200) { Note 'stderr: (more in stderr.txt)'; break } }
    }
}
Get-ChildItem -Path $dataDir -Filter crashes.log -Recurse -Depth 1 -ErrorAction SilentlyContinue | ForEach-Object {
    $before = if ($crashLogs.ContainsKey($_.FullName)) { $crashLogs[$_.FullName] } else { 0 }
    if ($_.Length -gt $before) {
        $stream = [IO.File]::Open($_.FullName, 'Open', 'Read', 'ReadWrite')
        try {
            [void]$stream.Seek($before, 'Begin')
            $new = (New-Object IO.StreamReader($stream)).ReadToEnd()
        } finally { $stream.Dispose() }
        Set-Content -Path (Join-Path $runDir 'crashes.txt') -Value $new -Encoding utf8
        $new -split "`r?`n" | Where-Object { $_.Trim() } | Select-Object -First 200 | ForEach-Object { Note "crashes.log: $_" }
    }
}
Add-Content -Path $log -Value $events -Encoding utf8

# --- The verdict -------------------------------------------------------------------------------------
$r = Find-Reporter
if (-not $r) { Write-Host "No victory.exe here knows gate-report: build one (README.md), then: victory $($reportArgs -join ' ')"; exit 1 }
# (Into report.txt as UTF-8: Windows PowerShell's Tee-Object wrote UTF-16.)
$reportText = @(& $r @reportArgs)
$verdict = $LASTEXITCODE
$reportText | ForEach-Object { Write-Host $_ }
[IO.File]::WriteAllLines((Join-Path $runDir 'report.txt'), [string[]]$reportText, (New-Object Text.UTF8Encoding $false))
Write-Host "Run folder: $runDir"
exit $verdict
