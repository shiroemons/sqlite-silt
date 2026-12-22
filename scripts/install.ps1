# Install the prebuilt `silt.exe` CLI (and `silt.dll` SQLite extension) on Windows (x64 / ARM64).
#
# Usage (PowerShell):
#   irm https://raw.githubusercontent.com/shiroemons/sqlite-silt/main/scripts/install.ps1 | iex
#
# Optional environment variables:
#   $env:SILT_VERSION        Release tag (e.g. v0.6.0) or "latest" (default: latest)
#   $env:SILT_INSTALL_DIR    Destination directory (default: $env:LOCALAPPDATA\silt\bin)
#   $env:SILT_NO_MODIFY_PATH Set to "1" to skip adding the install directory to User PATH
#   $env:SILT_REPO           GitHub repository (default: shiroemons/sqlite-silt)

$ErrorActionPreference = 'Stop'

$Repo = if ($env:SILT_REPO) { $env:SILT_REPO } else { 'shiroemons/sqlite-silt' }
$Version = if ($env:SILT_VERSION) { $env:SILT_VERSION } else { 'latest' }
$InstallDir = if ($env:SILT_INSTALL_DIR) {
    $env:SILT_INSTALL_DIR
} else {
    Join-Path $env:LOCALAPPDATA 'silt\bin'
}

$ArchRaw = try {
    [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString().ToLowerInvariant()
} catch {
    if ($env:PROCESSOR_ARCHITECTURE) { $env:PROCESSOR_ARCHITECTURE.ToLowerInvariant() } else { 'amd64' }
}

switch ($ArchRaw) {
    'arm64' { $Arch = 'arm64' }
    'x64'   { $Arch = 'amd64' }
    'amd64' { $Arch = 'amd64' }
    default {
        throw "Unsupported Windows architecture '$ArchRaw' (supported: amd64, arm64)."
    }
}

$Archive = "silt-windows-$Arch.zip"
if ($Version -eq 'latest') {
    $BaseUrl = "https://github.com/$Repo/releases/latest/download"
} else {
    $Tag = if ($Version.StartsWith('v')) { $Version } else { "v$Version" }
    $BaseUrl = "https://github.com/$Repo/releases/download/$Tag"
}

$TmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("silt-install-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $TmpDir | Out-Null

try {
    $ZipPath = Join-Path $TmpDir $Archive
    $ShaPath = Join-Path $TmpDir "$Archive.sha256"

    Write-Host "Downloading $Archive ($Version)..."
    Invoke-WebRequest -Uri "$BaseUrl/$Archive" -OutFile $ZipPath -UseBasicParsing
    Invoke-WebRequest -Uri "$BaseUrl/$Archive.sha256" -OutFile $ShaPath -UseBasicParsing

    Write-Host "Verifying SHA256 checksum..."
    $ExpectedHash = ((Get-Content -Path $ShaPath -Raw).Trim() -split '\s+')[0].ToLowerInvariant()
    $ActualHash = (Get-FileHash -Algorithm SHA256 -Path $ZipPath).Hash.ToLowerInvariant()
    if (-not $ExpectedHash -or $ExpectedHash -ne $ActualHash) {
        throw "SHA256 mismatch for $Archive (expected $ExpectedHash, got $ActualHash)."
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    Expand-Archive -Path $ZipPath -DestinationPath $InstallDir -Force

    $SiltExe = Join-Path $InstallDir 'silt.exe'
    Write-Host "Installed silt.exe to $SiltExe"

    if ($env:SILT_NO_MODIFY_PATH -ne '1') {
        $UserPath = [Environment]::GetEnvironmentVariable('Path', 'User')
        $Entries = @()
        if ($UserPath) {
            $Entries = $UserPath -split ';' | Where-Object { $_ -and $_.Trim() -ne '' }
        }
        $AlreadyPresent = $Entries | Where-Object { $_.TrimEnd('\') -ieq $InstallDir.TrimEnd('\') }
        if (-not $AlreadyPresent) {
            $NewUserPath = if ($UserPath) { "$UserPath;$InstallDir" } else { $InstallDir }
            [Environment]::SetEnvironmentVariable('Path', $NewUserPath, 'User')
            Write-Host "Added $InstallDir to your User PATH (restart new shells if needed)."
        }
        if (-not (($env:Path -split ';') | Where-Object { $_.TrimEnd('\') -ieq $InstallDir.TrimEnd('\') })) {
            $env:Path = "$InstallDir;$env:Path"
        }
    }

    & $SiltExe --version
} finally {
    Remove-Item -Recurse -Force -ErrorAction SilentlyContinue $TmpDir
}
