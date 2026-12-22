<#
.SYNOPSIS
    Builds a portable release of Underpass for Windows x64.

.DESCRIPTION
    1. Checks the toolchain against rust-version in Cargo.toml.
    2. Runs clippy with -D warnings in the release profile (NFR-44).
    3. Runs the test suite (live network tests stay #[ignore]d).
    4. Builds underpass.exe for x86_64-pc-windows-msvc with --locked (NFR-46),
       Control Flow Guard (NFR-38), and reproducibility flags (NFR-43):
       path remapping, /Brepro, and SOURCE_DATE_EPOCH from the commit.
       The version is that time as YYYY.M.D.HHMM in UTC.
    5. Optionally code-signs the binary with signtool (NFR-37).
    6. Stages underpass.exe and release documentation in
       dist\underpass-<version>-x86_64-pc-windows-msvc and writes the executable's
       SHA-256 to dist\SHA256SUMS (NFR-37).
    7. Builds the installer dist\underpass-<version>-setup.exe from
       installer\underpass.nsi when NSIS (makensis) is installed, signs it with
       the same certificate, and adds its SHA-256 to dist\SHA256SUMS (C-1).

.PARAMETER SkipChecks
    Skip clippy and tests (for a quick local release build).

.PARAMETER AllowDirty
    Build even if the working tree has uncommitted changes to tracked files.

.PARAMETER CertThumbprint
    SHA-1 thumbprint of a code-signing certificate in the user or machine
    store. When given, underpass.exe is signed before it is hashed.

.PARAMETER TimestampUrl
    RFC 3161 timestamp server used when signing.

.PARAMETER OutDir
    Where the portable release and the installer go. Default: .\dist

.PARAMETER SkipInstaller
    Do not build the installer, even when NSIS is installed.

.EXAMPLE
    .\build-release.ps1
.EXAMPLE
    .\build-release.ps1 -CertThumbprint 0123456789ABCDEF0123456789ABCDEF01234567
#>
[CmdletBinding()]
param(
    [switch]$SkipChecks,
    [switch]$AllowDirty,
    [string]$CertThumbprint,
    [string]$TimestampUrl = 'http://timestamp.digicert.com',
    [string]$OutDir = (Join-Path $PSScriptRoot 'dist'),
    [switch]$SkipInstaller
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$Target  = 'x86_64-pc-windows-msvc'
$Root    = $PSScriptRoot
$Package = 'underpass'

function Write-Step([string]$Message) {
    Write-Host "==> $Message" -ForegroundColor Cyan
}

function Invoke-Native {
    param([string]$Exe, [string[]]$Arguments)
    Write-Host "    $Exe $($Arguments -join ' ')" -ForegroundColor DarkGray
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Exe exited with code $LASTEXITCODE"
    }
}

function Invoke-Sign([string]$File) {
    $signtool = Get-Command signtool.exe -ErrorAction SilentlyContinue
    if (-not $signtool) {
        $signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\*\x64\signtool.exe" -ErrorAction SilentlyContinue |
            Sort-Object FullName -Descending | Select-Object -First 1
    }
    if (-not $signtool) { throw 'signtool.exe not found. Install the Windows SDK.' }
    $signtoolPath = if ($signtool -is [System.Management.Automation.CommandInfo]) { $signtool.Source } else { $signtool.FullName }

    Invoke-Native $signtoolPath @('sign', '/sha1', $CertThumbprint, '/fd', 'SHA256',
                                  '/tr', $TimestampUrl, '/td', 'SHA256', $File)
    Invoke-Native $signtoolPath @('verify', '/pa', $File)
}

Push-Location $Root
try {
    $OutDir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutDir)

    # --- Preconditions ------------------------------------------------------

    foreach ($tool in 'cargo', 'rustc', 'git') {
        if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
            throw "$tool was not found on PATH."
        }
    }

    $manifest = Get-Content (Join-Path $Root 'Cargo.toml') -Raw
    $minRust  = [regex]::Match($manifest, '(?m)^\s*rust-version\s*=\s*"([^"]+)"').Groups[1].Value

    $rustcLine = (& rustc -V)
    $rustcVer  = [regex]::Match($rustcLine, '\d+\.\d+(\.\d+)?').Value
    if ($minRust -and ([version]$rustcVer -lt [version]$minRust)) {
        throw "rustc $rustcVer is older than rust-version $minRust."
    }

    $installedTargets = & rustup target list --installed 2>$null
    if ($LASTEXITCODE -eq 0 -and $installedTargets -notcontains $Target) {
        throw "Target $Target is not installed. Run: rustup target add $Target"
    }

    $commit = (& git rev-parse HEAD).Trim()
    $dirty  = & git status --porcelain --untracked-files=no
    if ($dirty -and -not $AllowDirty) {
        throw "Working tree has uncommitted changes. Commit them or pass -AllowDirty.`n$($dirty -join "`n")"
    }

    # The program ships the licences of the crates it uses.
    & (Join-Path $Root 'third-party-licenses.ps1') -Check

    Write-Step "Underpass  ($rustcLine)  commit $($commit.Substring(0, 12))$(if ($dirty) { ' +dirty' })"

    # --- Reproducible, hardened build environment ---------------------------

    # Commit time, not wall-clock time, for anything that embeds a timestamp.
    # The version number comes from it too (crates/version). A dirty tree is
    # not reproducible anyway, so it gets the current time and its own version.
    $env:SOURCE_DATE_EPOCH = if ($dirty) {
        [DateTimeOffset]::UtcNow.ToUnixTimeSeconds()
    } else {
        (& git log -1 --format=%ct).Trim()
    }

    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    $sysroot   = (& rustc --print sysroot).Trim()

    $rustFlags = @(
        '-C', 'control-flow-guard',               # NFR-38: CFG
        '-C', 'link-arg=/Brepro',                 # NFR-43: deterministic PE timestamp
        "--remap-path-prefix=$Root=/build",       # NFR-43: no machine paths in the image
        "--remap-path-prefix=$cargoHome=/cargo",
        "--remap-path-prefix=$sysroot=/rustc"
    )
    # CARGO_ENCODED_RUSTFLAGS uses 0x1F as the separator, so paths with spaces survive.
    $env:CARGO_ENCODED_RUSTFLAGS = $rustFlags -join [char]0x1F
    Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue

    # Let the linker discard unused native globals and limit C inlining to functions marked inline.
    $env:CFLAGS_x86_64_pc_windows_msvc = '/GS /guard:cf /Brepro /Gw /Ob1'

    $cargoCommon = @('--locked', '--release', '--target', $Target)

    # --- Checks -------------------------------------------------------------

    if (-not $SkipChecks) {
        Write-Step 'clippy (release profile, warnings are errors)'
        Invoke-Native cargo (@('clippy', '--workspace', '--all-targets') + $cargoCommon + @('--', '-D', 'warnings'))

        Write-Step 'tests'
        Invoke-Native cargo (@('test', '--workspace') + $cargoCommon)
    }
    else {
        Write-Warning 'Skipping clippy and tests.'
    }

    # --- Build --------------------------------------------------------------

    Write-Step "build $Package for $Target"
    Invoke-Native cargo (@('build', '-p', $Package) + $cargoCommon)

    $exe = Join-Path $Root "target\$Target\release\underpass.exe"
    if (-not (Test-Path $exe)) { throw "Build finished but $exe is missing." }
    $version = (Get-Item $exe).VersionInfo.FileVersion
    if (-not $version) { throw "$exe has no version." }

    # --- Stage --------------------------------------------------------------

    $name    = "$Package-$version-$Target"
    $staging = Join-Path $OutDir $name
    if (Test-Path $staging) { Remove-Item $staging -Recurse -Force }
    New-Item -ItemType Directory -Path $staging -Force | Out-Null

    $stagedExe = Join-Path $staging "underpass.exe"
    Copy-Item $exe $stagedExe

    # --- Sign (optional) ----------------------------------------------------

    if ($CertThumbprint) {
        Write-Step 'code-sign'
        Invoke-Sign $stagedExe
    }
    else {
        Write-Warning 'No -CertThumbprint given: the binary is unsigned (NFR-37 requires signing for a public release).'
    }

    # --- Release documentation ----------------------------------------------

    foreach ($doc in 'LICENSE', 'LICENSE.txt', 'THIRD-PARTY-LICENSES.txt', 'README.md') {
        $p = Join-Path $Root $doc
        if (Test-Path $p) { Copy-Item $p $staging }
    }

    # --- Checksum -----------------------------------------------------------

    $hash = (Get-FileHash $stagedExe -Algorithm SHA256).Hash.ToLowerInvariant()
    $sum = "$hash  $name/underpass.exe"
    $sums = @($sum)

    # --- Installer ----------------------------------------------------------

    # The installer packs the staged (and signed) files, so it comes last.
    $setup = $null
    if (-not $SkipInstaller) {
        $makensis = Get-Command makensis.exe -ErrorAction SilentlyContinue
        $makensisPath = if ($makensis) { $makensis.Source } else {
            @("${env:ProgramFiles(x86)}\NSIS\makensis.exe", "$env:ProgramFiles\NSIS\makensis.exe") |
                Where-Object { Test-Path $_ } | Select-Object -First 1
        }
        if ($makensisPath) {
            Write-Step 'installer'
            $setupName = "$Package-$version-setup.exe"
            $setup = Join-Path $OutDir $setupName
            Invoke-Native $makensisPath @('/V2', "/DVERSION=$version", "/DSOURCE_DIR=$staging",
                                          "/DOUT_FILE=$setup", (Join-Path $Root 'installer\underpass.nsi'))
            if ($CertThumbprint) { Invoke-Sign $setup }
            $setupHash = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLowerInvariant()
            $sums += "$setupHash  $setupName"
        }
        else {
            Write-Warning 'makensis.exe not found: no installer was built. Install NSIS 3 (https://nsis.sourceforge.io) or pass -SkipInstaller.'
        }
    }

    $sumsFile = Join-Path $OutDir 'SHA256SUMS'
    # LF endings, no BOM, so `sha256sum -c` works on other machines.
    [System.IO.File]::WriteAllText($sumsFile, ($sums -join "`n") + "`n")

    # --- Summary ------------------------------------------------------------

    $sizeKb = [math]::Round((Get-Item $stagedExe).Length / 1KB)
    Write-Host ''
    Write-Host "Release $version built from $($commit.Substring(0, 12))" -ForegroundColor Green
    Write-Host "  exe   : $stagedExe ($sizeKb KiB)"
    if ($setup) { Write-Host "  setup : $setup" }
    Write-Host "  sums  : $sumsFile"
    foreach ($line in $sums) { Write-Host "          $line" }
}
finally {
    Pop-Location
}
