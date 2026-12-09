[CmdletBinding()]
param(
    [string]$Version = $env:VERSION,
    [string]$Repo = $env:REPO,
    [string]$InstallDir = $env:INSTALL_DIR,
    [switch]$AddToPath
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

if ([string]::IsNullOrWhiteSpace($Repo)) {
    $Repo = 'Wagustin/gworkspace-mcp'
}
if ([string]::IsNullOrWhiteSpace($InstallDir)) {
    $InstallDir = Join-Path $env:LOCALAPPDATA 'Programs\gworkspace-mcp'
}

if ($env:PROCESSOR_ARCHITECTURE -ne 'AMD64' -and $env:PROCESSOR_ARCHITEW6432 -ne 'AMD64') {
    throw 'Unsupported architecture: only Windows x86_64 is supported.'
}

$target = 'x86_64-pc-windows-msvc'
$binName = 'gworkspace-mcp.exe'

try {
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch {
}

if (-not [string]::IsNullOrWhiteSpace($Version)) {
    $cleanVersion = $Version.TrimStart('v')
    $tag = "v$cleanVersion"
} else {
    $apiUrl = "https://api.github.com/repos/$Repo/releases/latest"
    $headers = @{
        'Accept'     = 'application/vnd.github+json'
        'User-Agent' = 'gworkspace-mcp-installer'
    }
    $response = Invoke-WebRequest -Uri $apiUrl -Headers $headers -UseBasicParsing
    $release = $response.Content | ConvertFrom-Json
    $tag = $release.tag_name
    if ([string]::IsNullOrWhiteSpace($tag)) {
        throw "Could not determine latest release tag from $apiUrl"
    }
    $cleanVersion = $tag.TrimStart('v')
}

$archive = "gworkspace-mcp-$cleanVersion-$target.zip"
$baseUrl = "https://github.com/$Repo/releases/download/$tag"

$tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ('gworkspace-mcp-install-' + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $tempDir | Out-Null

try {
    $archivePath = Join-Path $tempDir $archive
    $sumsPath = Join-Path $tempDir 'SHA256SUMS'

    Write-Host "Downloading $archive ($tag)..."
    Invoke-WebRequest -Uri "$baseUrl/$archive" -OutFile $archivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS" -OutFile $sumsPath -UseBasicParsing

    $expected = $null
    foreach ($line in Get-Content -Path $sumsPath) {
        if ($line -match '^\s*([0-9a-fA-F]{64})\s+\*?(.+?)\s*$') {
            if ($Matches[2] -eq $archive) {
                $expected = $Matches[1].ToLowerInvariant()
                break
            }
        }
    }
    if (-not $expected) {
        throw "$archive not found in SHA256SUMS"
    }

    $actual = (Get-FileHash -Path $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "Checksum mismatch for ${archive}: expected $expected, got $actual"
    }

    $extractDir = Join-Path $tempDir 'extract'
    Expand-Archive -Path $archivePath -DestinationPath $extractDir -Force

    $srcBin = Join-Path $extractDir $binName
    if (-not (Test-Path -Path $srcBin -PathType Leaf)) {
        throw "$binName not found in archive"
    }

    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    $destBin = Join-Path $InstallDir $binName
    Copy-Item -Path $srcBin -Destination $destBin -Force

    Write-Host "Installed $binName to $destBin"

    $normalizedInstallDir = $InstallDir.TrimEnd('\')
    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    $userEntries = @()
    if (-not [string]::IsNullOrWhiteSpace($userPath)) {
        $userEntries = @($userPath -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
    }
    $inUserPath = $false
    foreach ($entry in $userEntries) {
        if ($entry.TrimEnd('\') -ieq $normalizedInstallDir) {
            $inUserPath = $true
            break
        }
    }

    if ($AddToPath) {
        if (-not $inUserPath) {
            $updatedUserPath = if ([string]::IsNullOrWhiteSpace($userPath)) {
                $InstallDir
            } else {
                "$userPath;$InstallDir"
            }
            [Environment]::SetEnvironmentVariable('Path', $updatedUserPath, 'User')
            Write-Host "Added $InstallDir to your user PATH."
        }
        $sessionEntries = @($env:Path -split ';' | Where-Object { -not [string]::IsNullOrWhiteSpace($_) })
        $inSessionPath = $false
        foreach ($entry in $sessionEntries) {
            if ($entry.TrimEnd('\') -ieq $normalizedInstallDir) {
                $inSessionPath = $true
                break
            }
        }
        if (-not $inSessionPath) {
            $env:Path = "$env:Path;$InstallDir"
        }
    } elseif (-not $inUserPath) {
        Write-Warning "$InstallDir is not on your user PATH. Re-run with -AddToPath or add it manually to your PATH."
    }

    Write-Host ''
    Write-Host 'Next steps:'
    Write-Host '  1. Create a Desktop OAuth client in Google Cloud (see docs/SETUP-GOOGLE.md).'
    Write-Host '  2. Set GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET (or save credentials.json in your config dir).'
    Write-Host '  3. Authorize your account:'
    Write-Host '       gworkspace-mcp auth'
} finally {
    if (Test-Path -Path $tempDir) {
        Remove-Item -Path $tempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
