# Clean single-instance launcher for deej
# Modes:
#   Restart (default) - Always stops any existing deej.exe and starts fresh (Start Menu shortcut)
#   Wake              - Starts/restarts deej.exe, skipping if it already started < 15s ago (Boot / Wake triggers)
#   Ensure            - Starts deej.exe ONLY if it is not currently running (Workstation Unlock safety net)

param(
    [ValidateSet('Restart', 'Wake', 'Ensure')]
    [string]$Mode = 'Restart'
)

$deejDir    = $PSScriptRoot
$deejExe    = Join-Path $deejDir 'deej.exe'
$configPath = Join-Path $deejDir 'config.yaml'
$logPath    = Join-Path $deejDir 'logs\deej-latest-run.log'
$prevLog    = Join-Path $deejDir 'logs\deej-prev-run.log'

if (-not (Test-Path $deejExe)) {
    exit 1
}

# Fast-path for Ensure mode before even acquiring mutex
if ($Mode -eq 'Ensure') {
    if (Get-Process -Name 'deej' -ErrorAction SilentlyContinue) {
        exit 0
    }
}

# Prevent overlapping launcher invocations
$createdNew = $false
$mutex = [System.Threading.Mutex]::new($true, 'Local\DeejLauncherMutex', [ref]$createdNew)
if (-not $createdNew) {
    $mutex.Dispose()
    exit 0
}

try {
    # A tray Quit lasts until an explicit Start Menu launch.
    $paused = Join-Path $deejDir '.deej-paused'
    if (Test-Path -LiteralPath $paused) {
        if ($Mode -ne 'Restart') { exit 0 }
        Remove-Item -LiteralPath $paused -ErrorAction Stop
    }
    $existing = @(Get-Process -Name 'deej' -ErrorAction SilentlyContinue)

    if ($Mode -eq 'Ensure' -and $existing.Count -gt 0) {
        exit 0
    }

    # Deduplicate overlapping Logon + Wake events (e.g. Fast Startup emits both Winlogon + Power-Troubleshooter)
    if ($Mode -eq 'Wake' -and $existing.Count -gt 0) {
        $newestStart = ($existing | Sort-Object StartTime -Descending | Select-Object -First 1).StartTime
        if (((Get-Date) - $newestStart).TotalSeconds -lt 15) {
            exit 0
        }
    }

    # 1. Read configured COM port from config.yaml (fallback to auto)
    $comPort = 'auto'
    if (Test-Path $configPath) {
        $match = Select-String -Path $configPath -Pattern '^\s*com_port\s*:\s*["'']?([A-Za-z0-9]+)' | Select-Object -First 1
        if ($match) {
            $comPort = $match.Matches[0].Groups[1].Value.Trim()
        }
    }

    # 2. Stop any existing deej.exe instance and let the CH340 driver release the COM handle
    if ($existing.Count -gt 0) {
        $existing | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Milliseconds 1500
    }

    # 3. Rotate log file if it exceeds 5 MB
    if ((Test-Path $logPath) -and ((Get-Item $logPath).Length -gt 5MB)) {
        Move-Item -Path $logPath -Destination $prevLog -Force -ErrorAction SilentlyContinue
    }

    # 4. Wait up to 20 seconds for the configured COM port (or any COM port if auto) to appear
    $deadline = (Get-Date).AddSeconds(20)
    while ((Get-Date) -lt $deadline) {
        $ports = @([System.IO.Ports.SerialPort]::GetPortNames())
        if ($comPort -ieq 'auto') {
            if ($ports.Count -gt 0) {
                break
            }
        } elseif ($ports -contains $comPort) {
            break
        }
        Start-Sleep -Milliseconds 500
    }

    if ($Mode -ne 'Restart' -and (Test-Path -LiteralPath $paused)) { exit 0 }

    # 5. Launch deej from its own directory so it finds config.yaml and logs\
    # Preserve the most recent nonempty stderr from a Go panic or native fault.
    $stderr = Join-Path $deejDir 'logs\deej-stderr.log'
    if ((Test-Path $stderr) -and (Get-Item $stderr).Length -gt 0) {
        Move-Item -LiteralPath $stderr -Destination "$stderr.previous" -Force -ErrorAction Stop
    }
    Start-Process -FilePath $deejExe -WorkingDirectory $deejDir -RedirectStandardError $stderr
}
finally {
    try { $mutex.ReleaseMutex() | Out-Null } catch {}
    $mutex.Dispose()
}
