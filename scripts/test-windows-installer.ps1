# Installs, checks and uninstalls the Windows installer for the current user.
# Meant for a throwaway machine (CI): it changes %LOCALAPPDATA%\omni-sql, the
# Start menu and HKCU. With -PreviousSetup it first installs the previous
# (Tauri) app and updates over it as that app's updater does (/P /UPDATE).
#
#   ./scripts/test-windows-installer.ps1 -Setup target\package\out\omni-sql_0.30.0_x64-setup.exe -Version 0.30.0 `
#       -PreviousSetup omni-sql_0.28.0_x64-setup.exe
param(
    [Parameter(Mandatory)][string]$Setup,
    [Parameter(Mandatory)][string]$Version,
    [string]$PreviousSetup = ""
)
$ErrorActionPreference = "Stop"
$dir = Join-Path $env:LOCALAPPDATA "omni-sql"
$key = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\omni-sql"
# The previous app's data, imported by the first start; never touched.
$oldData = Join-Path $env:LOCALAPPDATA "dev.omnisql"
$marker = Join-Path $oldData "keep-me.txt"

function Assert($condition, $message) {
    if (-not $condition) { throw "FAILED: $message" }
    Write-Host "ok: $message"
}
function Invoke-Installer($path, [string[]]$arguments) {
    $p = Start-Process -FilePath $path -ArgumentList $arguments -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "$path $arguments exited with $($p.ExitCode)" }
}

if (Test-Path $key) { throw "omni-sql is already installed for this user; run this on a clean machine" }

if ($PreviousSetup) {
    Invoke-Installer $PreviousSetup @("/S")
    Assert (Test-Path (Join-Path $dir "resources")) "the previous app installed its resources"
    Assert (Test-Path (Join-Path $dir "app.exe")) "the previous app installed its executable"
    $old = (Get-ItemProperty $key).DisplayVersion
    Write-Host "previous version: $old"
    New-Item -ItemType Directory -Force $oldData | Out-Null
    Set-Content $marker "previous app data"
    Invoke-Installer $Setup @("/P", "/UPDATE")
} else {
    Invoke-Installer $Setup @("/S")
}

# ── installed
foreach ($file in "omni-sql.exe", "omni-sql-sidecar.jar", "LICENSE.txt", "THIRD-PARTY-LICENSES.txt", "uninstall.exe", "runtime\jre\bin\java.exe") {
    Assert (Test-Path (Join-Path $dir $file)) "$file installed"
}
Assert (-not (Test-Path (Join-Path $dir "resources"))) "no Tauri resources left"
Assert (-not (Test-Path (Join-Path $dir "app.exe"))) "the previous app's executable is gone"
Assert (-not (Test-Path (Join-Path $dir "duckdb.dll"))) "DuckDB is inside the executable"
# Code signing requires the same product name and version in every signed file.
foreach ($file in $Setup, (Join-Path $dir "omni-sql.exe")) {
    $info = (Get-Item $file).VersionInfo
    Assert ("$($info.ProductName)".Trim() -eq "omni-sql" -and "$($info.ProductVersion)".Trim() -eq $Version) "$(Split-Path -Leaf $file) says it is omni-sql $Version (got '$($info.ProductName)' '$($info.ProductVersion)')"
}
$reg = Get-ItemProperty $key
Assert ($reg.DisplayVersion -eq $Version) "uninstall entry shows $Version (got $($reg.DisplayVersion))"
Assert ($reg.UninstallString -eq "`"$dir\uninstall.exe`"") "UninstallString points to the folder"
Assert ($reg.QuietUninstallString -like "*uninstall.exe`" /S") "QuietUninstallString for WinGet"
Assert ($reg.Publisher -eq "omnisql") "Publisher as in the WinGet manifests (got $($reg.Publisher))"
$shortcut = Join-Path ([Environment]::GetFolderPath("Programs")) "omni-sql.lnk"
Assert (Test-Path $shortcut) "Start menu shortcut"
$target = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut).TargetPath
Assert ($target -eq (Join-Path $dir "omni-sql.exe")) "the shortcut opens the new executable"
if ($PreviousSetup) { Assert (Test-Path $marker) "the previous app's data is untouched" }

# ── it runs: `omni-sql mcp` loads the whole executable and reports that no
# window is running (instead of a missing DLL or a crash).
$out = Join-Path $env:TEMP "omni-sql-mcp-smoke.txt"
$empty = Join-Path $env:TEMP "omni-sql-mcp-stdin.txt"
Set-Content $empty "" -NoNewline
$p = Start-Process -FilePath (Join-Path $dir "omni-sql.exe") -ArgumentList "mcp" -RedirectStandardError $out -RedirectStandardInput $empty -Wait -PassThru -NoNewWindow
$stderr = Get-Content $out -Raw
Assert ($p.ExitCode -eq 1 -and $stderr -match "omni-sql mcp:") "omni-sql mcp starts and says the app is not running (exit $($p.ExitCode): $stderr)"
& (Join-Path $dir "runtime\jre\bin\java.exe") -version 2>&1 | Out-Host
Assert ($LASTEXITCODE -eq 0) "the bundled JRE runs"

# ── uninstalled; the user's data stays
$p = Start-Process -FilePath (Join-Path $dir "uninstall.exe") -ArgumentList "/S", "_?=$dir" -Wait -PassThru
Assert ($p.ExitCode -eq 0) "uninstaller exit code"
Remove-Item (Join-Path $dir "uninstall.exe") -ErrorAction SilentlyContinue
Assert (-not (Test-Path (Join-Path $dir "omni-sql.exe"))) "executable removed"
Assert (-not (Test-Path (Join-Path $dir "runtime"))) "JRE removed"
Assert (-not (Test-Path $key)) "uninstall entry removed"
Assert (-not (Test-Path $shortcut)) "Start menu shortcut removed"
if ($PreviousSetup) { Assert (Test-Path $marker) "the previous app's data survives the uninstall" }
Write-Host "installer test passed"
