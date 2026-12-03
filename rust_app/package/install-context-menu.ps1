#Requires -Version 5.1
<#
.SYNOPSIS
    Adds (or removes) the "Cast Video" command for Stream to Player.

.DESCRIPTION
    Two registrations are created:

      1. Modern Windows 11 context menu (the one that appears without
         "Show more options"). This requires a packaged app, so the script
         builds a small COM DLL (IExplorerCommand), packs it into a sparse
         MSIX together with AppxManifest.xml and registers the package with
         Add-AppxPackage -ExternalLocation. This step needs one UAC prompt
         (the package signature must be trusted machine-wide).

      2. Classic "Show more options" verb for every supported video
         extension. Pure HKCU registry, no elevation, works immediately.

.PARAMETER ExeDir
    Folder that contains Stream-to-Player.exe. Defaults to the repository
    root (two levels above this script).

.PARAMETER Uninstall
    Removes the package, the signing certificate and the registry entries.

.PARAMETER RestartExplorer
    Restarts explorer.exe so the shell reloads the context menu registration.

.EXAMPLE
    pwsh -ExecutionPolicy Bypass -File .\install-context-menu.ps1

.EXAMPLE
    pwsh -ExecutionPolicy Bypass -File .\install-context-menu.ps1 -Uninstall
#>
[CmdletBinding()]
param(
    [string]$ExeDir,
    [switch]$Uninstall,
    [switch]$RestartExplorer,
    [switch]$Elevated
)

$ErrorActionPreference = 'Stop'

$PackageName = 'StreamToPlayer.ContextMenu'
$CertSubject = 'CN=Stream to Player'
$Clsid       = '7E3C1A5B-2D4F-4B9A-9C81-6F2E5A0D3B47'
$VideoExts   = @(
    'mp4','mkv','avi','mov','wmv','flv','webm','m4v','mpg','mpeg','3gp','ts','mts','m2ts',
    'vob','ogv','divx','xvid','rm','rmvb','asf','m2v','m1v','dv','f4v'
)

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RepoRoot  = (Resolve-Path (Join-Path $ScriptDir '..\..')).Path
$StageDir  = Join-Path $env:TEMP 'StreamToPlayerPackage'
$PkgDir    = Join-Path $StageDir 'pkg'
$MsixPath  = Join-Path $StageDir 'StreamToPlayer.ContextMenu.msix'
$CerPath   = Join-Path $StageDir 'StreamToPlayer.ContextMenu.cer'
$StageFile = Join-Path $StageDir 'stage.json'
$ResultFile = Join-Path $StageDir 'result.txt'

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------

function Test-Admin {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Get-SdkTool {
    param([Parameter(Mandatory)][string]$Name)

    $roots = @(
        (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'),
        (Join-Path $env:ProgramFiles 'Windows Kits\10\bin')
    ) | Where-Object { $_ -and (Test-Path $_) }

    foreach ($root in $roots) {
        $dirs = Get-ChildItem $root -Directory -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -match '^\d+(\.\d+)+$' } |
            Sort-Object { [version]$_.Name } -Descending
        foreach ($dir in $dirs) {
            $candidate = Join-Path $dir.FullName "x64\$Name.exe"
            if (Test-Path $candidate) { return $candidate }
        }
    }
    return $null
}

function Write-Result {
    param([string]$Text)
    $dir = Split-Path -Parent $ResultFile
    if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }
    Set-Content -Path $ResultFile -Value $Text -Encoding UTF8
}

function Register-ClassicMenu {
    param([Parameter(Mandatory)][string]$ExePath)

    foreach ($ext in $VideoExts) {
        $verb = "HKCU:\Software\Classes\SystemFileAssociations\.$ext\shell\StreamToPlayerCast"
        New-Item -Path $verb -Force -Value 'Cast Video' | Out-Null
        Set-ItemProperty -Path $verb -Name 'Icon' -Value "`"$ExePath`",0"
        Set-ItemProperty -Path $verb -Name 'MultiSelectModel' -Value 'Single'
        New-Item -Path "$verb\command" -Force -Value "`"$ExePath`" `"%1`"" | Out-Null
    }
    Write-Host ("  classic menu: {0} video types registered (HKCU)" -f $VideoExts.Count)
}

