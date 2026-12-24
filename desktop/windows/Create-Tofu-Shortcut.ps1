#Requires -Version 5.1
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

function Test-SafeRelativeBundlePath([string]$RelPath) {
    if ([string]::IsNullOrWhiteSpace($RelPath)) { return $false }
    if ($RelPath.StartsWith("/") -or $RelPath.Contains("\") -or $RelPath.Contains(":")) { return $false }
    foreach ($seg in $RelPath.Split("/")) {
        if ([string]::IsNullOrEmpty($seg) -or $seg -eq "." -or $seg -eq "..") { return $false }
    }
    return $true
}

function Ensure-TofuHardlinks([string]$Root) {
    $manifest = Join-Path $Root "bin\hardlinks.tsv"
    if (-not (Test-Path -LiteralPath $manifest)) { return }
    foreach ($rawLine in [System.IO.File]::ReadAllLines($manifest, [System.Text.Encoding]::UTF8)) {
        $line = $rawLine.Trim()
        if (-not $line -or $line.StartsWith("#")) { continue }
        $parts = $line.Split([char]9)
        if ($parts.Length -ne 2) {
            throw "Invalid bin\hardlinks.tsv entry: $rawLine"
        }
        $aliasRel = $parts[0]
        $targetRel = $parts[1]
        if (-not (Test-SafeRelativeBundlePath $aliasRel) -or -not (Test-SafeRelativeBundlePath $targetRel) -or $aliasRel -eq $targetRel) {
            throw "Unsafe bin\hardlinks.tsv entry: $aliasRel -> $targetRel"
        }
        $targetPath = Join-Path $Root ($targetRel -replace "/", "\")
        $aliasPath = Join-Path $Root ($aliasRel -replace "/", "\")
        if (-not (Test-Path -LiteralPath $targetPath)) {
            throw "Runtime binary missing for alias ${aliasRel}: $targetPath"
        }
        $targetItem = Get-Item -LiteralPath $targetPath -Force
        if (($targetItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -ne 0) {
            throw "Refusing to link from reparse point: $targetPath"
        }
        if (Test-Path -LiteralPath $aliasPath) {
            $aliasItem = Get-Item -LiteralPath $aliasPath -Force
            if (-not $aliasItem.PSIsContainer -and
                (($aliasItem.Attributes -band [System.IO.FileAttributes]::ReparsePoint) -eq 0) -and
                $aliasItem.Length -eq $targetItem.Length -and
                $aliasItem.LastWriteTimeUtc -ge $targetItem.LastWriteTimeUtc) {
                continue
            }
        }
        $parent = Split-Path -Parent $aliasPath
        if ($parent -and -not (Test-Path -LiteralPath $parent)) {
            [System.IO.Directory]::CreateDirectory($parent) | Out-Null
        }
        $tmpPath = "$aliasPath.tmp.$PID"
        if (Test-Path -LiteralPath $tmpPath) {
            Remove-Item -LiteralPath $tmpPath -Force
        }
        try {
            try {
                New-Item -ItemType HardLink -Path $tmpPath -Value $targetPath -Force | Out-Null
            } catch {
                if ($_.Exception -is [System.UnauthorizedAccessException]) {
                    throw "Permission denied creating $aliasRel under $Root. Run this script as Administrator or extract the ZIP to a writable folder."
                }
                Copy-Item -LiteralPath $targetPath -Destination $tmpPath -Force
            }
            Move-Item -LiteralPath $tmpPath -Destination $aliasPath -Force
        } finally {
            if (Test-Path -LiteralPath $tmpPath) {
                Remove-Item -LiteralPath $tmpPath -Force -ErrorAction SilentlyContinue
            }
        }
    }
}

if (-not $Remove) {
    if (-not (Test-Path -LiteralPath $LauncherExe)) {
        throw "Tofu.exe not found beside this script ($LauncherExe). Extract the full ZIP before running."
    }
    if (-not (Test-Path -LiteralPath $ServerExe)) {
        throw "bin\tofu-server.exe not found beside Tofu.exe. Extract the full ZIP archive (not just one file) before running."
    }
    Ensure-TofuHardlinks -Root $BundleRoot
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
        if ($LASTEXITCODE -ne 0) {
            throw "tofu-node.exe autostart --disable failed with exit code $LASTEXITCODE"
        }
    }
    exit 0
}

$Shell = New-Object -ComObject WScript.Shell

function New-TofuShortcut([string]$LinkPath) {
    $Parent = Split-Path -Parent $LinkPath
    if (-not (Test-Path -LiteralPath $Parent)) {
        [System.IO.Directory]::CreateDirectory($Parent) | Out-Null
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
    & $NodeExe autostart --enable --app-path "$LauncherExe" --arg "--no-browser" --cwd "$BundleRoot"
    if ($LASTEXITCODE -ne 0) {
        throw "tofu-node.exe autostart --enable failed with exit code $LASTEXITCODE"
    }
}
[void][System.Runtime.InteropServices.Marshal]::ReleaseComObject($Shell)
