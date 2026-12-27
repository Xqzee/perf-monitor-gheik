#Requires -Version 5.1
<#
.SYNOPSIS
    Prepares the perf-monitor project: checks the Rust toolchain and installs the
    latest PresentMon release into .\bin\PresentMon.exe.

.DESCRIPTION
    The script looks up the newest release on
    https://github.com/GameTechDev/PresentMon/releases/latest and picks the
    best available asset:
      1. a real .zip archive (extracted, PresentMon.exe is copied out of it);
      2. a standalone PresentMon x64 executable (PresentMon 2.x ships the console
         application itself under the name PresentMon-<version>-x64.exe);
      3. an .msi package (extracted with an administrative install).
    The result is verified by running "PresentMon.exe --help".

.PARAMETER Force
    Re-download PresentMon even if bin\PresentMon.exe already exists.

.PARAMETER Dest
    Target directory for PresentMon.exe. Defaults to <script dir>\bin.

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install.ps1
.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\install.ps1 -Force
#>
[CmdletBinding()]
param(
    [switch]$Force,
    [string]$Dest
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
try {
    [Net.ServicePointManager]::SecurityProtocol =
        [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
} catch { }

$ApiUrl      = 'https://api.github.com/repos/GameTechDev/PresentMon/releases/latest'
$ReleasesUrl = 'https://github.com/GameTechDev/PresentMon/releases/latest'
$UserAgent   = 'perf-monitor-install-script'

function Write-Step([string]$Message) { Write-Host "[install] $Message" -ForegroundColor Cyan }
function Write-Ok([string]$Message)   { Write-Host "[  ok   ] $Message" -ForegroundColor Green }
function Write-Warn2([string]$Message) { Write-Host "[ warn  ] $Message" -ForegroundColor Yellow }
function Fail([string]$Message) {
    Write-Host "[ fail  ] $Message" -ForegroundColor Red
    exit 1
}

# ---------------------------------------------------------------------------
# 1. Rust toolchain
# ---------------------------------------------------------------------------
$cargoCmd = Get-Command cargo -ErrorAction SilentlyContinue
if (-not $cargoCmd) {
    Fail 'cargo was not found in PATH. Install Rust (https://rustup.rs), open a new terminal and run install.ps1 again.'
}
$cargoVersion = (& cargo --version 2>&1 | Out-String).Trim()
if ($LASTEXITCODE -ne 0) {
    Fail "cargo is present at $($cargoCmd.Source) but 'cargo --version' failed: $cargoVersion"
}
Write-Ok "cargo: $cargoVersion ($($cargoCmd.Source))"

# ---------------------------------------------------------------------------
# 2. Paths
# ---------------------------------------------------------------------------
$ProjectRoot = $PSScriptRoot
if (-not $ProjectRoot) { $ProjectRoot = Split-Path -Parent $MyInvocation.MyCommand.Path }
if (-not $Dest) { $Dest = Join-Path $ProjectRoot 'bin' }
$TargetExe = Join-Path $Dest 'PresentMon.exe'
$VersionFile = Join-Path $Dest 'PresentMon.version.txt'

function Get-PresentMonVersion {
    param([string]$ExePath)
    if (-not (Test-Path -LiteralPath $ExePath)) { return $null }
    $item = Get-Item -LiteralPath $ExePath
    if ($item.Length -lt 50000) { return $null }
    # Cheap PE check ("MZ" magic)
    $fs = [System.IO.File]::OpenRead($ExePath)
    try {
        $b0 = $fs.ReadByte(); $b1 = $fs.ReadByte()
    } finally { $fs.Dispose() }
    if ($b0 -ne 0x4D -or $b1 -ne 0x5A) { return $null }

    $outFile = [System.IO.Path]::GetTempFileName()
    $errFile = [System.IO.Path]::GetTempFileName()
    try {
        $p = Start-Process -FilePath $ExePath -ArgumentList '--help' -NoNewWindow -PassThru -Wait `
            -RedirectStandardOutput $outFile -RedirectStandardError $errFile
        $text = ((Get-Content -LiteralPath $outFile -Raw -ErrorAction SilentlyContinue) + "`n" +
                 (Get-Content -LiteralPath $errFile -Raw -ErrorAction SilentlyContinue))
        if ($text -match 'PresentMon\s+v?(\d+\.\d+(?:\.\d+)?)') { return $Matches[1] }
        if ($text -match 'Capture Target Options|Usage:\s+PresentMon') { return 'unknown' }
    } catch {
    } finally {
        Remove-Item -LiteralPath $outFile, $errFile -Force -ErrorAction SilentlyContinue
    }
    return $null
}

New-Item -ItemType Directory -Force -Path $Dest | Out-Null

if ((Test-Path -LiteralPath $TargetExe) -and (-not $Force)) {
    $existing = Get-PresentMonVersion -ExePath $TargetExe
    if ($existing) {
        Write-Ok "PresentMon is already installed: $TargetExe (version $existing). Use -Force to re-download."
        exit 0
    }
    Write-Warn2 "Existing $TargetExe looks broken, re-downloading."
}

# ---------------------------------------------------------------------------
# 3. Resolve the latest release
# ---------------------------------------------------------------------------
Write-Step 'Resolving the latest PresentMon release...'
$release = $null
try {
    $release = Invoke-RestMethod -Uri $ApiUrl -Headers @{ 'User-Agent' = $UserAgent; 'Accept' = 'application/vnd.github+json' } -TimeoutSec 30
} catch {
    Write-Warn2 "GitHub API is not reachable ($($_.Exception.Message)); falling back to the releases/latest redirect."
}

$tag = $null
$assets = @()
if ($release -and $release.tag_name) {
    $tag = [string]$release.tag_name
    $assets = @($release.assets)
} else {
    $resp = Invoke-WebRequest -Uri $ReleasesUrl -UseBasicParsing -MaximumRedirection 5 -Headers @{ 'User-Agent' = $UserAgent } -TimeoutSec 30
    $finalUrl = $null
    try { $finalUrl = $resp.BaseResponse.ResponseUri.AbsoluteUri } catch { }
    if (-not $finalUrl) { try { $finalUrl = $resp.BaseResponse.RequestMessage.RequestUri.AbsoluteUri } catch { } }
    if ($finalUrl -and $finalUrl -match '/releases/tag/([^/?#]+)') {
        $tag = $Matches[1]
    } else {
        Fail "Unable to determine the latest PresentMon release (final URL: $finalUrl)."
    }
}
if (-not $tag) { Fail 'Unable to determine the latest PresentMon release tag.' }
$verNoV = $tag.TrimStart('v', 'V')
Write-Step "Latest release: $tag"

# ---------------------------------------------------------------------------
# 4. Pick an asset
# ---------------------------------------------------------------------------
$zipAsset = $assets |
    Where-Object { $_.name -match '\.zip$' -and $_.name -notmatch 'symbol' } |
    Sort-Object @{ Expression = { if ($_.name -match '(x64|amd64|win64|64)') { 0 } else { 1 } } }, name |
    Select-Object -First 1

$exeAsset = $assets |
    Where-Object { $_.name -match '\.exe$' -and $_.name -notmatch 'symbol' -and $_.name -match 'PresentMon' } |
    Sort-Object @{ Expression = { if ($_.name -match '(x64|amd64|win64|64)') { 0 } elseif ($_.name -match '(x86|win32|32)') { 2 } else { 1 } } }, name |
    Select-Object -First 1

$msiAsset = $assets |
    Where-Object { $_.name -match '\.msi$' -and $_.name -notmatch 'symbol' } |
    Sort-Object name |
    Select-Object -First 1

# Fallback when the API was unavailable: probe well-known asset names.
if (-not $zipAsset -and -not $exeAsset -and -not $msiAsset) {
    $base = "https://github.com/GameTechDev/PresentMon/releases/download/$tag"
    $candidates = @(
        "PresentMon-$verNoV-x64.exe",
        "PresentMon-$verNoV.zip",
        "PresentMon-v$verNoV.zip",
        "PresentMon64-$verNoV.exe",
        "PresentMon64-$verNoV.exe"
    ) | Select-Object -Unique
    foreach ($c in $candidates) {
        $u = "$base/$c"
        try {
            $h = Invoke-WebRequest -Uri $u -Method Head -UseBasicParsing -MaximumRedirection 5 -Headers @{ 'User-Agent' = $UserAgent } -TimeoutSec 30
            if ($h.StatusCode -eq 200) {
                if ($c -match '\.zip$') { $zipAsset = [pscustomobject]@{ name = $c; browser_download_url = $u } }
                else { $exeAsset = [pscustomobject]@{ name = $c; browser_download_url = $u } }
                break
            }
        } catch { }
    }
}

if (-not $zipAsset -and -not $exeAsset -and -not $msiAsset) {
    Fail "No suitable PresentMon asset was found in release $tag."
}

# ---------------------------------------------------------------------------
# 5. Download / extract
# ---------------------------------------------------------------------------
function Save-Url {
    param([string]$Url, [string]$OutFile)
    for ($attempt = 1; $attempt -le 3; $attempt++) {
        try {
            Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing -MaximumRedirection 5 `
                -Headers @{ 'User-Agent' = $UserAgent } -TimeoutSec 180
            if ((Test-Path -LiteralPath $OutFile) -and ((Get-Item -LiteralPath $OutFile).Length -gt 0)) { return }
            throw 'downloaded file is empty'
        } catch {
            if ($attempt -eq 3) { throw }
            Write-Warn2 "Download attempt $attempt failed ($($_.Exception.Message)); retrying..."
            Start-Sleep -Seconds (2 * $attempt)
        }
    }
}

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ('presentmon-' + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force -Path $tmp | Out-Null
$staging = Join-Path $tmp 'PresentMon.exe'
$sourceAsset = $null
$sourceUrl = $null
$mode = $null

try {
    if ($exeAsset) {
        # PresentMon 2.x ships the standalone console binary directly as an .exe
        # asset. Prefer it: no extraction step, smallest download.
        $mode = 'standalone-exe'
        $sourceAsset = $exeAsset.name
        $sourceUrl = $exeAsset.browser_download_url
        $dl = Join-Path $tmp $exeAsset.name
        Write-Step "Downloading $($exeAsset.name) ($([math]::Round($exeAsset.size / 1KB, 0)) KB)..."
        Save-Url -Url $exeAsset.browser_download_url -OutFile $dl
        Copy-Item -LiteralPath $dl -Destination $staging -Force
    } elseif ($zipAsset) {
        $mode = 'zip'
        $sourceAsset = $zipAsset.name
        $sourceUrl = $zipAsset.browser_download_url
        $dl = Join-Path $tmp $zipAsset.name
        Write-Step "Downloading $($zipAsset.name)..."
        Save-Url -Url $zipAsset.browser_download_url -OutFile $dl
        $extract = Join-Path $tmp 'extract'
        New-Item -ItemType Directory -Force -Path $extract | Out-Null
        Expand-Archive -LiteralPath $dl -DestinationPath $extract -Force
        $found = Get-ChildItem -LiteralPath $extract -Recurse -File -Filter 'PresentMon*.exe' |
            Where-Object { $_.Name -notmatch '32' } | Select-Object -First 1
        if (-not $found) {
            $found = Get-ChildItem -LiteralPath $extract -Recurse -File -Filter 'PresentMon*.exe' | Select-Object -First 1
        }
        if (-not $found) {
            $found = Get-ChildItem -LiteralPath $extract -Recurse -File -Filter '*PresentMon*.exe' | Select-Object -First 1
        }
        if (-not $found) { throw "No PresentMon*.exe was found inside $($zipAsset.name)." }
        Write-Step "Extracting $($found.Name) from archive..."
        Copy-Item -LiteralPath $found.FullName -Destination $staging -Force
    } else {
        $mode = 'msi'
        $sourceAsset = $msiAsset.name
        $sourceUrl = $msiAsset.browser_download_url
        $dl = Join-Path $tmp $msiAsset.name
        Write-Step "Downloading $($msiAsset.name)..."
        Save-Url -Url $msiAsset.browser_download_url -OutFile $dl
        $extract = Join-Path $tmp 'msi'
        New-Item -ItemType Directory -Force -Path $extract | Out-Null
        Write-Step 'Extracting MSI (administrative install)...'
        $msiLog = Join-Path $tmp 'msi.log'
        $p = Start-Process -FilePath 'msiexec.exe' -ArgumentList @('/a', "`"$dl`"", '/qn', "TARGETDIR=`"$extract`"", '/L*v', "`"$msiLog`"") -Wait -PassThru
        if ($p.ExitCode -ne 0) { throw "msiexec failed with exit code $($p.ExitCode) (see $msiLog)." }
        $found = Get-ChildItem -LiteralPath $extract -Recurse -File -Filter 'PresentMon*.exe' |
            Where-Object { $_.Name -notmatch '32' } | Select-Object -First 1
        if (-not $found) { $found = Get-ChildItem -LiteralPath $extract -Recurse -File -Filter '*PresentMon*.exe' | Select-Object -First 1 }
        if (-not $found) { throw "No PresentMon*.exe was found inside $($msiAsset.name)." }
        Copy-Item -LiteralPath $found.FullName -Destination $staging -Force
    }

    $installedVersion = Get-PresentMonVersion -ExePath $staging
    if (-not $installedVersion) {
        throw 'The downloaded file did not pass verification (PresentMon.exe --help produced no PresentMon banner).'
    }

    if (Test-Path -LiteralPath $TargetExe) { Remove-Item -LiteralPath $TargetExe -Force }
    Copy-Item -LiteralPath $staging -Destination $TargetExe -Force
    $finalVersion = Get-PresentMonVersion -ExePath $TargetExe
    if (-not $finalVersion) { throw "Installed file $TargetExe failed verification." }

    @(
        "version=$finalVersion"
        "release=$tag"
        "asset=$sourceAsset"
        "mode=$mode"
        "url=$sourceUrl"
        "installed=$(Get-Date -Format o)"
    ) | Set-Content -LiteralPath $VersionFile -Encoding ASCII

    $sizeKb = [math]::Round((Get-Item -LiteralPath $TargetExe).Length / 1KB, 0)
    Write-Ok "PresentMon $finalVersion installed: $TargetExe ($sizeKb KB, source: $sourceAsset, mode: $mode)"
    Write-Host ''
    Write-Host 'Next steps:' -ForegroundColor White
    Write-Host '  cargo build --release'
    Write-Host '  .\target\release\perf_monitor.exe'
    Write-Host ''
    Write-Host 'Tip: run the overlay from an elevated terminal (or add your user to the' -ForegroundColor DarkGray
    Write-Host '"Performance Log Users" group) so PresentMon sees every process.' -ForegroundColor DarkGray
    exit 0
} catch {
    Fail $_.Exception.Message
} finally {
    Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
}
