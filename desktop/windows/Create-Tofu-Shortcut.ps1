<#
.SYNOPSIS
Creates or removes Windows Desktop and Start Menu shortcuts for the portable
Tofu desktop bundle, and optionally configures login autostart via tofu-node.

.EXAMPLE
.\Create-Tofu-Shortcut.ps1

.EXAMPLE
.\Create-Tofu-Shortcut.ps1 -Autostart

.EXAMPLE
.\Create-Tofu-Shortcut.ps1 -Remove
#>
[CmdletBinding()]
param(
    [switch]$Desktop,
    [switch]$StartMenu,
    [switch]$Autostart,
    [switch]$Remove
)

$ErrorActionPreference = "Stop"

$BundleRoot = Split-Path -Parent $MyInvocation.MyCommand.Path
$LauncherExe = Join-Path $BundleRoot "Tofu.exe"
$ServerExe = Join-Path $BundleRoot "bin\tofu-server.exe"
$NodeExe = Join-Path $BundleRoot "bin\tofu-node.exe"
$CustomIcon = Join-Path $BundleRoot "static\icons\tofu.ico"

if (-not $Remove) {
    if (-not (Test-Path -LiteralPath $LauncherExe)) {
        throw "Tofu.exe not found beside this script ($LauncherExe). Extract the full ZIP before running."
    }
    if (-not (Test-Path -LiteralPath $ServerExe)) {
        throw "bin\tofu-server.exe not found beside Tofu.exe. Extract the full ZIP archive (not just one file) before running."
    }
}

# Default to both Desktop and Start Menu shortcuts when neither flag is specified.
if (-not $Desktop -and -not $StartMenu) {
    $Desktop = $true
    $StartMenu = $true
}

$DesktopLink = Join-Path ([Environment]::GetFolderPath("Desktop")) "Tofu.lnk"
$ProgramsDir = Join-Path ([Environment]::GetFolderPath("Programs")) "Tofu"
$StartMenuLink = Join-Path $ProgramsDir "Tofu.lnk"

if ($Remove) {
    if ($Desktop -and (Test-Path -LiteralPath $DesktopLink)) {
        Remove-Item -LiteralPath $DesktopLink -Force
        Write-Host "Removed Desktop shortcut: $DesktopLink"
    }
    if ($StartMenu -and (Test-Path -LiteralPath $StartMenuLink)) {
        Remove-Item -LiteralPath $StartMenuLink -Force
        Write-Host "Removed Start Menu shortcut: $StartMenuLink"
        if ((Test-Path -LiteralPath $ProgramsDir) -and -not (Get-ChildItem -LiteralPath $ProgramsDir)) {
            Remove-Item -LiteralPath $ProgramsDir -Force
        }
    }
    if ($Autostart -and (Test-Path -LiteralPath $NodeExe)) {
        & $NodeExe autostart --disable
    }
    exit 0
}

$Shell = New-Object -ComObject WScript.Shell

function New-TofuShortcut([string]$LinkPath) {
    $Parent = Split-Path -Parent $LinkPath
    if (-not (Test-Path -LiteralPath $Parent)) {
        New-Item -ItemType Directory -Path $Parent -Force | Out-Null
    }
    $Shortcut = $Shell.CreateShortcut($LinkPath)
    $Shortcut.TargetPath = $LauncherExe
    $Shortcut.WorkingDirectory = $BundleRoot
    $Shortcut.Description = "Tofu Desktop"
    if (Test-Path -LiteralPath $CustomIcon) {
        $Shortcut.IconLocation = "$CustomIcon,0"
    } else {
        $Shortcut.IconLocation = "$LauncherExe,0"
    }
    $Shortcut.Save()
    Write-Host "Created shortcut: $LinkPath -> $LauncherExe"
}

if ($Desktop) {
    New-TofuShortcut -LinkPath $DesktopLink
}
if ($StartMenu) {
    New-TofuShortcut -LinkPath $StartMenuLink
}
if ($Autostart) {
    if (-not (Test-Path -LiteralPath $NodeExe)) {
        throw "tofu-node.exe not found at $NodeExe"
    }
    & $NodeExe autostart --enable
}
