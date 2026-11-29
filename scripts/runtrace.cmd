@echo off
rem Runs any runtrace command against this install folder. Kept under its old name so existing habits keep working.
setlocal
set "program=%~dp0bin\runtrace.exe"
if /i "%~1"=="start" if exist "%~dp0bin\runtrace.update.json" if exist "%~dp0bin\runtrace.previous.exe" set "program=%~dp0bin\runtrace.previous.exe"
"%program%" --config "%~dp0config\default.toml" %*
