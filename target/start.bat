@echo off
setlocal EnableExtensions DisableDelayedExpansion
pushd "%~dp0.." || exit /b 1
if not defined WSM_RUNTIME_DIR set "WSM_RUNTIME_DIR=%CD%\runtime-out"
if not defined WSM_DATA_DIR set "WSM_DATA_DIR=%LOCALAPPDATA%\WSM\DesktopData"
if not defined WSM_REIMS_DLL set "WSM_REIMS_DLL=%CD%\target\wsm-vgpu\release\wsm_reims.dll"
if not defined WSM_GRAPHICS_SERVICES set "WSM_GRAPHICS_SERVICES=tiered"
set "WSM_CAPTURE_FRAMES_DIR="
set "WSM_SESSION="
set "WSM_SESSION_JOB="

if not exist "%WSM_RUNTIME_DIR%\manifest.json" (
    echo Missing prepared firmware in "%WSM_RUNTIME_DIR%".
    goto failed
)
if not exist "%WSM_REIMS_DLL%" (
    echo Missing "%WSM_REIMS_DLL%". Run scripts\build-vgpu.ps1 first.
    goto failed
)

echo Building WSM from local sources...
cargo build --locked --release --bin wsm --target-dir target
if errorlevel 1 goto failed

echo Starting WSM. Keep this console open until you close the macOS window.
echo First boot uses Apple Setup Assistant.
echo Data directory: "%WSM_DATA_DIR%"
echo Startup log: "%~dp0wsm.log"
"target\release\wsm.exe" run --runtime "%WSM_RUNTIME_DIR%" --desktop 2>"%~dp0wsm.log"
if errorlevel 1 goto failed
popd
exit /b 0

:failed
echo WSM could not start. Check the messages above and target\wsm.log.
pause
popd
exit /b 1
