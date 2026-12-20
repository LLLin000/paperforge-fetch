<#
.SYNOPSIS
    Install PaperForge-fetch (and the native NSH widget on Windows) from GitHub Releases or local source.
.EXAMPLE
    .\scripts\install.ps1
.EXAMPLE
    .\scripts\install.ps1 -FromSource -InstallDir "$HOME\.local\bin"
.EXAMPLE
    .\scripts\install.ps1 -Version v0.1.1 -Repo LLLin000/paperforge-fetch
#>
[CmdletBinding()]
param(
    [string]$Version = "latest",
    [string]$Repo = "LLLin000/paperforge-fetch",
    [string]$InstallDir = $(Join-Path $HOME ".local\bin"),
    [switch]$FromSource,
    [switch]$NoWidget,
    [switch]$AddToPath
)

$ErrorActionPreference = "Stop"

New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$destFetch = Join-Path $InstallDir "paperforge-fetch.exe"
$destWidget = Join-Path $InstallDir "paperforge-widget.exe"

function Install-FromSource {
    $repoRoot = Split-Path -Parent $PSScriptRoot
    if (-not (Test-Path (Join-Path $repoRoot "Cargo.toml"))) {
        throw "Could not find Cargo.toml in $repoRoot. Run inside the Paperforge-fetch repository or omit -FromSource."
    }
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "Rust toolchain (cargo) not found on PATH. Install from https://rustup.rs first."
    }
    Write-Host "Building paperforge-fetch (release, --features browser) from $repoRoot ..." -ForegroundColor Cyan
    Push-Location $repoRoot
    try {
        cargo build --release --features browser
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
        Copy-Item -Force (Join-Path $repoRoot "target\release\paperforge-fetch.exe") $destFetch

        if (-not $NoWidget -and (Test-Path (Join-Path $repoRoot "nsh-widget\Cargo.toml"))) {
            Write-Host "Building paperforge-widget (release) ..." -ForegroundColor Cyan
            cargo build --release --manifest-path nsh-widget\Cargo.toml
            if ($LASTEXITCODE -ne 0) { throw "nsh-widget cargo build failed" }
            Copy-Item -Force (Join-Path $repoRoot "nsh-widget\target\release\paperforge-widget.exe") $destWidget
        }
    } finally {
        Pop-Location
    }
}

function Install-FromRelease {
    $apiUrl = if ($Version -eq "latest") {
        "https://api.github.com/repos/$Repo/releases/latest"
    } else {
        "https://api.github.com/repos/$Repo/releases/tags/$Version"
    }

    Write-Host "Checking GitHub release metadata ($apiUrl) ..." -ForegroundColor Cyan
    $headers = @{ "User-Agent" = "paperforge-fetch-installer" }
    $release = Invoke-RestMethod -Uri $apiUrl -Headers $headers
    $asset = $release.assets | Where-Object {
        $_.name -match "windows" -and ($_.name -match "\.zip$" -or $_.name -match "\.exe$")
    } | Select-Object -First 1

    if (-not $asset) {
        throw "No Windows release asset found in $Repo ($($release.tag_name)). Re-run with -FromSource to build locally."
    }

    $tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("paperforge-install-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
    try {
        $downloadPath = Join-Path $tmpDir $asset.name
        Write-Host "Downloading $($asset.name) ..." -ForegroundColor Cyan
        Invoke-WebRequest -Uri $asset.browser_download_url -OutFile $downloadPath -Headers $headers

        if ($asset.name -match "\.zip$") {
            $extractDir = Join-Path $tmpDir "extracted"
            Expand-Archive -Path $downloadPath -DestinationPath $extractDir -Force
            $fetchBin = Get-ChildItem -Path $extractDir -Recurse -Filter "paperforge-fetch.exe" | Select-Object -First 1
            if (-not $fetchBin) { throw "paperforge-fetch.exe not found inside archive" }
            Copy-Item -Force $fetchBin.FullName $destFetch

            if (-not $NoWidget) {
                $widgetBin = Get-ChildItem -Path $extractDir -Recurse -Filter "paperforge-widget.exe" | Select-Object -First 1
                if ($widgetBin) {
                    Copy-Item -Force $widgetBin.FullName $destWidget
                }
            }
        } else {
            Copy-Item -Force $downloadPath $destFetch
        }
    } finally {
        Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
    }
}

if ($FromSource) {
    Install-FromSource
} else {
    try {
        Install-FromRelease
    } catch {
        Write-Warning "Release download unavailable: $($_.Exception.Message)"
        $repoRoot = Split-Path -Parent $PSScriptRoot
        if (Test-Path (Join-Path $repoRoot "Cargo.toml")) {
            Write-Host "Falling back to local source build..." -ForegroundColor Yellow
            Install-FromSource
        } else {
            throw
        }
    }
}

Write-Host "Installed: $destFetch" -ForegroundColor Green
if (Test-Path $destWidget) {
    Write-Host "Installed: $destWidget" -ForegroundColor Green
}

& $destFetch --version

if ($AddToPath) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $segments = @($userPath -split ";" | Where-Object { $_ -ne "" })
    if ($segments -notcontains $InstallDir) {
        $newPath = (@($segments) + $InstallDir) -join ";"
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "Added $InstallDir to User PATH (restart your terminal to pick it up)." -ForegroundColor Green
    }
} elseif (($env:Path -split ";") -notcontains $InstallDir) {
    Write-Host "Tip: add '$InstallDir' to your PATH (or re-run with -AddToPath)." -ForegroundColor Yellow
}
