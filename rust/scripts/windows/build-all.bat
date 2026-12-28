@ECHO OFF
ECHO Building deej (Rust, all)...

CALL "%~dp0build-dev.bat"
IF ERRORLEVEL 1 EXIT /B 1
CALL "%~dp0build-release.bat"
IF ERRORLEVEL 1 EXIT /B 1
