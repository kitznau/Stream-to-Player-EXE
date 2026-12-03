# Builds the release binary inside the VS 2026 MSVC environment and deploys it.
#
# Usage:
#   pwsh -File build-with-msvc.ps1              # build exe and deploy it
#   pwsh -File build-with-msvc.ps1 -ContextMenu # also build + deploy the COM DLL
#   pwsh -File build-with-msvc.ps1 -SkipDeploy  # build only, leave the deployed copy alone
#
# Requires Visual Studio 2026 with the C++ workload (vcvars64.bat provides the
# MSVC toolchain; plain `cargo build` outside that prompt fails to find link.exe).
param([switch]$SkipDeploy, [switch]$ContextMenu)

$ErrorActionPreference = 'Stop'

$vs = 'C:\Program Files\Microsoft Visual Studio\18\Community'
$vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
if (-not (Test-Path $vcvars)) { throw "vcvars64.bat not found: $vcvars" }

$app = $PSScriptRoot
$repo = Split-Path $app -Parent

Get-Process stream-to-player -ErrorAction SilentlyContinue | Stop-Process -Force
Start-Sleep -Milliseconds 500

$cmd = "`"$vcvars`" && cd /d `"$app`" && cargo build --release"
$out = & cmd.exe /c $cmd 2>&1
$out | ForEach-Object { "$_" }
if ($LASTEXITCODE -ne 0) { throw "cargo build failed: $LASTEXITCODE" }

if (-not $SkipDeploy) {
    # A browser-spawned native-host instance can hold the exe for a moment,
    # so retry the copy instead of failing the whole build.
    $exeSrc = Join-Path $app 'target\release\stream-to-player.exe'
    $exeDst = Join-Path $repo 'Stream-to-Player.exe'
    for ($try = 1; $try -le 5; $try++) {
        try {
            Copy-Item $exeSrc $exeDst -Force
            "deployed exe: $((Get-FileHash $exeDst).Hash)"
            break
        } catch {
            if ($try -eq 5) { throw "could not deploy exe: $_" }
            Get-Process stream-to-player -ErrorAction SilentlyContinue | Stop-Process -Force
            Start-Sleep -Milliseconds 700
        }
    }
}

if ($ContextMenu) {
    $dllCmd = "`"$vcvars`" && cd /d `"$app\context_menu`" && cargo build --release"
    $dllOut = & cmd.exe /c $dllCmd 2>&1
    $dllOut | ForEach-Object { "$_" }
    if ($LASTEXITCODE -ne 0) { throw "context menu build failed: $LASTEXITCODE" }

    if (-not $SkipDeploy) {
        # Explorer keeps the DLL loaded inside dllhost while a menu is open.
        Get-Process dllhost -ErrorAction SilentlyContinue | Stop-Process -Force
        Start-Sleep -Milliseconds 500
        $dllSrc = Join-Path $app 'context_menu\target\release\StpContextMenu.dll'
        $dllDst = Join-Path $repo 'StpContextMenu.dll'
        for ($try = 1; $try -le 5; $try++) {
            try {
                Copy-Item $dllSrc $dllDst -Force
                "deployed dll:  $((Get-FileHash $dllDst).Hash)"
                break
            } catch {
                if ($try -eq 5) { throw "could not deploy dll: $_" }
                Start-Sleep -Milliseconds 700
            }
        }
    }
}
