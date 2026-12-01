@echo off
setlocal DisableDelayedExpansion
cd /d "%~dp0"
set "victory=%~dp0victory.exe"
if not exist "%victory%" set "victory=%~dp0target\release\victory.exe"
if not exist "%victory%" (
  echo No victory.exe here. Take a release, or build it: cargo build --release --locked -p victory
  pause
  exit /b 1
)
set "folder="
if exist game-folder.txt set /p folder=<game-folder.txt
:ask
if defined folder if exist "%folder%\game_scarlett_master.exe" goto play
if defined folder echo No game_scarlett_master.exe in: %folder%
set "folder="
set /p folder=Folder that contains game_scarlett_master.exe (paste the path): 
if not defined folder exit /b 1
set folder=%folder:"=%
goto ask
:play
>game-folder.txt echo(%folder%
"%victory%" play "%folder%\game_scarlett_master.exe" --series-s --dlss performance %*
echo.
pause
