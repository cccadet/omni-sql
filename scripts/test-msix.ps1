# Installs, checks and removes the Store package for the current user, with
# what it does as an installed app: where it keeps data, MCP through the
# alias, and the import of an ordinary copy's data and passwords. Meant for a throwaway machine (CI, as administrator): it makes the
# machine trust a test certificate for as long as it runs.
#
#   ./scripts/test-msix.ps1 -Package target\package\store\omni-sql_0.31.0_x64-store.msix -Version 0.31.0
param(
    [Parameter(Mandatory)][string]$Package,
    [Parameter(Mandatory)][string]$Version
)
$ErrorActionPreference = "Stop"

function Assert($condition, $message) {
    if (-not $condition) { throw "FAILED: $message" }
    Write-Host "ok: $message"
}
function Wait-Until([scriptblock]$condition, [int]$seconds) {
    $end = (Get-Date).AddSeconds($seconds)
    while ((Get-Date) -lt $end) {
        if (& $condition) { return $true }
        Start-Sleep -Milliseconds 500
    }
    return [bool](& $condition)
}
# The id of the local analysis connection, which every copy makes for itself.
# From the database's bytes: the runner has no SQLite client.
function Get-ConnectionIds([string]$folder) {
    $text = foreach ($file in "omni-sql.db", "omni-sql.db-wal") {
        $path = Join-Path $folder $file
        if (-not (Test-Path $path)) { continue }
        try {
            $stream = [System.IO.File]::Open($path, "Open", "Read", "ReadWrite,Delete")
            try { $reader = [System.IO.StreamReader]::new($stream, [System.Text.Encoding]::Latin1); $reader.ReadToEnd() } finally { $stream.Dispose() }
        } catch [System.IO.IOException] { } # being imported right now
    }
    return @([regex]::Matches("$text", "conn-[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}") | ForEach-Object Value | Select-Object -Unique)
}
function Stop-Copy([string]$folder) {
    $running = Get-Process omni-sql -ErrorAction SilentlyContinue | Where-Object { $_.Path -and $_.Path.StartsWith($folder, [StringComparison]::OrdinalIgnoreCase) }
    $running | Stop-Process -Force
    $running | Wait-Process -Timeout 20 -ErrorAction SilentlyContinue
}
# `omni-sql mcp` through the alias, as an MCP client starts it.
function Invoke-Bridge([string]$request, [string]$command = "mcp") {
    $in = Join-Path $work "in.txt"; $out = Join-Path $work "out.txt"; $err = Join-Path $work "err.txt"
    [System.IO.File]::WriteAllText($in, $request)
    $p = Start-Process -FilePath $alias -ArgumentList $command -RedirectStandardInput $in -RedirectStandardOutput $out -RedirectStandardError $err -PassThru -NoNewWindow
    $null = $p.Handle # keeps the exit code readable
    if (-not $p.WaitForExit(30000)) { $p.Kill(); throw "omni-sql $command did not end" }
    return @{ Code = $p.ExitCode; Out = "$(Get-Content $out -Raw)"; Err = "$(Get-Content $err -Raw)" }
}

$signtool = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\10.*\x64\signtool.exe" |
    Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1
if (-not $signtool) { throw "signtool (Windows SDK) not found" }

$work = Join-Path ([System.IO.Path]::GetTempPath()) "omni-sql-msix-test"
Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $work | Out-Null

# ── the identity the package has
Add-Type -AssemblyName System.IO.Compression.FileSystem
$archive = [System.IO.Compression.ZipFile]::OpenRead((Resolve-Path $Package))
try {
    $reader = [System.IO.StreamReader]::new($archive.GetEntry("AppxManifest.xml").Open())
    $identity = ([xml]$reader.ReadToEnd()).Package.Identity
    $reader.Dispose()
} finally { $archive.Dispose() }
if (Get-AppxPackage -Name $identity.Name) { throw "$($identity.Name) is already installed for this user; run this on a clean machine" }

