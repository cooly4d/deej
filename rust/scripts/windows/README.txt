deej for Windows, Rust version

deej.exe             the mixer client (tray icon, no console window)
deej-debug.exe       the same with a console window and debug logs
deej-watchdog.exe    optional, restarts deej if it disappears
start-deej.ps1       launcher used by the watchdog and by shortcuts
deej.pdb             puts function names into logs\deej-crash.log
config.example.yaml  an example, your own config.yaml is not touched

Install over an existing deej
1. Right-click the downloaded zip, Properties, tick Unblock, OK.
   Otherwise Windows may hold back the programs with a warning you can't see.
2. Quit deej from its tray icon. If you use the watchdog, end
   deej-watchdog.exe in Task Manager.
3. In the deej folder, make a folder named go-backup and copy deej.exe,
   deej-watchdog.exe and start-deej.ps1 into it.
4. Extract the zip into the deej folder and replace the files.
5. Start deej the way you usually do, then deej-watchdog.exe if you use it.

Find a problem with deej-debug.exe
Do step 2 first. A running watchdog would start deej.exe next to it, and only
one of them can use the serial port.

New install
Copy config.example.yaml to config.yaml, edit it and start deej.exe.

Go back to the Go version
Repeat step 2, copy the files from go-backup back into the deej folder and
start deej again. Both versions use the same config.yaml and log files.