function Unregister-ClassicMenu {
    foreach ($ext in $VideoExts) {
        $verb = "HKCU:\Software\Classes\SystemFileAssociations\.$ext\shell\StreamToPlayerCast"
        if (Test-Path $verb) { Remove-Item -Path $verb -Recurse -Force }
    }
    if (Test-Path 'HKCU:\Software\StreamToPlayer') {
        Remove-Item -Path 'HKCU:\Software\StreamToPlayer' -Recurse -Force
    }
    Write-Host '  classic menu: removed'
}

function New-IconPng {
    param([int]$Width, [int]$Height, [string]$Path)

    Add-Type -AssemblyName System.Drawing
    $bitmap = New-Object System.Drawing.Bitmap -ArgumentList @($Width, $Height)
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $graphics.Clear([System.Drawing.Color]::Transparent)

    $background = New-Object System.Drawing.SolidBrush -ArgumentList ([System.Drawing.Color]::FromArgb(255, 30, 120, 215))
    $graphics.FillRectangle($background, 0, 0, $Width, $Height)
    $background.Dispose()

    $triangle = @(
        (New-Object System.Drawing.PointF -ArgumentList @([single]($Width * 0.36), [single]($Height * 0.24))),
        (New-Object System.Drawing.PointF -ArgumentList @([single]($Width * 0.36), [single]($Height * 0.76))),
        (New-Object System.Drawing.PointF -ArgumentList @([single]($Width * 0.78), [single]($Height * 0.50)))
    )
    $graphics.FillPolygon([System.Drawing.Brushes]::White, $triangle)
    $graphics.Dispose()
    $bitmap.Save($Path, [System.Drawing.Imaging.ImageFormat]::Png)
    $bitmap.Dispose()
}

function Install-PackageElevated {
    $stage = Get-Content -Path $StageFile -Raw | ConvertFrom-Json
    $exeDir = $stage.ExeDir

    Write-Host '  importing signing certificate (LocalMachine\TrustedPeople)...'
    $null = Import-Certificate -FilePath $CerPath -CertStoreLocation 'Cert:\LocalMachine\TrustedPeople'

    $existing = Get-AppxPackage -Name $PackageName -ErrorAction SilentlyContinue
    if ($existing) {
        Write-Host ("  removing previous package {0}..." -f $existing.Version)
        Remove-AppxPackage -Package $existing.PackageFullName -ErrorAction SilentlyContinue
    }

    try {
        Add-AppxPackage -Path $MsixPath -ExternalLocation $exeDir -ErrorAction Stop
    }
    catch {
        if ($_.Exception.Message -match '0x800B0109') {
            Write-Host '  certificate chain not trusted yet, adding to LocalMachine\Root...'
            $null = Import-Certificate -FilePath $CerPath -CertStoreLocation 'Cert:\LocalMachine\Root'
            Add-AppxPackage -Path $MsixPath -ExternalLocation $exeDir -ErrorAction Stop
        }
        else {
            throw
        }
    }

    $package = Get-AppxPackage -Name $PackageName -ErrorAction Stop
    Write-Host ("  package installed: {0} {1}" -f $package.Name, $package.Version)
    Write-Host ("  install location:  {0}" -f $package.InstallLocation)
    Write-Host ("  external location: {0}" -f $exeDir)
    Write-Result 'OK'
}

function Uninstall-PackageElevated {
    $existing = Get-AppxPackage -Name $PackageName -ErrorAction SilentlyContinue
    if ($existing) {
        Remove-AppxPackage -Package $existing.PackageFullName -ErrorAction SilentlyContinue
        Write-Host '  package removed'
    }

    foreach ($store in @('Cert:\LocalMachine\TrustedPeople', 'Cert:\LocalMachine\Root')) {
        Get-ChildItem $store -ErrorAction SilentlyContinue |
            Where-Object { $_.Subject -eq $CertSubject } |
            ForEach-Object { Remove-Item -Path $_.PSPath -Force; Write-Host "  certificate removed from $store" }
    }
    Write-Result 'OK'
}

