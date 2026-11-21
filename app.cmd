@echo off
rem ---------------------------------------------------------------------------
rem  bt-debug-visualizer - one-click launcher
rem  No arguments : start if stopped, stop if running (toggle)
rem  Arguments    : start | stop | restart | status | open | logs
rem  Examples     : app.cmd start -Com COM5
rem                 app.cmd start -Ble 48:87:2D:C0:BE:E0
rem                 app.cmd start -NoBuild -NoBrowser -Port 8791
rem  All real work happens in app.ps1 next to this file.
rem ---------------------------------------------------------------------------
setlocal
chcp 65001 >nul 2>&1

set "SCRIPT=%~dp0app.ps1"
if not exist "%SCRIPT%" (
    echo [X] app.ps1 not found next to app.cmd
    pause
    exit /b 1
)

rem Keep the window open only when double-clicked (no args, launched by explorer).
set "DOUBLECLICK="
if "%~1"=="" (
    echo "%cmdcmdline%" | find /i "%~nx0" >nul 2>&1 && set "DOUBLECLICK=1"
)

powershell -NoProfile -ExecutionPolicy Bypass -File "%SCRIPT%" %*
set "CODE=%ERRORLEVEL%"

if defined DOUBLECLICK pause
exit /b %CODE%
