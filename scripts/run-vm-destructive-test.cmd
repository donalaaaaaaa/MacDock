@echo off
setlocal
title MacDock Win11 Destructive Test Suite
echo Starting MacDock Destructive Test Suite inside Windows Sandbox...
powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%~dp0vm-destructive-test.ps1"
set "ec=%errorlevel%"
echo.
echo Finished with exit code %ec%.
echo Report written to C:\Users\WDAGUtilityAccount\Desktop\MacDock-Results\destructive-test-report.md
pause
exit /b %ec%
