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
    $arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
    $tagArg = if (-not [string]::IsNullOrWhiteSpace($Version)) { " --tag v$($Version.TrimStart('v'))" } else { '' }
    [Console]::Error.WriteLine("Error: no prebuilt release archive is available for Windows architecture '$arch' (only x86_64 is prebuilt).")
    [Console]::Error.WriteLine('')
    [Console]::Error.WriteLine('Build and install from source (requires Rust from https://rustup.rs):')
    [Console]::Error.WriteLine("  cargo install --git https://github.com/$Repo$tagArg --locked gworkspace-mcp")
    throw "Unsupported architecture: only Windows x86_64 has prebuilt archives (got '$arch')."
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
    $latestUrl = "https://github.com/$Repo/releases/latest"
    $headers = @{
        'User-Agent' = 'gworkspace-mcp-installer'
    }
    $iwrError = @()
    $response = Invoke-WebRequest -Uri $latestUrl -Method Head -Headers $headers -MaximumRedirection 0 -UseBasicParsing -ErrorAction SilentlyContinue -ErrorVariable iwrError
    $location = $null
    if ($null -ne $response -and $null -ne $response.Headers) {
        if ($response.Headers -is [System.Collections.IDictionary]) {
            if ($response.Headers.Contains('Location')) {
                $location = @($response.Headers['Location'])[0]
            }
        } elseif ($null -ne $response.Headers.PSObject.Properties['Location'] -and $null -ne $response.Headers.Location) {
            $location = $response.Headers.Location.ToString()
        }
    }
    if ([string]::IsNullOrWhiteSpace($location) -and $iwrError.Count -gt 0) {
        $errEx = $iwrError[0].Exception
        if ($null -ne $errEx -and $null -ne $errEx.PSObject.Properties['Response'] -and $null -ne $errEx.Response) {
            $errHeaders = $errEx.Response.Headers
            if ($null -ne $errHeaders) {
                if ($null -ne $errHeaders.PSObject.Properties['Location'] -and $null -ne $errHeaders.Location) {
                    $location = $errHeaders.Location.ToString()
                } elseif ($errHeaders -is [System.Collections.Specialized.NameValueCollection]) {
                    $location = $errHeaders['Location']
                }
            }
        }
    }
    $tag = $null
    if (-not [string]::IsNullOrWhiteSpace($location) -and $location -match '.*/tag/([^/?#]+)') {
        $tag = $Matches[1]
    }
    $cleanVersion = if ($null -ne $tag) { $tag.TrimStart('v') } else { $null }
    if ([string]::IsNullOrWhiteSpace($cleanVersion)) {
        throw "Could not determine latest release tag from $latestUrl"
    }
    $tag = "v$cleanVersion"
}

$archive = "gworkspace-mcp-$cleanVersion-$target.zip"
$baseUrl = "https://github.com/$Repo/releases/download/$tag"
$releasePage = "https://github.com/$Repo/releases/tag/$tag"

$tempDir = Join-Path ([System.IO.Path]::GetTempPath()) ('gworkspace-mcp-install-' + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $tempDir | Out-Null

try {
    $archivePath = Join-Path $tempDir $archive
    $sumsPath = Join-Path $tempDir 'SHA256SUMS'

    Write-Host "Downloading $archive ($tag)..."
    try {
        Invoke-WebRequest -Uri "$baseUrl/$archive" -OutFile $archivePath -UseBasicParsing
    } catch {
        [Console]::Error.WriteLine("Error: release $tag has no prebuilt archive for this platform ($target), or it could not be downloaded.")
        [Console]::Error.WriteLine("  Expected file: $archive")
        [Console]::Error.WriteLine("  Release page:  $releasePage")
        [Console]::Error.WriteLine('')
        [Console]::Error.WriteLine('Alternatives:')
        [Console]::Error.WriteLine('  - Build and install from source (requires Rust from https://rustup.rs):')
        [Console]::Error.WriteLine("      cargo install --git https://github.com/$Repo --tag $tag --locked gworkspace-mcp")
        [Console]::Error.WriteLine('  - Install a different release that includes your platform:')
        [Console]::Error.WriteLine("      `$env:VERSION = '<x.y.z>'; irm https://raw.githubusercontent.com/$Repo/main/scripts/install.ps1 | iex")
        throw
    }

    try {
        Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS" -OutFile $sumsPath -UseBasicParsing
    } catch {
        [Console]::Error.WriteLine("Error: release $tag has no SHA256SUMS file; refusing to install an unverified binary.")
        [Console]::Error.WriteLine("  Release page: $releasePage")
        throw
    }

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
    Write-Host "  1. Create a Desktop OAuth client in Google Cloud: https://github.com/$Repo/blob/main/docs/SETUP-GOOGLE.md"
    Write-Host '  2. Set GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET (or save credentials.json in your config dir).'
    Write-Host '  3. Authorize your account:'
    Write-Host '       gworkspace-mcp auth'
} finally {
    if (Test-Path -Path $tempDir) {
        Remove-Item -Path $tempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
