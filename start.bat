@echo off
cd /d "%~dp0"

rem Launch the packaged desktop build (Tauri + WebView2).
if exist "dist\Loupe.exe" (
  start "" "dist\Loupe.exe"
  exit /b 0
)
if exist "Loupe.exe" (
  start "" "Loupe.exe"
  exit /b 0
)

echo [Loupe] desktop build not found.
echo [Loupe] Run "npm run dist" to build it, then try again.
pause
exit /b 1
