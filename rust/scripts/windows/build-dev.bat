@ECHO OFF
REM Builds deej with a console window and debug logs. Output: rust\dist\deej-dev.exe
SETLOCAL
ECHO Building deej (Rust, development)...

REM relative to the script, so it runs from anywhere
SET "RUST_ROOT=%~dp0..\.."
SET "DEEJ_BUILD_TYPE=dev"

cargo build --release --locked --bin deej --manifest-path "%RUST_ROOT%\Cargo.toml" --target-dir "%RUST_ROOT%\target"
IF ERRORLEVEL 1 GOTO BUILDERROR
IF NOT EXIST "%RUST_ROOT%\dist" MKDIR "%RUST_ROOT%\dist"
COPY /Y "%RUST_ROOT%\target\release\deej.exe" "%RUST_ROOT%\dist\deej-dev.exe" >NUL
IF ERRORLEVEL 1 GOTO BUILDERROR
ECHO Done.
EXIT /B 0

:BUILDERROR
ECHO Failed to build deej in development mode! See above output for details.
EXIT /B 1
