# Build Windows MSVC SDK zip (auri.dll, auri.dll.lib, auri.lib, auri.pdb, auri.h, CMake config)
param(
    [string]$Arch = "x64",
    [string]$Version = ""
)
$ErrorActionPreference = "Stop"
$Root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
if (-not $Version) {
    $Version = (Get-Content (Join-Path $Root "VERSION") -Raw).Trim().Split('-')[0]
}
$Target = if ($Arch -eq "arm64") { "aarch64-pc-windows-msvc" } else { "x86_64-pc-windows-msvc" }
Push-Location $Root
try {
    cargo build --release -p auri --no-default-features --locked --target $Target
    $Out = Join-Path $Root "target\$Target\release"
    $Stage = Join-Path $Root "dist\windows\stage-$Arch"
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $Stage
    New-Item -ItemType Directory -Force -Path "$Stage\bin","$Stage\lib\cmake\libauri","$Stage\include\auri" | Out-Null
    Copy-Item "$Out\auri.dll" "$Stage\bin\"
    if (Test-Path "$Out\auri.pdb") { Copy-Item "$Out\auri.pdb" "$Stage\bin\" }
    Copy-Item "$Out\auri.dll.lib" "$Stage\lib\"
    if (Test-Path "$Out\auri.lib") { Copy-Item "$Out\auri.lib" "$Stage\lib\" }
    Copy-Item "$Root\c-abi\include\auri.h" "$Stage\include\auri\"
    Copy-Item "$Root\LICENSE" "$Stage\"
    (Get-Content "$Root\packaging\cmake\libauriConfig.cmake.in" -Raw).Replace("@VERSION@", $Version) |
        Set-Content "$Stage\lib\cmake\libauri\libauriConfig.cmake"
    (Get-Content "$Root\packaging\cmake\libauriConfigVersion.cmake.in" -Raw).Replace("@VERSION@", $Version) |
        Set-Content "$Stage\lib\cmake\libauri\libauriConfigVersion.cmake"
    $Zip = Join-Path $Root "dist\windows\libauri-windows-$Arch-$Version.zip"
    Remove-Item -Force -ErrorAction SilentlyContinue $Zip
    Compress-Archive -Path "$Stage\*" -DestinationPath $Zip
    Write-Host "Built Windows SDK: $Zip"
} finally {
    Pop-Location
}