function Invoke-ElevatedSelf {
    param([switch]$ForUninstall)

    $hostExe = (Get-Process -Id $PID).Path
    $arguments = "-NoProfile -ExecutionPolicy Bypass -File `"$PSCommandPath`" -Elevated"
    if ($ForUninstall) { $arguments += ' -Uninstall' }

    Write-Host '  requesting administrator rights (UAC prompt)...'
    $process = Start-Process -FilePath $hostExe -ArgumentList $arguments -Verb RunAs -Wait -PassThru
    return $process.ExitCode
}

# ---------------------------------------------------------------------------
# Elevated phase
# ---------------------------------------------------------------------------

if ($Elevated) {
    try {
        if ($Uninstall) { Uninstall-PackageElevated } else { Install-PackageElevated }
        exit 0
    }
    catch {
        Write-Result ("FAIL: " + $_.Exception.Message)
        Write-Error $_
        exit 1
    }
}

# ---------------------------------------------------------------------------
# User phase
# ---------------------------------------------------------------------------

if (-not $ExeDir) { $ExeDir = $RepoRoot }
$ExeDir = (Resolve-Path $ExeDir).Path
$exeName = 'Stream-to-Player.exe'
if (-not (Test-Path (Join-Path $ExeDir $exeName))) {
    $alt = Join-Path $ExeDir 'stream-to-player.exe'
    if (Test-Path $alt) { $exeName = 'stream-to-player.exe' }
}
$ExePath = Join-Path $ExeDir $exeName

Write-Host ''
Write-Host 'Stream to Player - "Cast Video" context menu'
Write-Host ("  application: {0}" -f $ExePath)
Write-Host ''

if ($Uninstall) {
    Write-Host 'Removing...'
    Unregister-ClassicMenu

    $installedDll = Join-Path $ExeDir 'StpContextMenu.dll'
    if (Test-Path $installedDll) {
        Remove-Item $installedDll -Force -ErrorAction SilentlyContinue
        Write-Host '  context menu DLL removed'
    }

    $stageExists = Test-Path $StageFile
    if (Test-Admin) {
        try { Uninstall-PackageElevated } catch { Write-Warning $_.Exception.Message }
    }
    elseif ($stageExists -or (Get-AppxPackage -Name $PackageName -ErrorAction SilentlyContinue)) {
        if (-not (Test-Path $StageDir)) { New-Item -ItemType Directory -Path $StageDir -Force | Out-Null }
        if (-not $stageExists) {
            @{ ExeDir = $ExeDir } | ConvertTo-Json | Set-Content -Path $StageFile -Encoding UTF8
        }
        Remove-Item $ResultFile -Force -ErrorAction SilentlyContinue
        $null = Invoke-ElevatedSelf -ForUninstall
    }

    # Signing certificate kept in the user profile.
    Get-ChildItem 'Cert:\CurrentUser\My' -ErrorAction SilentlyContinue |
        Where-Object { $_.Subject -eq $CertSubject } |
        ForEach-Object { Remove-Item -Path $_.PSPath -Force }

    Write-Host ''
    Write-Host 'Done.'
    exit 0
}

# 1. Classic verb - works without any elevation.
Register-ClassicMenu -ExePath $ExePath

# The COM command reads this value to find the executable.
New-Item -Path 'HKCU:\Software\StreamToPlayer' -Force | Out-Null
Set-ItemProperty -Path 'HKCU:\Software\StreamToPlayer' -Name 'CastExe' -Value $ExePath
Set-ItemProperty -Path 'HKCU:\Software\StreamToPlayer' -Name 'InstallDir' -Value $ExeDir

if (-not (Test-Path $ExePath)) {
    Write-Warning "Stream-to-Player.exe was not found in $ExeDir - the menu command will be disabled."
}

# 2. Build the COM command DLL.
Write-Host 'Building the context menu COM server...'
$cargo = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargo) { throw 'cargo was not found on PATH.' }

$contextDir = Join-Path $RepoRoot 'rust_app\context_menu'
& cargo build --release --manifest-path (Join-Path $contextDir 'Cargo.toml')
if ($LASTEXITCODE -ne 0) { throw 'cargo build failed.' }

$dllPath = Join-Path $contextDir 'target\release\StpContextMenu.dll'
if (-not (Test-Path $dllPath)) { throw "DLL not found: $dllPath" }

# For a sparse package the shell resolves `com:Class/@Path` against the
# package's *external* location (the folder passed to -ExternalLocation), not
# against the package folder in WindowsApps. The COM server therefore has to
# live next to Stream-to-Player.exe; without it the context menu entry silently
# never appears.
Write-Host 'Installing the COM server next to the application...'
$installedDll = Join-Path $ExeDir 'StpContextMenu.dll'
$copied = $false
for ($attempt = 0; $attempt -lt 3 -and -not $copied; $attempt++) {
    try {
        Copy-Item -Path $dllPath -Destination $installedDll -Force -ErrorAction Stop
        $copied = $true
    }
    catch {
        Write-Host '  the DLL is loaded by a shell surrogate, stopping it...'
        Get-Process dllhost -ErrorAction SilentlyContinue | Where-Object {
            $process = $_
            try {
                [bool]($process.Modules | Where-Object { $_.ModuleName -eq 'StpContextMenu.dll' })
            }
            catch { $false }
        } | Stop-Process -Force -ErrorAction SilentlyContinue
        Start-Sleep -Seconds 1
    }
}
if (-not $copied) {
    Write-Warning "Could not replace $installedDll - restart Explorer and run the script again."
}

# 3. Stage the package.
Write-Host 'Staging the sparse MSIX package...'
Remove-Item $StageDir -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Path (Join-Path $PkgDir 'Assets') -Force | Out-Null

Copy-Item -Path (Join-Path $ScriptDir 'AppxManifest.xml') -Destination (Join-Path $PkgDir 'AppxManifest.xml')
Copy-Item -Path $dllPath -Destination (Join-Path $PkgDir 'StpContextMenu.dll')

$assets = @(
    @{ Name = 'StoreLogo.png';        Width = 50;  Height = 50  },
    @{ Name = 'Square44x44Logo.png';  Width = 44;  Height = 44  },
    @{ Name = 'Square71x71Logo.png';  Width = 71;  Height = 71  },
    @{ Name = 'Square150x150Logo.png';Width = 150; Height = 150 },
    @{ Name = 'Square310x310Logo.png';Width = 310; Height = 310 },
    @{ Name = 'Wide310x150Logo.png';  Width = 310; Height = 150 }
)
foreach ($asset in $assets) {
    New-IconPng -Width $asset.Width -Height $asset.Height -Path (Join-Path $PkgDir ("Assets\" + $asset.Name))
}

$makeappx = Get-SdkTool -Name 'makeappx'
if (-not $makeappx) { throw 'makeappx.exe (Windows SDK) was not found.' }
& $makeappx pack /d $PkgDir /p $MsixPath /o /nv | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'makeappx failed.' }

# 4. Sign with a self-signed certificate (reused between runs).
Write-Host 'Signing the package...'
$cert = Get-ChildItem 'Cert:\CurrentUser\My' |
    Where-Object { $_.Subject -eq $CertSubject -and $_.HasPrivateKey } |
    Sort-Object NotAfter -Descending |
    Select-Object -First 1

if (-not $cert) {
    $cert = New-SelfSignedCertificate `
        -Type Custom `
        -Subject $CertSubject `
        -KeyUsage DigitalSignature `
        -FriendlyName 'Stream to Player context menu signing' `
        -CertStoreLocation 'Cert:\CurrentUser\My' `
        -TextExtension @('2.5.29.37={text}1.3.6.1.5.5.7.3.3', '2.5.29.19={text}') `
        -NotAfter (Get-Date).AddYears(5)
}

