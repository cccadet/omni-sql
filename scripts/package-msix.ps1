# Packages the files that package-windows.ps1 staged as an MSIX for the
# Microsoft Store.
#
#   ./scripts/package-windows.ps1 -Version 1.0.0
#   ./scripts/package-msix.ps1 -Version 1.0.0
#
# Output (target\package\store): omni-sql_<version>_x64-store.msix, unsigned:
# Microsoft signs it when the Store publishes it, and Windows does not install
# it before that. The identity comes from distribution\msix\store.json; while
# that is empty the package gets a test identity, which the Store refuses.
# Needs the Windows SDK (makeappx, makepri).
param(
    [Parameter(Mandatory)][string]$Version,
    [string]$Stage = "",
    [string]$OutDir = ""
)
$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
$work = Join-Path $root "target\package"
if (-not $Stage) { $Stage = Join-Path $work "stage" }
if (-not $OutDir) { $OutDir = Join-Path $work "store" }

if ($Version -notmatch '^(\d+)\.(\d+)\.(\d+)(?:-beta\.\d+)?$') { throw "Version must be X.Y.Z or X.Y.Z-beta.N (got $Version)" }
# The Store refuses a version that starts with 0 and keeps the fourth number
# for itself.
if ([int]$Matches[1] -eq 0) { throw "The Store refuses a version that starts with 0 (got $Version)" }
$packageVersion = "$($Matches[1]).$($Matches[2]).$($Matches[3]).0"

$files = "omni-sql.exe", "omni-sql-sidecar.jar", "LICENSE.txt", "THIRD-PARTY-LICENSES.txt", "runtime"
foreach ($file in $files) {
    if (-not (Test-Path (Join-Path $Stage $file))) { throw "$file is not in ${Stage}: run package-windows.ps1 first" }
}

function Find-SdkTool($name) {
    $found = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\bin\10.*\x64\$name" -ErrorAction SilentlyContinue |
        Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1
    if (-not $found) { throw "$name (Windows SDK) not found" }
    return $found.FullName
}
$makeappx = Find-SdkTool "makeappx.exe"
$makepri = Find-SdkTool "makepri.exe"

$package = Join-Path $work "msix"
$index = Join-Path $work "msix-resources"
Remove-Item -Recurse -Force $package, $index, $OutDir -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force $package, (Join-Path $index "Assets"), $OutDir | Out-Null

# ── manifest
$store = Get-Content (Join-Path $root "distribution\msix\store.json") -Raw | ConvertFrom-Json
$identity = @($store.identityName, $store.publisher, $store.publisherDisplayName)
$given = @($identity | Where-Object { $_ }).Count
if ($given -eq 0) {
    Write-Warning "distribution\msix\store.json is empty: this package has a test identity and cannot go to the Store."
    $identity = @("omni-sql.test", "CN=omni-sql test", "omni-sql test")
} elseif ($given -ne 3) { throw "distribution\msix\store.json needs identityName, publisher and publisherDisplayName" }
$manifest = Get-Content (Join-Path $root "distribution\msix\AppxManifest.xml") -Raw
$fields = @{ IDENTITY_NAME = $identity[0]; PUBLISHER = $identity[1]; PUBLISHER_DISPLAY_NAME = $identity[2]; VERSION = $packageVersion }
foreach ($field in $fields.GetEnumerator()) {
    $manifest = $manifest.Replace("{$($field.Key)}", [System.Security.SecurityElement]::Escape($field.Value))
}
Set-Content (Join-Path $index "AppxManifest.xml") $manifest -Encoding utf8NoBOM

# ── icons, from the app's own: the image of the exact size, or the largest scaled
Add-Type -AssemblyName System.Drawing
$ico = [System.IO.File]::ReadAllBytes((Join-Path $root "apps\omni-sql\assets\omni-sql.ico"))
$images = @{}
for ($i = 0; $i -lt [BitConverter]::ToUInt16($ico, 4); $i++) {
    $entry = 6 + 16 * $i
    $size = if ($ico[$entry]) { [int]$ico[$entry] } else { 256 }
    $stream = [System.IO.MemoryStream]::new($ico, [int][BitConverter]::ToUInt32($ico, $entry + 12), [int][BitConverter]::ToUInt32($ico, $entry + 8))
    $images[$size] = [System.Drawing.Image]::FromStream($stream)
}
function Save-Icon([string]$name, [int]$canvas, [int]$icon) {
    $bitmap = [System.Drawing.Bitmap]::new($canvas, $canvas)
    $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
    $graphics.InterpolationMode = "HighQualityBicubic"
    $graphics.PixelOffsetMode = "HighQuality"
    $image = if ($images[$icon]) { $images[$icon] } else { $images[256] }
    $margin = [int](($canvas - $icon) / 2)
    $graphics.DrawImage($image, $margin, $margin, $icon, $icon)
    $graphics.Dispose()
    $bitmap.Save((Join-Path $index "Assets\$name.png"), [System.Drawing.Imaging.ImageFormat]::Png)
    $bitmap.Dispose()
}
foreach ($scale in 100, 200) {
    $n = $scale / 100
    Save-Icon "StoreLogo.scale-$scale" (50 * $n) (50 * $n)
    Save-Icon "Square44x44Logo.scale-$scale" (44 * $n) (44 * $n)
    Save-Icon "Square150x150Logo.scale-$scale" (150 * $n) (96 * $n)
}
# Without the "unplated" ones the taskbar puts the icon on a colored square.
foreach ($size in 16, 24, 32, 48, 256) {
    foreach ($form in "", "_altform-unplated", "_altform-lightunplated") { Save-Icon "Square44x44Logo.targetsize-$size$form" $size $size }
}

# ── index of the icons, made apart so it does not list the JRE's files
$config = Join-Path $work "priconfig.xml"
& $makepri createconfig /cf $config /dq en-US /o | Out-Null
if ($LASTEXITCODE) { throw "makepri createconfig failed" }
# One index, not one for each scale: those are for bundles.
[xml]$settings = Get-Content $config -Raw
$settings.resources.RemoveChild($settings.resources.packaging) | Out-Null
$settings.Save($config)
& $makepri new /pr $index /cf $config /mn (Join-Path $index "AppxManifest.xml") /of (Join-Path $package "resources.pri") /o | Out-Null
if ($LASTEXITCODE) { throw "makepri new failed" }

# ── package
foreach ($file in $files) { Copy-Item -Recurse (Join-Path $Stage $file) $package }
Copy-Item -Recurse (Join-Path $index "Assets") $package
Copy-Item (Join-Path $index "AppxManifest.xml") $package
$msix = Join-Path $OutDir "omni-sql_${Version}_x64-store.msix"
$log = & $makeappx pack /d $package /p $msix /o
if ($LASTEXITCODE) { $log | Select-Object -Last 20 | Out-Host; throw "makeappx failed" }
"{0}  {1:N1} MB, version {2}, identity {3}" -f (Split-Path -Leaf $msix), ((Get-Item $msix).Length / 1MB), $packageVersion, $identity[0]
