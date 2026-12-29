# Builds Rosorah Studio Test for Windows: the OBS-style output engine to try beside Rosorah Studio.
# Run in x64 Developer PowerShell with GStreamer (install-gstreamer.ps1) installed and FFMPEG_DIR set
# to FFmpeg's shared build (headers, .lib files and DLLs), as the "Windows test build" workflow does.
# Makes dist/Rosorah-Studio-Test-<version>-windows.zip holding a `test` folder that goes inside the
# Rosorah Studio install folder (%LOCALAPPDATA%\Programs\Rosorah Studio), whose browser runtime,
# fonts and plugins it uses.
param([string]$Output = 'dist/windows-test')
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
Push-Location $root
try {
    if (-not $env:GSTREAMER_1_0_ROOT_MSVC_X86_64) { throw 'Install GStreamer first (install-gstreamer.ps1).' }
    if (-not $env:FFMPEG_DIR -or -not (Test-Path "$env:FFMPEG_DIR\lib\avcodec.lib")) { throw 'Set FFMPEG_DIR to an FFmpeg shared build with include, lib and bin.' }
    $gst = $env:GSTREAMER_1_0_ROOT_MSVC_X86_64
    $env:PATH = "$gst\bin;$env:FFMPEG_DIR\bin;$env:PATH"
    $env:PKG_CONFIG_PATH = "$gst\lib\pkgconfig"
    cargo build --locked --release --target x86_64-pc-windows-msvc -p rosorah-studio --features test-build
    if ($LASTEXITCODE) { throw 'Test build failed' }
    # The OBS-style engine's queue and frame dropping, checked on Windows too.
    cargo test --locked --release --target x86_64-pc-windows-msvc -p rosorah-studio --features test-build -- streaming::direct
    if ($LASTEXITCODE) { throw 'OBS-style engine tests failed' }
    if (Test-Path $Output) { Remove-Item -Recurse -Force $Output }
    $test = Join-Path $Output 'test'
    New-Item -ItemType Directory -Path $test | Out-Null
    Copy-Item 'target/x86_64-pc-windows-msvc/release/rosorah-studio.exe' $test
    # FFmpeg's libraries for the OBS-style engine, and its program for the classic engine and encoder checks.
    Copy-Item "$env:FFMPEG_DIR\bin\*" $test
    $rc = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\rc.exe" | Sort-Object FullName | Select-Object -Last 1
    $res = Join-Path $root 'target/rosorah.res'
    & $rc.FullName /nologo /fo $res (Join-Path $PSScriptRoot 'rosorah.rc')
    if ($LASTEXITCODE) { throw 'Icon resource compilation failed' }
    rustc --edition 2024 --target x86_64-pc-windows-msvc -C opt-level=s -C strip=symbols -C "link-arg=$res" (Join-Path $PSScriptRoot 'launcher.rs') -o (Join-Path $test 'Rosorah Studio Test.exe')
    if ($LASTEXITCODE) { throw 'Launcher compilation failed' }
    Remove-Item (Join-Path $test '*.pdb') -ErrorAction SilentlyContinue
    @'
Rosorah Studio Test
===================

The OBS-style output engine, to try beside Rosorah Studio. It never changes Rosorah Studio
or its settings: it has its own settings (copied from Rosorah Studio the first time it starts)
and never updates itself.

1. Put this "test" folder inside the Rosorah Studio folder:
   %LOCALAPPDATA%\Programs\Rosorah Studio\test
2. Start "Rosorah Studio Test.exe" in it.
3. Settings > Video & recording > Output engine: Classic or OBS-style (test).
4. Help > Performance details shows the processor time of Rosorah and its FFmpeg programs,
   and, while live, logs each second to %APPDATA%\rosorah-studio-test\logs\engine-*.csv.

To remove it, delete the test folder and %APPDATA%\rosorah-studio-test.
'@ | Set-Content -Encoding utf8 (Join-Path $test 'READ-ME-FIRST.txt')
    $version = (Select-String -Path 'Cargo.toml' -Pattern '^version = "(.*)"' | Select-Object -First 1).Matches[0].Groups[1].Value
    $zip = "dist/Rosorah-Studio-Test-$version-windows.zip"
    Remove-Item $zip -ErrorAction SilentlyContinue
    Compress-Archive -Path $test -DestinationPath $zip
    Get-Item $zip
} finally { Pop-Location }
