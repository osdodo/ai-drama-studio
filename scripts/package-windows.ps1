# Builds dist\AI-Drama-Studio-<version>-windows.zip from a release build (run on Windows).
# ffmpeg is not bundled: the app detects it and explains how to install.
$ErrorActionPreference = "Stop"
Set-Location (Join-Path $PSScriptRoot "..")
$version = (Select-String -Path Cargo.toml -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$arch = $env:PROCESSOR_ARCHITECTURE.ToLower()
cargo build --release -p ai-drama-studio
$out = "dist\AI Drama Studio"
Remove-Item -Recurse -Force $out -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $out | Out-Null
Copy-Item target\release\ai-drama-studio.exe $out
Compress-Archive -Force -Path $out -DestinationPath "dist\AI-Drama-Studio-$version-windows-$arch.zip"
Write-Output "dist\AI-Drama-Studio-$version-windows-$arch.zip"
