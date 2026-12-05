# PowerShell Installer for InhausLab ec2pass on Windows
# ec2pass runs instances with Hyper-V (as Multipass does). Hyper-V must be enabled and the
# user must belong to "Hyper-V Administrators" (SID S-1-5-32-578).
param (
    [string]$InstallDir = "",
    [switch]$Silent = $false,
    [switch]$SkipHypervCheck = $false
)

$ErrorActionPreference = "Stop"
$ProgressPreference = "SilentlyContinue"

Write-Host "================================================================" -ForegroundColor Cyan
Write-Host "  InhausLab ec2pass Windows Setup" -ForegroundColor Cyan
Write-Host "================================================================" -ForegroundColor Cyan

# 1. Determine Elevation and Install Target Directory
$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)

if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    if ($isAdmin) {
        $InstallDir = "$env:ProgramFiles\ec2pass"
    } else {
        $InstallDir = "$env:LOCALAPPDATA\Programs\ec2pass"
    }
}
Write-Host "Target Directory: $InstallDir" -ForegroundColor Yellow

# 2. Hyper-V Prerequisite Check
Write-Host "`n[1/5] Checking Hyper-V..." -ForegroundColor Gray
$hypervAdminsSid = "S-1-5-32-578"
$hypervInstalled = [bool](Get-Command Get-VMHost -ErrorAction SilentlyContinue)
$needsRelogin = $false

if ($hypervInstalled) {
    Write-Host "  [OK] Hyper-V is enabled." -ForegroundColor Green
    $inGroup = ([Security.Principal.WindowsIdentity]::GetCurrent().Groups | ForEach-Object { $_.Value }) -contains $hypervAdminsSid
    if ($inGroup -or $isAdmin) {
        Write-Host "  [OK] This account may manage Hyper-V." -ForegroundColor Green
    }
    if (-not $inGroup -and $isAdmin) {
        # Elevated: add the installing user so the daemon can run Hyper-V without elevation.
        $member = "$env:USERDOMAIN\$env:USERNAME"
        try {
            Add-LocalGroupMember -SID $hypervAdminsSid -Member $member -ErrorAction Stop
            Write-Host "  [OK] Added $member to 'Hyper-V Administrators'. Sign out and back in before using ec2pass." -ForegroundColor Yellow
            $needsRelogin = $true
        } catch {
            if ($_.Exception.Message -notmatch "already a member") {
                Write-Warning "Could not add $member to 'Hyper-V Administrators': $($_.Exception.Message)"
            }
        }
    } elseif (-not $inGroup) {
        Write-Host "  [WARN] This account is not in 'Hyper-V Administrators'. In an Administrator PowerShell run:" -ForegroundColor Yellow
        Write-Host "         Add-LocalGroupMember -SID $hypervAdminsSid -Member `"$env:USERDOMAIN\$env:USERNAME`"" -ForegroundColor Cyan
        Write-Host "         then sign out and back in." -ForegroundColor Yellow
    }
} elseif (-not $SkipHypervCheck) {
    Write-Host "`n================================================================" -ForegroundColor Red
    Write-Host " [ERROR] Hyper-V is not enabled." -ForegroundColor Red
    Write-Host " ec2pass runs instances with Hyper-V on Windows (Pro, Enterprise or Education)." -ForegroundColor Red
    Write-Host "`n ▶ Resolution (Run in an elevated Administrator PowerShell):" -ForegroundColor Yellow
    Write-Host "   1. Enable Hyper-V, then restart Windows:" -ForegroundColor White
    Write-Host "      Enable-WindowsOptionalFeature -Online -FeatureName Microsoft-Hyper-V -All" -ForegroundColor Cyan
    Write-Host "   2. Re-run this installer as Administrator to grant your account Hyper-V access." -ForegroundColor White
    Write-Host "================================================================" -ForegroundColor Red
    if (-not $Silent) {
        Read-Host "Press Enter to exit installer..."
    }
    exit 1
}

# 3. Locate Source Binaries
Write-Host "`n[2/5] Locating binaries..." -ForegroundColor Gray
$scriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path

$candidates = @(
    $scriptDir,
    (Join-Path $scriptDir "..\..\target\release"),
    (Join-Path $scriptDir "target\release"),
    (Join-Path (Get-Location) "target\release"),
    (Join-Path (Get-Location) "target\debug")
)
$distDirs = Get-ChildItem -Path (Join-Path (Get-Location) "dist\ec2pass-*") -Directory -ErrorAction SilentlyContinue | Select-Object -ExpandProperty FullName
if ($distDirs) {
    $candidates += $distDirs
}

$binSource = ""
foreach ($cand in $candidates) {
    if (Test-Path (Join-Path $cand "ec2pass.exe")) {
        $binSource = (Resolve-Path $cand).Path
        break
    }
}

if (-not $binSource) {
    Write-Error "Cannot locate ec2pass.exe. Please ensure the installer files or release build exist."
    exit 1
}
Write-Host "  Found binaries at: $binSource" -ForegroundColor Green

# 4. Stop any existing running ec2passd daemon
Write-Host "`n[3/5] Installing binaries and tools..." -ForegroundColor Gray
Get-Process -Name ec2passd, mpd, alpassd -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue

if (-not (Test-Path $InstallDir)) {
    New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
}

$filesToCopy = @("ec2pass.exe", "ec2passd.exe")
foreach ($f in $filesToCopy) {
    $src = Join-Path $binSource $f
    if (Test-Path $src) {
        Copy-Item -Path $src -Destination (Join-Path $InstallDir $f) -Force
        Write-Host "  Installed: $f" -ForegroundColor Green
    }
}

# Copy uninstall scripts and documentation if present
$auxFiles = @("uninstall.ps1", "Uninstall.bat", "MANUAL.md", "README.md")
foreach ($f in $auxFiles) {
    $auxSrc = Join-Path $scriptDir $f
    if (-not (Test-Path $auxSrc)) {
        $auxSrc = Join-Path (Get-Location) $f
    }
    if (Test-Path $auxSrc) {
        Copy-Item -Path $auxSrc -Destination (Join-Path $InstallDir $f) -Force
    }
}

# 5. Configure User/System PATH Environment Variable
Write-Host "`n[4/5] Configuring environment PATH..." -ForegroundColor Gray
try {
    $currentPath = [Environment]::GetEnvironmentVariable("Path", [EnvironmentVariableTarget]::User)
    if ($currentPath -split ";" -notcontains $InstallDir) {
        [Environment]::SetEnvironmentVariable("Path", "$currentPath;$InstallDir", [EnvironmentVariableTarget]::User)
        Write-Host "  Added $InstallDir to User PATH." -ForegroundColor Green
    }
} catch {
    Write-Warning "Could not update registry PATH automatically: $($_.Exception.Message). Please add '$InstallDir' to PATH manually if needed."
}

# 6. Verify Installation
Write-Host "`n[5/5] Installation verification..." -ForegroundColor Gray
Write-Host "InhausLab ec2pass installation complete!" -ForegroundColor Green
if ($needsRelogin) {
    Write-Host "Sign out and back in first so your Hyper-V access takes effect." -ForegroundColor Yellow
}
Write-Host "Commands available in new terminal sessions:"
Write-Host "  ec2pass version"
Write-Host "  ec2pass find"
Write-Host "  ec2pass launch al2023 -n my-win-vm"
