@ECHO OFF
REM Builds deej as a tray application without a console window, plus the watchdog.
REM Output: rust\dist\deej-release.exe, deej-watchdog.exe and deej.pdb (names in crash backtraces)
SETLOCAL
ECHO Building deej (Rust, release)...

REM relative to the script, so it runs from anywhere
SET "RUST_ROOT=%~dp0..\.."
REM cargo looks for .cargo\config.toml from the current directory up
CD /D "%RUST_ROOT%"
SET "RUST_ROOT=%CD%"
SET "DEEJ_BUILD_TYPE=release"

cargo build --release --locked --bins --target-dir target
IF ERRORLEVEL 1 GOTO BUILDERROR
IF NOT EXIST "%RUST_ROOT%\dist" MKDIR "%RUST_ROOT%\dist"
COPY /Y "%RUST_ROOT%\target\release\deej.exe" "%RUST_ROOT%\dist\deej-release.exe" >NUL
IF ERRORLEVEL 1 GOTO BUILDERROR
COPY /Y "%RUST_ROOT%\target\release\deej.pdb" "%RUST_ROOT%\dist\deej.pdb" >NUL
IF ERRORLEVEL 1 GOTO BUILDERROR
COPY /Y "%RUST_ROOT%\target\release\deej-watchdog.exe" "%RUST_ROOT%\dist\deej-watchdog.exe" >NUL
IF ERRORLEVEL 1 GOTO BUILDERROR
ECHO Done.
EXIT /B 0

:BUILDERROR
ECHO Failed to build deej in release mode! See above output for details.
EXIT /B 1
