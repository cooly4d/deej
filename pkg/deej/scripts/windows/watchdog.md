# Optional Windows watchdog

Build the Go release with Go 1.23 or newer. Build the watcher separately with
MinGW from this directory.

```powershell
gcc -Os -s -municode -mwindows watchdog.c -o deej-watchdog.exe
```

The [Rust version](../../../../rust/README.md) includes a port of this watchdog that needs no MinGW and works with the same launcher.

Keep the watcher and start-deej.ps1 beside deej.exe and config.yaml. Run
deej-watchdog.exe at interactive logon with no execution time limit and a
single instance. It waits on the installed process handle, logs its exit code
in logs/watchdog.log and runs the launcher in Ensure mode if deej disappears.
It limits launch attempts to one per 30 seconds.

Tray Quit creates .deej-paused beside the watcher. Automatic launches through
Ensure and Wake respect it across unlock, sleep and sign-in. Run start-deej.ps1
in Restart mode or open deej.exe directly to resume. The watcher can take up
to 30 seconds to notice a manual relaunch. Ending the process in Task Manager
counts as an unexpected exit.

Release builds append unhandled Go panic stacks to logs/deej-crash.log. Once
the log reaches 1 MiB, the next launch keeps it as deej-crash.log.previous.
External termination can leave only a watchdog exit code.
