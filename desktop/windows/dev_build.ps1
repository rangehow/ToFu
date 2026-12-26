#Requires -Version 5.1
<#
.SYNOPSIS
Fast inner-loop Windows developer build, hot-swap, test, package, and smoke harness.

.DESCRIPTION
Owned under desktop\windows\ so Windows developers can iterate on the desktop
shell (tofu-desktop-shell), launcher/splash/join (tofu-desktop), tray/autostart
(tofu-node), Win32 primitives (tofu-manager), and Inno Setup installer without
recompiling tofu-server/tofu-db/Vite on every change.

.EXAMPLE
.\desktop\windows\dev_build.ps1 -Test

.EXAMPLE
.\desktop\windows\dev_build.ps1 -Fast -Run

.EXAMPLE
.\desktop\windows\dev_build.ps1 -Full -Smoke
#>
[CmdletBinding()]
param(
    [switch]$Test,
    [switch]$Fast,
    [switch]$Full,
    [switch]$Run,
    [switch]$Smoke,
    [switch]$PortableZip,
    [switch]$SkipFrontend,
    [ValidateSet("release", "dist")]
    [string]$Profile = "release",
    [string]$StageDir = ""
)

$ErrorActionPreference = "Stop"

$RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
if ([string]::IsNullOrWhiteSpace($StageDir)) {
    $StageDir = Join-Path $RepoRoot "dist\desktop\Tofu"
}
$Version = (Get-Content -LiteralPath (Join-Path $RepoRoot "VERSION") -Raw).Trim()
$TargetDir = Join-Path $RepoRoot ("target\" + $Profile)

function Invoke-Checked([string]$FilePath, [string[]]$Arguments, [string]$WorkingDir = $RepoRoot) {
    Write-Host ">> $FilePath $($Arguments -join ' ')" -ForegroundColor Cyan
    Push-Location $WorkingDir
    try {
        & $FilePath @Arguments
        if ($LASTEXITCODE -ne 0) {
            throw "Command failed with exit code ${LASTEXITCODE}: $FilePath $($Arguments -join ' ')"
        }
    } finally {
        Pop-Location
    }
}

function Find-GitBash() {
    foreach ($cand in @(
        (Get-Command "bash.exe" -ErrorAction SilentlyContinue | Select-Object -ExpandProperty Source -ErrorAction SilentlyContinue),
        "C:\Program Files\Git\bin\bash.exe",
        "C:\Program Files\Git\usr\bin\bash.exe"
    )) {
        if ($cand -and (Test-Path -LiteralPath $cand)) {
            return $cand
        }
    }
    throw "Git Bash (bash.exe) is required for full staging/packaging; install Git for Windows."
}

if (-not $Test -and -not $Fast -and -not $Full -and -not $Run -and -not $Smoke) {
    $Fast = $true
}

if ($Test) {
    Write-Host "=== Running focused Windows desktop Rust + packaging tests ===" -ForegroundColor Green
    Invoke-Checked "cargo" @(
        "test", "--locked", "--offline",
        "-p", "tofu-desktop-shell",
        "-p", "tofu-desktop",
        "-p", "tofu-node",
        "-p", "tofu-manager", "--lib", "win32"
    )
    Invoke-Checked "node" @("--test", "tests/windows_desktop_packaging.test.cjs")
}

if ($Fast) {
    Write-Host "=== Fast incremental desktop build (tofu + tofu-node) ===" -ForegroundColor Green
    $cargoArgs = @("build", "--locked")
    if ($Profile -eq "dist") {
        $cargoArgs += @("--profile", "dist")
    } else {
        $cargoArgs += "--release"
    }
    $cargoArgs += @("-p", "tofu-cli", "--bin", "tofu", "-p", "tofu-node", "--bin", "tofu-node")
    Invoke-Checked "cargo" $cargoArgs

    $stagedLauncher = Join-Path $StageDir "Tofu.exe"
    if (-not (Test-Path -LiteralPath $stagedLauncher)) {
        throw "No staged bundle at $StageDir yet. Run `.\desktop\windows\dev_build.ps1 -Full` once first to stage tofu-server/tofu-db/frontend."
    }
    $builtTofu = Join-Path $TargetDir "tofu.exe"
    $builtNode = Join-Path $TargetDir "tofu-node.exe"
    Write-Host "Hot-swapping Tofu.exe and bin\tofu-node.exe into $StageDir ..." -ForegroundColor Yellow
    Copy-Item -LiteralPath $builtTofu -Destination $stagedLauncher -Force
    Copy-Item -LiteralPath $builtNode -Destination (Join-Path $StageDir "bin\tofu-node.exe") -Force
    Invoke-Checked $stagedLauncher @("--help") $StageDir
    Write-Host "Hot-swap complete." -ForegroundColor Green
}

if ($Full) {
    Write-Host "=== Full Windows native desktop build (profile=$Profile, version=$Version) ===" -ForegroundColor Green
    $cargoArgs = @("build", "--locked")
    if ($Profile -eq "dist") {
        $cargoArgs += @("--profile", "dist")
    } else {
        $cargoArgs += "--release"
    }
    $cargoArgs += @(
        "-p", "tofu-cli", "--bin", "tofu",
        "-p", "tofu-manager", "--bin", "tofu-manager",
        "-p", "tofu-db", "--bin", "tofu-db",
        "-p", "tofu-sql-authority", "--bin", "tofu-sql-authority",
        "-p", "tofu-server", "--bin", "tofu-server",
        "-p", "tofu-overleaf-mcp", "--bin", "tofu-overleaf-mcp",
        "-p", "tofu-node", "--bin", "tofu-node",
        "-p", "tofu-resource-fabric", "--bin", "tofu-fabric"
    )
    Invoke-Checked "cargo" $cargoArgs

    if (-not $SkipFrontend) {
        Invoke-Checked "npm" @("run", "build:frontend")
    }
    Invoke-Checked "node" @("scripts/frontend_bundle_digest.mjs", "--project", ".", "--quiet")

    $bash = Find-GitBash
    $bundleArgs = @("scripts/build_desktop_bundle.sh", "--skip-build", "--profile", $Profile, "--bin-dir", ("target/" + $Profile))
    if ($PortableZip) {
        $bundleArgs += "--portable-zip"
    }
    Invoke-Checked $bash $bundleArgs
}

if ($Smoke) {
    $installer = Join-Path $RepoRoot ("dist\Tofu-" + $Version + "-windows-x86_64.exe")
    if ($Full -and (-not $PortableZip) -and (Test-Path -LiteralPath $installer)) {
        Write-Host "=== Running full Windows installer lifecycle smoke ===" -ForegroundColor Green
        Invoke-Checked "node" @("desktop/windows/smoke_test.mjs", "--installer", $installer)
    } else {
        Write-Host "=== Running staged live-launch smoke against $StageDir ===" -ForegroundColor Green
        Invoke-Checked "node" @("desktop/windows/smoke_test.mjs", "--stage", $StageDir, "--os", "windows")
    }
}

if ($Run) {
    $exe = Join-Path $StageDir "Tofu.exe"
    if (-not (Test-Path -LiteralPath $exe)) {
        throw "Missing $exe; run with -Full first."
    }
    Write-Host "Launching $exe (logs under $StageDir\logs\desktop.log and server-manager.log)" -ForegroundColor Green
    Start-Process -FilePath $exe -WorkingDirectory $StageDir
}
