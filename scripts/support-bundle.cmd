@echo off
setlocal DisableDelayedExpansion
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0support-bundle.ps1" %*
set "result=%errorlevel%"
pause
endlocal & exit /b %result%
