# Run from PowerShell. Additional arguments replace the default Cargo command.
$ErrorActionPreference = 'Stop'
$cargoArgs = $args
$originalVulkanSdk = $env:VULKAN_SDK
$originalCppImport = $env:ForceImportBeforeCppTargets
$originalCmake = $env:CMAKE
$originalLibclang = $env:LIBCLANG_PATH
$originalSkipBindings = $env:WHISPER_DONT_GENERATE_BINDINGS
Push-Location -LiteralPath $PSScriptRoot
try {
    if (!$env:VULKAN_SDK) {
        $localSdk = Join-Path $PSScriptRoot 'target\build-tools\vulkan-sdk'
        if ((Test-Path -LiteralPath (Join-Path $localSdk 'Bin\glslc.exe')) -and
            (Test-Path -LiteralPath (Join-Path $localSdk 'Lib\vulkan-1.lib')) -and
            (Test-Path -LiteralPath (Join-Path $localSdk 'Include\vulkan\vulkan.hpp'))) {
            $env:VULKAN_SDK = $localSdk
        }
    }
    if (!$cargoArgs.Count) {
        $cargoArgs = @('build', '--release', '--locked')
        if ($env:VULKAN_SDK) {
            $cargoArgs += @('--features', 'vulkan')
            Write-Host 'Building Whisper with Vulkan GPU support.'
        } else {
            Write-Host 'Building Whisper for CPU. For GPU support, install the Vulkan SDK and set VULKAN_SDK.'
        }
    }
    if ($env:VULKAN_SDK -and !$env:ForceImportBeforeCppTargets) {
        $env:ForceImportBeforeCppTargets = Join-Path $PSScriptRoot '.cargo\cmake-probes.props'
    }
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (!$env:CMAKE -and !(Get-Command cmake -ErrorAction SilentlyContinue)) {
        if (Test-Path -LiteralPath $vswhere) {
            $vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.CMake.Project -property installationPath
            if ($vs) {
                $cmake = Join-Path $vs 'Common7\IDE\CommonExtensions\Microsoft\CMake\CMake\bin\cmake.exe'
                if (Test-Path -LiteralPath $cmake) { $env:CMAKE = $cmake }
            }
        }
        if (!$env:CMAKE) { throw 'Install CMake or the C++ CMake tools for Windows component in Visual Studio.' }
    }

    if (!$env:LIBCLANG_PATH) {
        $candidates = @(Join-Path $env:ProgramFiles 'LLVM\bin')
        $candidates += $env:Path -split ';'
        $candidates += Join-Path $PSScriptRoot 'target\build-tools\libclang\clang\native'
        $env:LIBCLANG_PATH = $candidates | Where-Object {
            $_ -and (Test-Path -LiteralPath (Join-Path $_ 'libclang.dll'))
        } | Select-Object -First 1
        if (!$env:LIBCLANG_PATH) { throw 'Install 64-bit LLVM and set LIBCLANG_PATH to its bin directory.' }
    }

    # whisper-rs-sys ships Unix bindings. Generate bindings against the Windows SDK.
    Remove-Item Env:WHISPER_DONT_GENERATE_BINDINGS -ErrorAction SilentlyContinue
    & cargo @cargoArgs
    $code = $LASTEXITCODE
} finally {
    $env:VULKAN_SDK = $originalVulkanSdk
    $env:ForceImportBeforeCppTargets = $originalCppImport
    $env:CMAKE = $originalCmake
    $env:LIBCLANG_PATH = $originalLibclang
    $env:WHISPER_DONT_GENERATE_BINDINGS = $originalSkipBindings
    Pop-Location
}
exit $code
