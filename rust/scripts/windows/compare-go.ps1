# Compares the release builds of the Go and the Rust version: startup, CPU time, memory and reaction time.
# Needs a virtual COM port pair and changes volumes: meant for the throwaway machines of the "devices" CI job.
param(
    [Parameter(Mandatory)] [string]$Go,
    [Parameter(Mandatory)] [string]$Rust,
    [Parameter(Mandatory)] [string]$DeejPort,  # deej opens this one
    [Parameter(Mandatory)] [string]$BoardPort, # and we play the board on this one
    [int]$Rounds = 3
)
$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.IO.Ports;
using System.Runtime.InteropServices;
using System.Threading;

[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")]
class MMDeviceEnumerator { }

[ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceEnumerator {
    void EnumAudioEndpoints();
    void GetDefaultAudioEndpoint(int flow, int role, out IMMDevice device);
}

[ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDevice {
    void Activate(ref Guid iid, int context, IntPtr parameters, [MarshalAs(UnmanagedType.IUnknown)] out object result);
}

[ComImport, Guid("5CDF2C82-841E-4546-9722-0CF74078229A"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioEndpointVolume {
    void RegisterControlChangeNotify();
    void UnregisterControlChangeNotify();
    void GetChannelCount();
    void SetMasterVolumeLevel();
    void SetMasterVolumeLevelScalar(float level, ref Guid context);
    void GetMasterVolumeLevel();
    void GetMasterVolumeLevelScalar(out float level);
}

public static class Bench {
    [DllImport("kernel32.dll", SetLastError = true)]
    static extern bool QueryProcessCycleTime(IntPtr process, out ulong cycles);

    // CPU time from the cycle counter. The usual process times only count whole 15.6 ms ticks.
    public static ulong Cycles(Process process) {
        ulong cycles;
        if (!QueryProcessCycleTime(process.Handle, out cycles)) throw new System.ComponentModel.Win32Exception();
        return cycles;
    }

    // How many cycles one busy core counts per millisecond.
    public static double CyclesPerMs() {
        Process self = Process.GetCurrentProcess();
        ulong before = Cycles(self);
        Stopwatch watch = Stopwatch.StartNew();
        while (watch.ElapsedMilliseconds < 1000) { }
        return (Cycles(self) - before) / watch.Elapsed.TotalMilliseconds;
    }

    // Four sliders, 50 frames a second, about what fits through 9600 baud.
    public static int Play(SerialPort board, double seconds, bool moving) {
        Stopwatch watch = Stopwatch.StartNew();
        int frame = 0;
        while (watch.Elapsed.TotalSeconds < seconds) {
            int value = moving ? (frame * 40) % 1024 : 512;
            Send(board, value);
            frame++;
            int wait = (int)(frame * 20 - watch.ElapsedMilliseconds);
            if (wait > 0) Thread.Sleep(wait);
        }
        return frame;
    }

    public static void Send(SerialPort board, int value) {
        board.Write(value + "|" + value + "|" + value + "|" + value + "\r\n");
    }

    // Milliseconds from writing a frame until Windows reports the new master volume.
    public static double[] Reaction(SerialPort board, int samples) {
        IMMDevice device;
        ((IMMDeviceEnumerator)new MMDeviceEnumerator()).GetDefaultAudioEndpoint(0, 0, out device);
        Guid iid = typeof(IAudioEndpointVolume).GUID;
        object activated;
        device.Activate(ref iid, 23, IntPtr.Zero, out activated);
        IAudioEndpointVolume volume = (IAudioEndpointVolume)activated;
        Random random = new Random(1);
        List<double> times = new List<double>();
        for (int i = 0; i < samples; i++) {
            float target = i % 2 == 0 ? 0.2f : 0.8f;
            // Off the beat of deej's 16 ms polling.
            Thread.Sleep(random.Next(40, 75));
            Stopwatch watch = Stopwatch.StartNew();
            Send(board, (int)(target * 1023));
            float level;
            do {
                Thread.SpinWait(200);
                volume.GetMasterVolumeLevelScalar(out level);
                if (watch.ElapsedMilliseconds > 2000) throw new Exception("the volume stays at " + level);
            } while (Math.Abs(level - target) > 0.03f);
            times.Add(watch.Elapsed.TotalMilliseconds);
        }
        return times.ToArray();
    }
}
'@ -ReferencedAssemblies System.dll

function Median([double[]]$values) {
    $sorted = @($values | Sort-Object)
    ($sorted[[math]::Floor(($sorted.Count - 1) / 2)] + $sorted[[math]::Floor($sorted.Count / 2)]) / 2
}

function Read-Log([string]$path) {
    if (-not (Test-Path $path)) { return '' }
    $stream = [IO.File]::Open($path, 'Open', 'Read', 'ReadWrite')
    try { [IO.StreamReader]::new($stream).ReadToEnd() } finally { $stream.Dispose() }
}

# Starts deej in a fresh folder and waits until it has its sessions and the port.
function Start-Deej([string]$exe, [bool]$tray) {
    $dir = Join-Path $env:TEMP 'deej-compare'
    Remove-Item $dir -Recurse -Force -ErrorAction SilentlyContinue
    New-Item -ItemType Directory "$dir\logs" | Out-Null
    "slider_mapping:`n  0: master`n  1: powershell.exe`n  2: mic`n  3: deej.unmapped`ncom_port: $DeejPort`nbaud_rate: 9600" |
        Set-Content "$dir\config.yaml" -Encoding ascii
    $info = [Diagnostics.ProcessStartInfo]::new($exe)
    $info.WorkingDirectory = $dir
    $info.UseShellExecute = $false
    if (-not $tray) { $info.EnvironmentVariables['DEEJ_NO_TRAY_ICON'] = '1' }
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $process = [Diagnostics.Process]::Start($info)
    while ((Read-Log "$dir\logs\deej-latest-run.log") -notmatch 'Connected\s') {
        if ($process.HasExited -or $watch.ElapsedMilliseconds -gt 20000) {
            Read-Log "$dir\logs\deej-latest-run.log" | Write-Host
            if (-not $process.HasExited) { $process.Kill(); $process.WaitForExit() }
            return $null
        }
        Start-Sleep -Milliseconds 1
    }
    @{ Process = $process; Ms = $watch.Elapsed.TotalMilliseconds }
}

function Stop-Deej($deej) {
    $deej.Process.Kill()
    $deej.Process.WaitForExit()
    Start-Sleep -Milliseconds 500
}

# CPU milliseconds per second while $action runs.
function Measure-Cpu($process, [scriptblock]$action) {
    $before = [Bench]::Cycles($process)
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $null = & $action
    ([Bench]::Cycles($process) - $before) / $cyclesPerMs / $watch.Elapsed.TotalSeconds
}

# An application with an audio session, for the second slider.
$player = Start-Process powershell -PassThru -WindowStyle Hidden -ArgumentList '-NoProfile', '-Command',
    "`$p = [Media.SoundPlayer]::new((Get-ChildItem C:\Windows\Media\*.wav)[0].FullName); `$p.PlayLooping(); Start-Sleep 1200"
$board = [IO.Ports.SerialPort]::new($BoardPort, 9600)
$board.WriteTimeout = 2000
$results = @{ Go = @(); Rust = @() }
$withTray = @{}
$exes = @{ Go = (Resolve-Path $Go).Path; Rust = (Resolve-Path $Rust).Path }
try {
    $board.Open()
    Start-Sleep 3
    $cyclesPerMs = [Bench]::CyclesPerMs()
    # One unmeasured start each, so both programs are in the disk cache and scanned by Defender.
    foreach ($name in 'Go', 'Rust') { Stop-Deej (Start-Deej $exes[$name] $false) }

    for ($round = 0; $round -lt $Rounds; $round++) {
        # Swap the order every round.
        foreach ($name in $(if ($round % 2) { 'Rust', 'Go' } else { 'Go', 'Rust' })) {
            $startup = 1..5 | ForEach-Object {
                $deej = Start-Deej $exes[$name] $false
                $deej.Ms
                Stop-Deej $deej
            }
            $deej = Start-Deej $exes[$name] $false
            $process = $deej.Process
            [Bench]::Send($board, 512)
            Start-Sleep 2
            $result = [ordered]@{ Startup = Median $startup }
            $result.Silent = Measure-Cpu $process { Start-Sleep 10 }
            $result.Steady = Measure-Cpu $process { [Bench]::Play($board, 12, $false) }
            $result.Moving = Measure-Cpu $process { [Bench]::Play($board, 12, $true) }
            $times = [Bench]::Reaction($board, 100)
            $result.Reaction = Median $times
            $result.ReactionP95 = @($times | Sort-Object)[94]
            $process.Refresh()
            $result.PrivateMB = $process.PrivateMemorySize64 / 1MB
            $result.WorkingSetMB = $process.WorkingSet64 / 1MB
            $result.Threads = $process.Threads.Count
            $result.Handles = $process.HandleCount
            Write-Host "$name $($result | ConvertTo-Json -Compress)"
            $results[$name] += [pscustomobject]$result
            Stop-Deej $deej
        }
    }

    # The tray icon needs a desktop, which these machines may not have.
    foreach ($name in 'Go', 'Rust') {
        $deej = Start-Deej $exes[$name] $true
        if (-not $deej) { Write-Host "$name doesn't start with a tray icon here"; continue }
        Start-Sleep 5
        $deej.Process.Refresh()
        $withTray[$name] = '{0:n1} / {1:n1}' -f ($deej.Process.PrivateMemorySize64 / 1MB), ($deej.Process.WorkingSet64 / 1MB)
        Stop-Deej $deej
    }
} finally {
    $board.Dispose()
    $player.Kill()
}

$rows = [ordered]@{
    Startup      = 'Start until connected (ms)'
    Silent       = 'CPU, board silent (ms per s)'
    Steady       = 'CPU, sliders at rest (ms per s)'
    Moving       = 'CPU, all sliders moving (ms per s)'
    Reaction     = 'Slider to volume, median (ms)'
    ReactionP95  = 'Slider to volume, 95% within (ms)'
    PrivateMB    = 'Private memory (MB)'
    WorkingSetMB = 'Working set (MB)'
    Threads      = 'Threads'
    Handles      = 'Handles'
}
$table = @("Median of $Rounds rounds (lowest to highest)", '', '| | Go | Rust |', '|---|---|---|')
$table += '| Program size (MB) | {0:n1} | {1:n1} |' -f ((Get-Item $exes.Go).Length / 1MB), ((Get-Item $exes.Rust).Length / 1MB)
foreach ($row in $rows.Keys) {
    $cells = foreach ($name in 'Go', 'Rust') {
        $values = [double[]]$results[$name].$row
        $range = $values | Measure-Object -Minimum -Maximum
        '{0:n2} ({1:n2} to {2:n2})' -f (Median $values), $range.Minimum, $range.Maximum
    }
    $table += "| $($rows[$row]) | $($cells -join ' | ') |"
}
$table += "| Private / working set with tray icon (MB) | $($withTray.Go) | $($withTray.Rust) |"
$table | Write-Host
if ($env:GITHUB_STEP_SUMMARY) { $table | Add-Content $env:GITHUB_STEP_SUMMARY -Encoding utf8 }
