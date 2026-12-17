$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'install.ps1 is for Windows PowerShell only. Use install.sh on Linux or macOS.' }
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
$cargoBin = Join-Path $cargoHome 'bin'
if (Test-Path $cargoBin) { $env:Path = "$cargoBin;$env:Path" }

function Refresh-Path {
    $machinePath = [Environment]::GetEnvironmentVariable('Path', 'Machine')
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $env:Path = @($machinePath, $userPath, $env:Path) -join ';'
}
function Has-Command([string] $Name) {
    return $null -ne (Get-Command $Name -ErrorAction SilentlyContinue)
}
function Install-Winget([string] $Id, [string[]] $Extra = @()) {
    if (-not (Has-Command 'winget')) { throw 'WinGet is required to install missing dependencies. Install App Installer, then rerun this script.' }
    & winget install --exact --id $Id --accept-package-agreements --accept-source-agreements @Extra
    if ($LASTEXITCODE -ne 0) { throw "WinGet could not install $Id (exit code $LASTEXITCODE)." }
    Refresh-Path
}
function Get-VSInstallPath {
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    if (Test-Path $vswhere) {
        $found = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
        if ($found) { return ($found | Select-Object -First 1) }
    }
    return $null
}

# Verify/install the linker and Windows SDK before Rustup, so a first MSVC toolchain setup has its prerequisites.
if (-not $env:VSCMD_VER -and -not (Get-VSInstallPath)) {
    Install-Winget 'Microsoft.VisualStudio.2022.BuildTools' @('--override', '--wait --quiet --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended')
}

$ffmpegReady = (Has-Command 'ffmpeg') -and (Has-Command 'ffprobe')
if (-not $ffmpegReady) {
    Install-Winget 'Gyan.FFmpeg'
    if (-not ((Has-Command 'ffmpeg') -and (Has-Command 'ffprobe'))) {
        $packagesRoot = Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet\Packages'
        if (Test-Path $packagesRoot) {
            $ffmpegExe = Get-ChildItem -Path $packagesRoot -Filter ffmpeg.exe -File -Recurse -ErrorAction SilentlyContinue |
                Where-Object { $_.FullName -match 'Gyan\.FFmpeg' -and $_.Directory.Name -eq 'bin' } |
                Select-Object -First 1
            if ($ffmpegExe) { $env:Path = "$($ffmpegExe.Directory.FullName);$env:Path" }
        }
    }
}

$useStableRustup = $false
$cargoUsable = (Has-Command 'cargo')
if ($cargoUsable) {
    & cargo --version *> $null
    $cargoUsable = ($LASTEXITCODE -eq 0)
}
if (-not $cargoUsable) {
    if (-not (Has-Command 'rustup')) {
        Install-Winget 'Rustlang.Rustup'
        if (Test-Path $cargoBin) { $env:Path = "$cargoBin;$env:Path" }
    }
    if (-not (Has-Command 'rustup')) { throw 'Rustup is unavailable. Install Rustup and rerun this script.' }
    if (-not (& rustup toolchain list | Select-String -Quiet '^stable-')) {
        & rustup toolchain install stable --profile minimal
        if ($LASTEXITCODE -ne 0) { throw "Rustup could not install the stable toolchain (exit code $LASTEXITCODE)." }
    }
    $useStableRustup = $true
}
if (-not ((Has-Command 'ffmpeg') -and (Has-Command 'ffprobe'))) { throw 'FFmpeg and ffprobe must both be available on PATH. Refresh PATH and rerun this script.' }
if (-not $env:VSCMD_VER -and -not (Get-VSInstallPath)) { throw 'Visual Studio C++ Build Tools with the x86/x64 VC tools component are required.' }

if ($useStableRustup) {
    & rustup run stable cargo install --locked --path $scriptDir
} else {
    & cargo install --locked --path $scriptDir
}
if ($LASTEXITCODE -ne 0) { throw "cargo install failed (exit code $LASTEXITCODE)." }
$installRoot = if ($env:CARGO_INSTALL_ROOT) { $env:CARGO_INSTALL_ROOT } elseif ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
Write-Host 'Installed vid2ascii.'
Write-Host 'Try: vid2ascii --help'
Write-Host 'Convert a video: vid2ascii path/to/video.mp4 --output result.html'
Write-Host 'Rebuild from this checkout: vid2ascii build'
Write-Host "If the command is not found, run directly: & `"$installRoot\bin\vid2ascii.exe`" --help"
Write-Host 'If you are outside this checkout, run `vid2ascii build` from the repository directory.'
