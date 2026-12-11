#Requires -Version 5.1
<#
.SYNOPSIS
  Install or upgrade native Tofu on Windows using a verified versioned release slot.

.DESCRIPTION
  Downloads the signed release manifest across mirrors, verifies SHA-256 and
  Ed25519 signature, unpacks into <Dir>\releases\<version> (never overwriting a
  running executable in-place), swaps the active `current` junction/pointer
  atomically, updates User PATH, and optionally launches Tofu.

.EXAMPLE
  irm https://raw.githubusercontent.com/rangehow/ToFu/main/install.ps1 | iex

.EXAMPLE
  .\install.ps1 -Dir "$HOME\tofu" -Channel stable -NoLaunch
#>
[CmdletBinding()]
param(
    [string]$Dir = (Join-Path $HOME "tofu"),
    [string]$Version = "",
    [ValidateSet("stable", "beta", "nightly")]
    [string]$Channel = $(if ($env:TOFU_UPDATE_CHANNEL) { $env:TOFU_UPDATE_CHANNEL } else { "stable" }),
    [string[]]$Mirror = @(),
    [string]$PubKey = "",
    [switch]$AllowUnsigned,
    [switch]$NoPath,
    [switch]$NoLaunch,
    [int]$Port = 0,
    [string]$ResultJson = ""
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"
$Started = Get-Date
$Phase = "prerequisites"
$Outcome = "failed"
$InstalledVersion = $null
$AppUrl = $null

function Write-Receipt([int]$ExitCode) {
    if (-not $ResultJson) { return }
    $elapsed = [int]((Get-Date) - $Started).TotalSeconds
    $receipt = [ordered]@{
        schema           = 1
        exit_code        = $ExitCode
        status           = $(if ($ExitCode -eq 0) { $Outcome } else { "failed" })
        phase            = $Phase
        install_dir      = $Dir
        version          = $InstalledVersion
        url              = $AppUrl
        duration_seconds = $elapsed
        source           = "prebuilt"
        launched         = ($Outcome -eq "ready")
    }
    $receipt | ConvertTo-Json -Depth 4 | Set-Content -Path $ResultJson -Encoding UTF8
}

function Fetch-File([string]$Url, [string]$Dest) {
    if ($Url.StartsWith("file://")) {
        $src = $Url.Substring(7).TrimStart("/")
        if ($src -notmatch "^[A-Za-z]:") { $src = "/" + $src }
        Copy-Item -Path $src -Destination $Dest -Force
        return
    }
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -Uri $Url -OutFile $Dest -UseBasicParsing -MaximumRedirection 5 -TimeoutSec 120
}

function Get-Sha256Hex([string]$Path) {
    return (Get-FileHash -Path $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Get-PlatformCandidates {
    $arch = [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
    switch ($arch) {
        "arm64" { return @("windows-arm64", "windows-aarch64", "windows-x86_64") }
        default { return @("windows-x86_64") }
    }
}

function Update-ActivePointer([string]$InstallRoot, [string]$Ver) {
    $currentLink = Join-Path $InstallRoot "current"
    $previousLink = Join-Path $InstallRoot "previous"
    $slotDir = Join-Path (Join-Path $InstallRoot "releases") $Ver
    $statePath = Join-Path $InstallRoot ".tofu-release-state.json"

    $prevVer = $null
    $machineId = [guid]::NewGuid().ToString()
    if (Test-Path $statePath) {
        try {
            $oldState = Get-Content $statePath -Raw | ConvertFrom-Json
            if ($oldState.active_version -and $oldState.active_version -ne $Ver) {
                $prevVer = $oldState.active_version
            }
            if ($oldState.machine_id) { $machineId = $oldState.machine_id }
        } catch {}
    }

    if ($prevVer) {
        $prevSlot = Join-Path (Join-Path $InstallRoot "releases") $prevVer
        if (Test-Path $prevSlot) {
            if (Test-Path $previousLink) { Remove-Item $previousLink -Force }
            New-Item -ItemType Junction -Path $previousLink -Target $prevSlot | Out-Null
        }
    }

    if (Test-Path $currentLink) { Remove-Item $currentLink -Force }
    New-Item -ItemType Junction -Path $currentLink -Target $slotDir | Out-Null

    # Create a stable shim under <Dir>\bin\tofu.cmd so running executables never block updates.
    $binDir = Join-Path $InstallRoot "bin"
    New-Item -ItemType Directory -Path $binDir -Force | Out-Null
    $shimPath = Join-Path $binDir "tofu.cmd"
    $shimBody = "@echo off`r`n`"%~dp0..\current\bin\tofu.exe`" %*`r`n"
    Set-Content -Path $shimPath -Value $shimBody -Encoding ASCII

    $state = [ordered]@{
        schema           = "tofu.release-state/v1"
        machine_id       = $machineId
        channel          = $Channel
        active_version   = $Ver
        previous_version = $prevVer
        history          = @($Ver)
    }
    $tmpState = "$statePath.tmp.$PID"
    $state | ConvertTo-Json -Depth 4 | Set-Content -Path $tmpState -Encoding UTF8
    Move-Item -Path $tmpState -Destination $statePath -Force
    New-Item -ItemType File -Path (Join-Path $InstallRoot ".tofu-prebuilt") -Force | Out-Null
}

function Ensure-UserPath([string]$BinDir) {
    if ($NoPath) { return }
    $currentPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $entries = @()
    if ($currentPath) { $entries = $currentPath.Split(";") | Where-Object { $_ } }
    if ($entries -notcontains $BinDir) {
        $updated = ($entries + $BinDir) -join ";"
        [Environment]::SetEnvironmentVariable("Path", $updated, "User")
        $env:Path = "$BinDir;$env:Path"
        Write-Host "Added $BinDir to User PATH"
    }
}

try {
    $Phase = "prebuilt"
    $Dir = [System.IO.Path]::GetFullPath($Dir)
    New-Item -ItemType Directory -Path (Join-Path $Dir "releases") -Force | Out-Null

    $manifestName = switch ($Channel) {
        "beta"    { "release-manifest-beta.json" }
        "nightly" { "release-manifest-nightly.json" }
        default   { "release-manifest.json" }
    }
    $base = if ($env:TOFU_RELEASES_BASE) { $env:TOFU_RELEASES_BASE.TrimEnd("/") } else { "https://github.com/rangehow/ToFu/releases" }

    $manifestUrls = New-Object System.Collections.Generic.List[string]
    if ($env:TOFU_RELEASE_MANIFEST_URL) { $manifestUrls.Add($env:TOFU_RELEASE_MANIFEST_URL) }
    foreach ($m in $Mirror) { $manifestUrls.Add("$($m.TrimEnd('/'))/$manifestName") }
    if ($Version) {
        $tag = if ($Version.StartsWith("v")) { $Version } else { "v$Version" }
        $manifestUrls.Add("$base/download/$tag/$manifestName")
    } else {
        $manifestUrls.Add("$base/latest/download/$manifestName")
    }

    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("tofu-install-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Path $tmpDir -Force | Out-Null

    try {
        $manifestFile = Join-Path $tmpDir "release-manifest.json"
        $sigFile = Join-Path $tmpDir "release-manifest.json.sig"
        $gotManifest = $false
        $gotSig = $false
        $usedManifestUrl = ""

        foreach ($u in $manifestUrls) {
            try {
                Fetch-File $u $manifestFile
                $gotManifest = $true
                $usedManifestUrl = $u
                try {
                    Fetch-File "$u.sig" $sigFile
                    $gotSig = $true
                } catch {}
                break
            } catch {}
        }

        if (-not $gotManifest) {
            throw "Could not download $manifestName from any configured mirror."
        }

        $manifest = Get-Content $manifestFile -Raw | ConvertFrom-Json
        if ($manifest.schema -ne "tofu.release-manifest/v1") {
            throw "Unsupported manifest schema: $($manifest.schema)"
        }

        $selectedPlatform = $null
        $artifact = $null
        foreach ($cand in (Get-PlatformCandidates)) {
            $prop = $manifest.platforms.PSObject.Properties[$cand]
            if ($prop) {
                $selectedPlatform = $cand
                $artifact = $prop.Value
                break
            }
        }
        if (-not $artifact) {
            throw "No compatible Windows artifact found in release manifest."
        }

        $archiveFile = Join-Path $tmpDir $artifact.file
        $downloadUrls = New-Object System.Collections.Generic.List[string]
        foreach ($m in $Mirror) { $downloadUrls.Add("$($m.TrimEnd('/'))/$($artifact.file)") }
        foreach ($m in $manifest.mirrors) { $downloadUrls.Add("$($m.TrimEnd('/'))/$($artifact.file)") }

        $downloaded = $false
        foreach ($u in $downloadUrls) {
            Write-Host "Downloading $($artifact.file) ($selectedPlatform)..."
            try {
                Fetch-File $u $archiveFile
                $downloaded = $true
                break
            } catch {}
        }
        if (-not $downloaded) {
            throw "Failed to download $($artifact.file) from all mirrors."
        }

        $actualSha = Get-Sha256Hex $archiveFile
        if ($actualSha -ne $artifact.sha256.ToLowerInvariant()) {
            throw "SHA-256 mismatch for $($artifact.file): expected $($artifact.sha256), got $actualSha"
        }

        $stagingDir = Join-Path (Join-Path $Dir "releases") (".staging-$($manifest.version)-$PID")
        if (Test-Path $stagingDir) { Remove-Item $stagingDir -Recurse -Force }
        Expand-Archive -Path $archiveFile -DestinationPath $stagingDir -Force

        $stagedTofu = Join-Path $stagingDir "bin\tofu.exe"
        if (-not (Test-Path $stagedTofu)) {
            $stagedTofu = Join-Path $stagingDir "target\release\tofu.exe"
        }
        if (-not (Test-Path $stagedTofu)) {
            throw "Extracted archive is missing tofu.exe"
        }

        # Preflight ABI self-check before touching current.
        & $stagedTofu --version --project $stagingDir | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "Preflight tofu.exe --version failed with exit code $LASTEXITCODE"
        }

        # Cryptographic Ed25519 signature verification.
        if ($gotSig) {
            $verifyArgs = @("update", "verify", "--manifest", $manifestFile, "--signature", $sigFile)
            if ($PubKey) { $verifyArgs += @("--pubkey", $PubKey) }
            & $stagedTofu @verifyArgs | Out-Null
            if ($LASTEXITCODE -ne 0) {
                throw "Ed25519 signature verification failed for $usedManifestUrl"
            }
            Write-Host "Verified Ed25519 signature for Tofu v$($manifest.version)"
        } elseif (-not $AllowUnsigned) {
            throw "Missing release signature at $usedManifestUrl.sig (pass -AllowUnsigned to override)"
        }

        $targetSlot = Join-Path (Join-Path $Dir "releases") $manifest.version
        if (Test-Path $targetSlot) {
            $displaced = "$targetSlot.old.$PID"
            Move-Item -Path $targetSlot -Destination $displaced -Force
            Move-Item -Path $stagingDir -Destination $targetSlot -Force
            Remove-Item -Path $displaced -Recurse -Force -ErrorAction SilentlyContinue
        } else {
            Move-Item -Path $stagingDir -Destination $targetSlot -Force
        }

        Update-ActivePointer -InstallRoot $Dir -Ver $manifest.version
        Ensure-UserPath -BinDir (Join-Path $Dir "bin")
        $InstalledVersion = $manifest.version
        Write-Host "Installed Tofu v$InstalledVersion into $Dir"
    } finally {
        if (Test-Path $tmpDir) { Remove-Item $tmpDir -Recurse -Force -ErrorAction SilentlyContinue }
    }

    $Phase = "runtime"
    $activeTofu = Join-Path $Dir "current\bin\tofu.exe"
    if (-not (Test-Path $activeTofu)) { $activeTofu = Join-Path $Dir "current\target\release\tofu.exe" }
    if ($NoLaunch) {
        $Outcome = "installed"
    } else {
        $launchArgs = @("desktop", "--project", $Dir)
        if ($Port -gt 0) { $launchArgs += @("--port", "$Port") }
        Start-Process -FilePath $activeTofu -ArgumentList $launchArgs
        $AppUrl = "http://127.0.0.1:$(if ($Port -gt 0) { $Port } else { 15000 })"
        $Outcome = "ready"
    }
    $Phase = "done"
    Write-Receipt 0
} catch {
    Write-Error "Install failed ($Phase): $_"
    Write-Receipt 1
    exit 1
}
