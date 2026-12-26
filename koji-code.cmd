@echo off
setlocal DisableDelayedExpansion
if not exist "%~dp0target\release\koji-code.exe" (
    echo Build Koji with cargo build --release --locked from the repository root first. 1>&2
    exit /b 1
)
"%~dp0target\release\koji-code.exe" %*
exit /b %errorlevel%