Export-Certificate -Cert $cert -FilePath $CerPath -Force | Out-Null

$signtool = Get-SdkTool -Name 'signtool'
if (-not $signtool) { throw 'signtool.exe (Windows SDK) was not found.' }
& $signtool sign /fd SHA256 /sha1 $cert.Thumbprint $MsixPath | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'signtool failed.' }

@{ ExeDir = $ExeDir; ExePath = $ExePath; MsixPath = $MsixPath } |
    ConvertTo-Json | Set-Content -Path $StageFile -Encoding UTF8

# 5. Register the package (one UAC prompt).
Write-Host 'Registering the packaged context menu...'
Remove-Item $ResultFile -Force -ErrorAction SilentlyContinue

if (Test-Admin) {
    try { Install-PackageElevated }
    catch { Write-Error $_; exit 1 }
}
else {
    $code = Invoke-ElevatedSelf
    if ($code -ne 0 -or -not (Test-Path $ResultFile)) {
        $reason = if (Test-Path $ResultFile) { Get-Content $ResultFile -Raw } else { 'elevation was cancelled' }
        Write-Warning ("Modern context menu was not registered: {0}" -f $reason.Trim())
        Write-Warning 'The "Cast Video" entry is still available under "Show more options".'
    }
}

if ($RestartExplorer) {
    Write-Host 'Restarting Explorer...'
    Stop-Process -Name explorer -Force -ErrorAction SilentlyContinue
    Start-Sleep -Seconds 2
}

Write-Host ''
Write-Host 'Done. Right-click a video file in File Explorer.'
Write-Host 'If the entry is missing, restart Explorer or sign out and back in.'
