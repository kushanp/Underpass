<#
.SYNOPSIS
    Writes THIRD-PARTY-LICENSES.txt: the open-source work in underpass.exe.

.DESCRIPTION
    Lists every crate the Windows build of underpass uses, with the licence
    texts its package carries, and adds the files in res\licenses for what is
    not a crate, or carries no licence file. A crate offered under a choice of
    licences is used under the one that is not Apache or the Unlicense.

    Run it after changing dependencies. build-release.ps1 runs it with -Check.

.PARAMETER Check
    Write nothing, and fail if the file is out of date.
#>
[CmdletBinding()]
param([switch]$Check)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$file = Join-Path $PSScriptRoot 'THIRD-PARTY-LICENSES.txt'
# Crates whose package has no licence file: the text is in res\licenses.
$separate = @('boringtun')
$read = { param($path) [IO.File]::ReadAllText($path).Replace("`r`n", "`n").Trim() }

Push-Location $PSScriptRoot
try {
    $used = cargo tree -p underpass -e normal --target x86_64-pc-windows-msvc --prefix none --locked -f '{p}'
    if ($LASTEXITCODE) { throw 'cargo tree failed' }
    $used = $used | ForEach-Object { ($_ -split ' ')[0..1] -join ' ' } | Sort-Object -Unique
    $json = cargo metadata --format-version 1 --locked
    if ($LASTEXITCODE) { throw 'cargo metadata failed' }
    $packages = ($json | ConvertFrom-Json).packages |
        Where-Object { $_.source -and "$($_.name) v$($_.version)" -in $used } | Sort-Object name, version

    $texts = [ordered]@{}
    foreach ($p in $packages) {
        if ($p.name -in $separate) { continue }
        $all = @(Get-ChildItem (Split-Path $p.manifest_path) -File |
            Where-Object Name -match '^(licen[cs]e|copying|copyright|notice)' | Sort-Object Name)
        $own = @($all | Where-Object { $p.license -notmatch ' OR |/' -or $_.Name -notmatch 'apache|^copying' })
        if (-not $own) { throw "$($p.name) $($p.version) carries no licence text; add one to res\licenses." }
        foreach ($f in $own) {
            $text = & $read $f.FullName
            if (-not $texts.Contains($text)) { $texts[$text] = [Collections.Generic.List[string]]::new() }
            $name = "$($p.name) $($p.version)"
            if (-not $texts[$text].Contains($name)) { $texts[$text].Add($name) }
        }
    }

    $rule = '=' * 78
    $out = [Collections.Generic.List[string]]::new()
    $out.Add("Underpass includes the open-source work of others, listed here with its`nlicences. This file is written by third-party-licenses.ps1.")
    $out.Add("Rust crates:`n`n" + (($packages | ForEach-Object {
        "  $($_.name) $($_.version) ($($_.license))" + $(if ($_.repository) { "`n    $($_.repository)" })
    }) -join "`n"))
    foreach ($f in Get-ChildItem (Join-Path $PSScriptRoot 'res\licenses') -Filter *.txt | Sort-Object Name) {
        $out.Add("$rule`n`n" + (& $read $f.FullName))
    }
    foreach ($t in $texts.Keys) { $out.Add("$rule`n`n" + ($texts[$t] -join "`n") + "`n`n$t") }
    $new = ($out -join "`n`n") + "`n"

    if ($Check) {
        if (-not (Test-Path $file) -or ((& $read $file) -cne $new.Trim())) {
            throw 'THIRD-PARTY-LICENSES.txt is out of date. Run third-party-licenses.ps1.'
        }
    }
    else {
        [IO.File]::WriteAllText($file, $new)
        Write-Host "$(@($packages).Count) crates, $($texts.Count) licence texts, $([math]::Round($new.Length / 1KB)) KB"
    }
}
finally { Pop-Location }
