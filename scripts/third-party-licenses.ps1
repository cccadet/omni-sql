# Writes the licenses of everything the package contains besides
# omni-sql itself: the Rust crates (read from Cargo's local copy of each one)
# and standard library, the C++ libraries inside DuckDB and the libraries
# inside the JDBC sidecar.
# The Java runtime brings its own in runtime\jre\legal.
#
#   ./scripts/third-party-licenses.ps1 -Out THIRD-PARTY-LICENSES.txt
#
# It fails when a crate has neither a license file nor a license with a
# standard text in distribution\licenses, so nothing is left out silently.
# CI runs it too, so that a dependency does not stop a release.
param([Parameter(Mandatory)][string]$Out, [string]$Target = "x86_64-pc-windows-msvc")
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$texts = Join-Path $root "distribution\licenses"

# ── the crates linked into omni-sql.exe
# Through a file: PowerShell would decode the UTF-8 of a pipe with the console's code page.
$metadataFile = New-TemporaryFile
try {
    $cargo = Start-Process cargo -NoNewWindow -Wait -PassThru -WorkingDirectory $root -RedirectStandardOutput $metadataFile.FullName -ArgumentList `
        "metadata --locked --format-version 1 --filter-platform $Target --features omni-sql-app/bundled-duckdb"
    if ($cargo.ExitCode) { throw "cargo metadata failed" }
    $metadata = Get-Content $metadataFile -Raw -Encoding utf8 | ConvertFrom-Json -AsHashtable
} finally { Remove-Item $metadataFile }
$packages = @{}; foreach ($p in $metadata.packages) { $packages[$p.id] = $p }
$nodes = @{}; foreach ($n in $metadata.resolve.nodes) { $nodes[$n.id] = $n }
$seen = [System.Collections.Generic.HashSet[string]]::new()
$queue = [System.Collections.Generic.Queue[string]]::new()
$queue.Enqueue(($metadata.packages | Where-Object { $_.name -eq "omni-sql-app" }).id)
while ($queue.Count) {
    $id = $queue.Dequeue()
    if (-not $seen.Add($id)) { continue }
    foreach ($dep in $nodes[$id].deps) {
        # Neither build scripts' nor tests' dependencies are in the executable.
        if ($dep.dep_kinds | Where-Object { $null -eq $_.kind }) { $queue.Enqueue($dep.pkg) }
    }
}

$index = [System.Collections.Generic.List[string]]::new()
$users = [ordered]@{}   # license text → who it covers
function Add-Text([string]$text, [string]$user) {
    $text = ($text -replace "`r`n", "`n").Trim([char[]]"`n")
    if (-not $text.Trim()) { throw "empty license text for $user" }
    if (-not $users.Contains($text)) { $users[$text] = [System.Collections.Generic.List[string]]::new() }
    if (-not $users[$text].Contains($user)) { $users[$text].Add($user) }
}

# Ours are the workspace members; oracledb is a patched copy in vendor\.
$own = [System.Collections.Generic.HashSet[string]]::new([string[]]$metadata.workspace_members)
$crates = @($seen | Where-Object { -not $own.Contains($_) } | ForEach-Object { $packages[$_] } | Sort-Object { $_.name }, { $_.version })
foreach ($crate in $crates) {
    $name = "$($crate.name) $($crate.version)"
    $license = if ($crate.license) { $crate.license } else { "see its license file" }
    $index.Add("$name | $license | $(if ($crate.repository) { $crate.repository } else { "https://crates.io/crates/$($crate.name)" })")
    $dir = Split-Path $crate.manifest_path
    # In subfolders too: C libraries that a crate brings along.
    $files = @(Get-ChildItem $dir -Recurse -File | Where-Object {
        $_.Name -match '^(licen[sc]e|copying|notice|copyright|unlicense)' -and $_.Extension -notin ".rs", ".c", ".h", ".py", ".go", ".json", ".toml", ".html", ".yml", ".sh", ".svg", ".png"
    } | Sort-Object FullName)
    foreach ($file in $files) { Add-Text (Get-Content $file.FullName -Raw -Encoding utf8) $name }
    # Its own license, and not only one of something it brings along.
    if (-not ($files | Where-Object { $_.DirectoryName -eq $dir -and $_.BaseName -match '^(licen[sc]e|copying|unlicense)([-_.]?(mit|apache|bsd|isc|zlib|boost|bsl|upl|unlicense|0bsd|cc0|mpl|unicode).*)?$' })) {
        $standard = switch -Regex ($crate.license) { 'Apache-2\.0' { "Apache-2.0"; break } '\bMIT\b' { "MIT"; break } }
        if ($standard) {
            $authors = if ($crate.authors) { " (authors: $($crate.authors -join ', '))" } else { "" }
            Add-Text (Get-Content (Join-Path $texts "$standard.txt") -Raw -Encoding utf8) "$name$authors"
        } elseif (-not $files) { throw "$name ($license) has no license file and no standard text in $texts" }
    }
}
if ($crates | Where-Object { $_.name -eq "aws-lc-sys" }) {
    # Its sources point to a license file that the crate leaves out.
    $index.Add("Jitter Entropy library (in aws-lc-sys) | BSD-3-Clause | https://github.com/smuellerDD/jitterentropy-library")
    Add-Text (Get-Content (Join-Path $texts "jitterentropy.txt") -Raw -Encoding utf8) "Jitter Entropy library (in aws-lc-sys)"
}
if ($crates.Count -lt 100) { throw "only $($crates.Count) crates found" }

# ── the Rust standard library, from the toolchain that builds the app
$sysroot = & rustc --print sysroot
if ($LASTEXITCODE) { throw "rustc --print sysroot failed" }
$notices = Get-Content (Join-Path $sysroot "share\doc\rust\COPYRIGHT-library.html") -Raw -Encoding utf8
$notices = [System.Net.WebUtility]::HtmlDecode(($notices -replace '(?s)<head>.*?</head>' -replace '<[^>]+>')) -replace '(\r?\n[ \t]*){3,}', "`n`n"
$index.Add("Rust standard library | MIT OR Apache-2.0 | https://github.com/rust-lang/rust")
Add-Text $notices "Rust standard library"

# ── inside DuckDB: its crate has the sources without their license files
# (copied from third_party\ of DuckDB v2.0.0; check them when it is updated).
$duckdb = $crates | Where-Object { $_.name -eq "libduckdb-sys" }
if ($duckdb.version -notlike "1.20000.*") { throw "libduckdb-sys is $($duckdb.version): update distribution\licenses\duckdb and this check" }
foreach ($file in Get-ChildItem (Join-Path $texts "duckdb") -Filter *.txt | Sort-Object Name) {
    if ($file.BaseName -eq "source-headers") { Add-Text (Get-Content $file.FullName -Raw -Encoding utf8) "DuckDB: notices inside its source files"; continue }
    $name = if ($file.BaseName -eq "duckdb") { "DuckDB" } else { "$($file.BaseName) (in DuckDB)" }
    $index.Add("$name | see below | https://github.com/duckdb/duckdb")
    Add-Text (Get-Content $file.FullName -Raw -Encoding utf8) $name
}
$apache = Get-Content (Join-Path $texts "Apache-2.0.txt") -Raw -Encoding utf8
$index.Add("Apache Thrift (in DuckDB) | Apache-2.0 | https://github.com/apache/thrift")
Add-Text $apache "Apache Thrift (in DuckDB; Copyright The Apache Software Foundation)"

# ── inside omni-sql-sidecar.jar
$index.Add("Kotlin standard library (in omni-sql-sidecar.jar) | Apache-2.0 | https://github.com/JetBrains/kotlin")
Add-Text $apache "Kotlin standard library (Copyright JetBrains s.r.o. and Kotlin Programming Language contributors)"
$index.Add("JetBrains annotations (in omni-sql-sidecar.jar) | Apache-2.0 | https://github.com/JetBrains/java-annotations")
Add-Text $apache "JetBrains annotations (Copyright JetBrains s.r.o.)"
$index.Add("JSON-java, org.json (in omni-sql-sidecar.jar) | Public Domain | https://github.com/stleary/JSON-java")

$rule = "=" * 78
$lines = [System.Collections.Generic.List[string]]::new()
$lines.Add("omni-sql is distributed under the MIT license (LICENSE.txt). It contains, or")
$lines.Add("was built with, the software listed here, each under its own license. The source code")
$lines.Add("of each one is at the address beside its name. The Java runtime's licenses are")
$lines.Add("in runtime\jre\legal.")
$lines.Add("")
$lines.AddRange($index)
foreach ($text in $users.Keys) {
    $lines.Add(""); $lines.Add($rule)
    foreach ($user in $users[$text]) { $lines.Add($user) }
    $lines.Add($rule); $lines.Add(""); $lines.Add($text)
}
[System.IO.File]::WriteAllText([System.IO.Path]::GetFullPath($Out, (Get-Location).Path), (($lines -join "`n") + "`n").Replace("`n", "`r`n"))
Write-Host "$($crates.Count) crates, $($users.Count) license texts -> $Out"
