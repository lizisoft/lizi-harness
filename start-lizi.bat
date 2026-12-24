@echo off
setlocal
set "STUDIO=%~dp0dist\lizi-studio.exe"
if not exist "%STUDIO%" (
  echo [Lizi] Missing dist\lizi-studio.exe. Run scripts\build-release.ps1 first.
  exit /b 1
)
start "" "%STUDIO%" %*
exit /b %ERRORLEVEL%