$appData = Join-Path $env:APPDATA "omni-sql"
$hadData = Test-Path $appData
$alias = Join-Path $env:LOCALAPPDATA "Microsoft\WindowsApps\omni-sql.exe"
$cert = $null; $trusted = $null; $installed = $null; $credential = $null
try {
    # A copy is signed: the package for the Store stays unsigned.
    $cert = New-SelfSignedCertificate -Type Custom -Subject $identity.Publisher -KeyUsage DigitalSignature -CertStoreLocation "Cert:\CurrentUser\My" `
        -NotAfter (Get-Date).AddDays(1) -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3", "2.5.29.19={text}")
    Export-Certificate -Cert $cert -FilePath (Join-Path $work "test.cer") | Out-Null
    $trusted = Import-Certificate -FilePath (Join-Path $work "test.cer") -CertStoreLocation "Cert:\LocalMachine\TrustedPeople"
    $signed = Join-Path $work "omni-sql.msix"
    Copy-Item $Package $signed
    & $signtool.FullName sign /fd SHA256 /sha1 $cert.Thumbprint $signed | Out-Host
    if ($LASTEXITCODE) { throw "signtool failed" }

    # ── an ordinary copy with data, as someone who already uses the app has
    $ordinary = Join-Path $work "ordinary"
    [System.IO.Compression.ZipFile]::ExtractToDirectory((Resolve-Path $Package), $ordinary)
    Start-Process (Join-Path $ordinary "omni-sql.exe")
    Assert (Wait-Until { (Get-ConnectionIds $appData).Count -gt 0 } 60) "an ordinary copy has a connection in %APPDATA%\omni-sql"
    Start-Sleep -Seconds 2
    Stop-Copy $ordinary
    $theirs = @(Get-ConnectionIds $appData)[0] # @(): one id alone comes back as text
    $credential = "connection:$theirs"
    & cmdkey "/generic:$credential.dev.omnisql" "/user:$credential" "/pass:package-test" | Out-Null
    Assert ($LASTEXITCODE -eq 0) "it has a saved password"
    $before = Get-ChildItem $appData -File -Filter "omni-sql.db*" | Get-FileHash | ForEach-Object { "$($_.Path) $($_.Hash)" }

    # ── installed
    Add-AppxPackage -Path $signed
    $installed = Get-AppxPackage -Name $identity.Name
    Assert $installed "the package installs"
    Assert ($installed.Version -eq $identity.Version) "it has version $($identity.Version)"
    foreach ($file in "omni-sql.exe", "omni-sql-sidecar.jar", "LICENSE.txt", "THIRD-PARTY-LICENSES.txt", "runtime\jre\bin\java.exe", "resources.pri") {
        Assert (Test-Path (Join-Path $installed.InstallLocation $file)) "$file installed"
    }
    $product = "$((Get-Item (Join-Path $installed.InstallLocation "omni-sql.exe")).VersionInfo.ProductVersion)".Trim()
    Assert ($product -eq $Version) "omni-sql.exe is $Version (got $product)"
    Assert (Wait-Until { [System.IO.Directory]::GetFiles((Split-Path $alias), "omni-sql.exe").Count -eq 1 } 10) "the omni-sql.exe alias exists"

    # ── closed: the bridge runs and says so
    $closed = Invoke-Bridge ""
    Assert ($closed.Code -eq 1 -and $closed.Err -match "omni-sql is not running") "omni-sql mcp runs through the alias (exit $($closed.Code): $($closed.Err.Trim()))"

    # ── open: data in the package's folder, and MCP answers
    $data = Join-Path $env:LOCALAPPDATA "Packages\$($installed.PackageFamilyName)\LocalState\omni-sql"
    Start-Process "shell:AppsFolder\$($installed.PackageFamilyName)!App"
    Assert (Wait-Until { Test-Path (Join-Path $data "omni-sql.db") } 60) "the database is in the package's folder"
    Assert (Wait-Until { Test-Path (Join-Path $data "mcp-endpoint.json") } 60) "the window opened and serves MCP"
    $request = '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"package-test","version":"1"}}}'
    $answer = Invoke-Bridge "$request`n"
    Assert ($answer.Code -eq 0 -and $answer.Out -match '"serverInfo"') "an MCP client reaches the window through the alias (exit $($answer.Code): $($answer.Err.Trim()))"

    # ── import: what the window's Import button does, then the next start
    Assert ("$theirs".StartsWith("conn-") -and (Get-ConnectionIds $data) -notcontains $theirs) "the ordinary copy's connection is not here before the import"
    Stop-Copy $installed.InstallLocation
    $import = Invoke-Bridge "" "import-installed"
    Assert ($import.Code -eq 0) "the ordinary copy's data is copied (exit $($import.Code): $($import.Err.Trim()))"
    Start-Process "shell:AppsFolder\$($installed.PackageFamilyName)!App"
    Assert (Wait-Until { (Get-ConnectionIds $data) -contains $theirs } 60) "its connection is in the package's database after the next start"
    Assert (Wait-Until { -not (Test-Path (Join-Path $data "import")) } 20) "the copied files are removed"
    Assert ("$(& cmdkey "/list:$credential.dev.omnisql.store")" -match [regex]::Escape($theirs)) "its password was copied to the package's own entry"
    $after = Get-ChildItem $appData -File -Filter "omni-sql.db*" | Get-FileHash | ForEach-Object { "$($_.Path) $($_.Hash)" }
    Assert ("$before" -eq "$after") "the ordinary copy's database did not change"

    # New files of a packaged app under %APPDATA% end up in LocalCache\Roaming.
    $hidden = Join-Path $env:LOCALAPPDATA "Packages\$($installed.PackageFamilyName)\LocalCache\Roaming\omni-sql"
    Assert (-not (Test-Path $hidden)) "nothing is written to %APPDATA%\omni-sql, the other versions' folder"
} finally {
    if ($credential) { foreach ($service in "dev.omnisql", "dev.omnisql.store") { & cmdkey "/delete:$credential.$service" | Out-Null } }
    if (Test-Path (Join-Path $work "ordinary")) { Stop-Copy (Join-Path $work "ordinary") }
    if (-not $hadData) { Remove-Item -Recurse -Force $appData -ErrorAction SilentlyContinue }
    $log = if ($installed) { Join-Path $env:LOCALAPPDATA "Packages\$($installed.PackageFamilyName)\LocalState\omni-sql\logs\omni-sql.log" }
    if ($log -and (Test-Path $log)) { Write-Host "── log"; Get-Content $log | Out-Host }
    if ($installed) {
        Get-Process omni-sql -ErrorAction SilentlyContinue | Where-Object { $_.Path -and $_.Path.StartsWith($installed.InstallLocation, [StringComparison]::OrdinalIgnoreCase) } | Stop-Process -Force
        Remove-AppxPackage -Package $installed.PackageFullName
    }
    if ($trusted) { Remove-Item "Cert:\LocalMachine\TrustedPeople\$($trusted.Thumbprint)" }
    if ($cert) { Remove-Item "Cert:\CurrentUser\My\$($cert.Thumbprint)" }
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
Assert (-not (Get-AppxPackage -Name $identity.Name)) "the package is removed"
Assert (Wait-Until { -not (Test-Path $data) } 20) "its data is removed with it"
Write-Host "Store package test passed"
