# Packages a release build for Windows: the NSIS installer and the portable
# zip, with the JDBC sidecar jar and the pinned Temurin JRE.
#
#   cargo dist                                   # target\release\omni-sql.exe, DuckDB inside
#   ./scripts/package-windows.ps1 -Version 0.30.0
#
# Output (target\package\out): omni-sql_<version>_x64-setup.exe and
# omni-sql_<version>_x64-portable.zip. Signing for the updater is done by the
# release workflow. Needs NSIS 3 (makensis) and Java 21 (to build the jar).
param(
    [Parameter(Mandatory)][string]$Version,
    [string]$Exe = "",
    [string]$OutDir = ""
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
if (-not $Exe) {
    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root "target" }
    $Exe = Join-Path $targetDir "release\omni-sql.exe"
}
if (-not $OutDir) { $OutDir = Join-Path $root "target\package\out" }

if ($Version -notmatch '^(\d+)\.(\d+)\.(\d+)(?:-beta\.(\d+))?$') { throw "Version must be X.Y.Z or X.Y.Z-beta.N (got $Version)" }
$numeric = "$($Matches[1]).$($Matches[2]).$($Matches[3]).$(if ($Matches[4]) { $Matches[4] } else { 0 })"
if (-not (Test-Path $Exe)) { throw "${Exe} not found: build it with 'cargo dist' first" }
$cargoVersion = (Select-String -Path (Join-Path $root "Cargo.toml") -Pattern '^version = "(.+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
if ($cargoVersion -ne $Version) { throw "Cargo.toml has version $cargoVersion, not ${Version}: the app would report the wrong version" }

$work = Join-Path $root "target\package"
$stage = Join-Path $work "stage"
$cache = Join-Path $work "cache"
Remove-Item -Recurse -Force $stage, $OutDir -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $stage, $cache, $OutDir | Out-Null

# ── the app, its icon and license
Copy-Item $Exe (Join-Path $stage "omni-sql.exe")
Copy-Item (Join-Path $root "apps\omni-sql\assets\omni-sql.ico") (Join-Path $stage "omni-sql.ico")
Copy-Item (Join-Path $root "LICENSE") (Join-Path $stage "LICENSE.txt")
& (Join-Path $PSScriptRoot "third-party-licenses.ps1") -Out (Join-Path $stage "THIRD-PARTY-LICENSES.txt")
if (Test-Path (Join-Path (Split-Path $Exe) "duckdb.dll")) {
    Write-Warning "duckdb.dll is beside $Exe; release builds should have DuckDB inside (cargo dist)."
}

# ── JDBC sidecar
Push-Location (Join-Path $root "services\jvm-sidecar")
try { & .\gradlew.bat --no-daemon -q jar; if ($LASTEXITCODE) { throw "gradlew jar failed" } } finally { Pop-Location }
$jars = @(Get-ChildItem (Join-Path $root "services\jvm-sidecar\build\libs") -Filter "omni-sql-sidecar*.jar")
if ($jars.Count -ne 1) { throw "expected one sidecar jar, found $($jars.Count)" }
Copy-Item $jars[0].FullName (Join-Path $stage "omni-sql-sidecar.jar")

# ── JRE: pinned download, checked, without distrusted roots
$jre = Get-Content (Join-Path $root "distribution\windows\jre.json") -Raw | ConvertFrom-Json
$zip = Join-Path $cache $jre.file
if (-not (Test-Path $zip) -or (Get-FileHash $zip -Algorithm SHA256).Hash -ne $jre.sha256.ToUpper()) {
    Write-Host "downloading $($jre.file)"
    Invoke-WebRequest -Uri $jre.url -OutFile $zip -UseBasicParsing
}
$hash = (Get-FileHash $zip -Algorithm SHA256).Hash
if ($hash -ne $jre.sha256.ToUpper()) { Remove-Item $zip; throw "SHA-256 mismatch for $($jre.file): expected $($jre.sha256), got $hash" }
$extract = Join-Path $work "jre-extract"
Remove-Item -Recurse -Force $extract -ErrorAction SilentlyContinue
Expand-Archive $zip $extract
$jreHome = @(Get-ChildItem $extract -Directory)[0].FullName
if (-not (Test-Path (Join-Path $jreHome "bin\java.exe"))) { throw "the JRE archive has no bin\java.exe" }
$jreDir = Join-Path $stage "runtime\jre"
New-Item -ItemType Directory -Force (Split-Path $jreDir) | Out-Null
Move-Item $jreHome $jreDir

# Trust anchors removed from the bundled JRE per the OpenJDK advisories the
# previous app followed (eMudhra; Comodo AAA Certificate Services).
$keytool = Join-Path $jreDir "bin\keytool.exe"
$distrusted = @('\bO=eMudhra\b', '^CN=AAA Certificate Services, O=Comodo CA Limited\b')
function Get-DistrustedAliases {
    $listing = & $keytool "-J-Duser.language=en" -list -v -cacerts -storepass changeit 2>&1
    if ($LASTEXITCODE) { throw "keytool -list failed: $listing" }
    $aliases = @(); $alias = $null
    foreach ($line in $listing) {
        if ($line -match '^Alias name: (.*)$') { $alias = $Matches[1]; continue }
        if ($line -match '^Owner: (.*)$' -and $alias) {
            $owner = $Matches[1]
            if ($distrusted | Where-Object { $owner -match $_ }) { $aliases += $alias }
            $alias = $null
        }
    }
    return $aliases
}
foreach ($alias in Get-DistrustedAliases) {
    & $keytool "-J-Duser.language=en" -delete -alias $alias -cacerts -storepass changeit | Out-Null
    if ($LASTEXITCODE) { throw "keytool could not remove $alias" }
    Write-Host "removed distrusted JRE root: $alias"
}
if (@(Get-DistrustedAliases).Count) { throw "distrusted roots remain in the bundled JRE" }

# ── installer
$makensis = (Get-Command makensis -ErrorAction SilentlyContinue).Source
if (-not $makensis) {
    $makensis = @("${env:ProgramFiles(x86)}\NSIS\makensis.exe", "$env:ProgramFiles\NSIS\makensis.exe") | Where-Object { Test-Path $_ } | Select-Object -First 1
}
if (-not $makensis) { throw "makensis (NSIS 3) not found" }
$setup = Join-Path $OutDir "omni-sql_${Version}_x64-setup.exe"
& $makensis -V2 "/DVERSION=$Version" "/DVERSION_NUMERIC=$numeric" "/DSTAGE=$stage" "/DOUTFILE=$setup" (Join-Path $root "distribution\windows\omni-sql.nsi")
if ($LASTEXITCODE) { throw "makensis failed" }

# ── portable zip: the same files and a .portable marker (updates open the release page)
$portableRoot = Join-Path $work "portable"
$portable = Join-Path $portableRoot "omni-sql"
Remove-Item -Recurse -Force $portableRoot -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $portable | Out-Null
foreach ($item in "omni-sql.exe", "omni-sql-sidecar.jar", "LICENSE.txt", "THIRD-PARTY-LICENSES.txt", "runtime") { Copy-Item -Recurse (Join-Path $stage $item) $portable }
New-Item -ItemType File (Join-Path $portable ".portable") | Out-Null
$archive = Join-Path $OutDir "omni-sql_${Version}_x64-portable.zip"
Compress-Archive -Path $portable -DestinationPath $archive -CompressionLevel Optimal

Get-ChildItem $OutDir | ForEach-Object { "{0}  {1:N1} MB" -f $_.Name, ($_.Length / 1MB) }
