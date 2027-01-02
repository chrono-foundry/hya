# hya release installer for Windows: download, verify SHA256SUMS, install into one prefix.
# Mirrors scripts/hya-install.sh: release asset naming and download URLs.
[CmdletBinding()]
param(
    [string]$Prefix,
    [string]$Version,
    [switch]$Force
)

$ErrorActionPreference = 'Stop'

function Die([string]$Message) {
    throw "hya-install: $Message"
}

function Download-File([string]$Url, [string]$OutFile) {
    try {
        Invoke-WebRequest -Uri $Url -OutFile $OutFile -UseBasicParsing -ErrorAction Stop
    } catch {
        Die "could not download $Url"
    }
}

$repo = $env:HYA_REPO
if (-not $repo) { $repo = 'chrono-foundry/hya' }
$releases = $env:HYA_RELEASES_URL
if (-not $releases) { $releases = "https://github.com/$repo/releases" }
$releases = $releases.TrimEnd('/')

$target = 'x86_64-pc-windows-msvc'
if ($env:PROCESSOR_ARCHITECTURE -and $env:PROCESSOR_ARCHITECTURE -ne 'AMD64') {
    Die "no hya release for Windows on $env:PROCESSOR_ARCHITECTURE (x86_64 is published)"
}
if (-not (Get-Command tar -ErrorAction SilentlyContinue)) {
    Die 'tar is required to extract the release (bsdtar ships with Windows 10 and later)'
}

if (-not $Prefix) { $Prefix = $env:HYA_INSTALL_DIR }
if (-not $Prefix) {
    if (-not $env:USERPROFILE) { Die 'USERPROFILE is not set; pass -Prefix' }
    $Prefix = Join-Path $env:USERPROFILE '.local'
}
$Prefix = $Prefix.TrimEnd('\', '/')
if (-not $Prefix) { Die 'the install prefix cannot be empty' }

if (-not $Version) { $Version = $env:HYA_VERSION }
if ($Version) {
    $Version = $Version.Trim()
    if ($Version.StartsWith('v')) { $Version = $Version.Substring(1) }
    if (-not $Version) { Die '-Version needs a value' }
}

$installedExe = Join-Path $Prefix 'bin\hya.exe'

$tmp = Join-Path $env:TEMP ("hya-install." + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $tmp -Force | Out-Null
try {
    if ($Version) {
        $sumsUrl = "$releases/download/v$Version/SHA256SUMS"
        $label = "v$Version"
    } else {
        $sumsUrl = "$releases/latest/download/SHA256SUMS"
        $label = 'latest'
    }
    $sumsFile = Join-Path $tmp 'SHA256SUMS'
    Download-File $sumsUrl $sumsFile

    $wanted = "hya-$Version-$target.tar.xz"
    $archive = $null
    $expected = $null
    foreach ($line in Get-Content -LiteralPath $sumsFile) {
        if (-not $line.Trim()) { continue }
        $parts = $line.Trim() -split '\s+'
        if ($parts.Count -lt 2) { continue }
        $name = $parts[1] -replace '^\*', '' -replace '^\./', ''
        if ($Version) {
            if ($name -eq $wanted) { $archive = $name; $expected = $parts[0] }
        } elseif ($name -match '^hya-([0-9][^/]*)-x86_64-pc-windows-msvc\.tar\.xz$') {
            $archive = $name; $expected = $parts[0]
        }
    }
    if (-not $archive) { Die "hya release $label has no archive for $target" }
    $release = $archive.Substring(4)
    $release = $release.Substring(0, $release.Length - "-$target.tar.xz".Length)

    if (-not $Force -and (Test-Path -LiteralPath $installedExe)) {
        $installedOut = $null
        try { $installedOut = (& $installedExe --version 2>$null | Select-Object -First 1) } catch { $installedOut = $null }
        if ($installedOut) {
            $installedVersion = (($installedOut.Trim() -split '\s+')[-1]).TrimStart('v')
            if ($installedVersion -eq $release) {
                Write-Host "hya $release is already installed in $Prefix (pass -Force to reinstall)"
                return
            }
        }
    }

    Write-Host "Downloading hya $release for $target"
    $archiveFile = Join-Path $tmp $archive
    Download-File "$releases/download/v$release/$archive" $archiveFile

    $actual = (Get-FileHash -LiteralPath $archiveFile -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected.ToLowerInvariant()) {
        Die "checksum mismatch for $archive`: expected $expected, got $actual"
    }

    $extractDir = Join-Path $tmp 'extract'
    New-Item -ItemType Directory -Path $extractDir -Force | Out-Null
    & tar -xzf $archiveFile -C $extractDir
    if ($LASTEXITCODE -ne 0) { Die "failed to extract $archive" }

    $packageDir = Join-Path $extractDir "hya-$release-$target"
    if (-not (Test-Path -LiteralPath (Join-Path $packageDir 'bin\hya.exe'))) {
        if (Test-Path -LiteralPath (Join-Path $extractDir 'bin\hya.exe')) {
            $packageDir = $extractDir
        } else {
            Die "$archive has no bin\hya.exe (expected hya-$release-$target\bin\hya.exe)"
        }
    }

    New-Item -ItemType Directory -Path $Prefix -Force | Out-Null
    Copy-Item -Path (Join-Path $packageDir '*') -Destination $Prefix -Recurse -Force

    $binDir = Join-Path $Prefix 'bin'
    $userPath = [Environment]::GetEnvironmentVariable('PATH', 'User')
    $binKey = $binDir.TrimEnd('\').ToLowerInvariant()
    $present = $false
    if ($userPath) {
        foreach ($entry in ($userPath -split ';')) {
            if ($entry.Trim().TrimEnd('\').ToLowerInvariant() -eq $binKey) { $present = $true }
        }
    }
    if (-not $present) {
        $newUserPath = $binDir
        if ($userPath) { $newUserPath = "$userPath;$binDir" }
        [Environment]::SetEnvironmentVariable('PATH', $newUserPath, 'User')
        Write-Host "Added $binDir to your user PATH"
    }
    $sessionEntries = ($env:PATH -split ';') | ForEach-Object { $_.Trim().TrimEnd('\').ToLowerInvariant() }
    if ($sessionEntries -notcontains $binKey) { $env:PATH = "$binDir;$env:PATH" }

    $versionOut = & $installedExe --version
    if ($versionOut) { $versionOut | ForEach-Object { Write-Host $_ } }
    Write-Host "Installed hya $release to $Prefix"
} finally {
    if (Test-Path -LiteralPath $tmp) {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}
