@echo off
setlocal
chcp 65001 >nul
if not exist "%~dp0MacDock.exe" (
    echo 未找到 MacDock.exe（%~dp0MacDock.exe），无法执行自动恢复。
    timeout /t 5 >nul
    exit /b 1
)
start "" /wait "%~dp0MacDock.exe" --restore
set "restoreCode=%errorlevel%"
if not "%restoreCode%"=="0" (
    echo 恢复未完成，错误码 %restoreCode%。请检查管理员授权后重试。
    timeout /t 5 >nul
    exit /b %restoreCode%
)
echo Windows 11 原生任务栏已恢复。
timeout /t 2 >nul
exit /b 0
