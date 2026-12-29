# FFmpeg's shared build (headers, .lib files and DLLs) for building Rosorah: its OBS-style output
# engine links FFmpeg's libraries, and the app folder carries their DLLs. Verified by checksum.
# Sets FFMPEG_DIR (and LIBCLANG_PATH, for the bindings) here and, in GitHub Actions, for later steps.
param([string]$Into = (Join-Path ([IO.Path]::GetTempPath()) 'rosorah-ffmpeg'))
$ErrorActionPreference = 'Stop'
$name = 'ffmpeg-9.0.2-full_build-shared'
$dir = Join-Path $Into $name
if (-not (Test-Path "$dir\lib\avcodec.lib")) {
    New-Item -ItemType Directory -Force $Into | Out-Null
    $archive = Join-Path $Into "$name.7z"
    & curl.exe -sSfL --retry 5 -o $archive "https://www.gyan.dev/ffmpeg/builds/packages/$name.7z"
    if ($LASTEXITCODE) { throw 'FFmpeg download failed' }
    if ((Get-FileHash $archive -Algorithm SHA256).Hash -ne '4D2060A8B34A940AA47D785142055BB92A63053781E55F2ACE4546EDD519A8F5') { throw 'FFmpeg download does not match its checksum' }
    & 7z x -y "-o$Into" $archive | Out-Null
    if ($LASTEXITCODE -or -not (Test-Path "$dir\lib\avcodec.lib")) { throw 'FFmpeg archive layout did not match' }
    Remove-Item $archive
}
$env:FFMPEG_DIR = $dir
if (-not $env:LIBCLANG_PATH -and (Test-Path 'C:\Program Files\LLVM\bin\libclang.dll')) { $env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin' }
if ($env:GITHUB_ENV) {
    "FFMPEG_DIR=$env:FFMPEG_DIR" | Out-File -Append -Encoding utf8 $env:GITHUB_ENV
    if ($env:LIBCLANG_PATH) { "LIBCLANG_PATH=$env:LIBCLANG_PATH" | Out-File -Append -Encoding utf8 $env:GITHUB_ENV }
}
Write-Output "FFMPEG_DIR=$env:FFMPEG_DIR"
