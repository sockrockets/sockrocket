# Pack the Windows GUI into a ZIP with branded exe + icon assets.
#
# Usage (PowerShell):
#   .\tools\windows_package.ps1 -Binary path\to\sockrocket.exe -Version 0.1.0 -Out path\to\sockrocket-windows-x86_64.zip
param(
    [Parameter(Mandatory = $true)][string]$Binary,
    [Parameter(Mandatory = $true)][string]$Version,
    [Parameter(Mandatory = $true)][string]$Out
)

$ErrorActionPreference = "Stop"

if (-not (Test-Path -LiteralPath $Binary -PathType Leaf) -or (Get-Item -LiteralPath $Binary).Length -eq 0) {
    throw "Binary not found: $Binary"
}

$Root = Resolve-Path (Join-Path $PSScriptRoot "..")
$Assets = Join-Path $Root "crates\sockrocket-gui\assets"
$Ico = Join-Path $Assets "icon.ico"
$Png512 = Join-Path $Assets "icon-512.png"

$Stage = Join-Path ([System.IO.Path]::GetTempPath()) ("sockrocket-win-" + [guid]::NewGuid().ToString("N"))
$Pkg = Join-Path $Stage "Sockrocket"
New-Item -ItemType Directory -Path $Pkg -Force | Out-Null

try {
    Copy-Item -LiteralPath $Binary -Destination (Join-Path $Pkg "Sockrocket.exe")
    # Bundle the exact embedded driver next to the app for read-only install folders.
    Copy-Item -LiteralPath (Join-Path $Root "crates\sockrocket-core\resources\wintun\wintun_amd64.dll") -Destination (Join-Path $Pkg "wintun.dll")
    Copy-Item -LiteralPath $Ico -Destination (Join-Path $Pkg "Sockrocket.ico")
    Copy-Item -LiteralPath $Png512 -Destination (Join-Path $Pkg "Sockrocket.png")
    Copy-Item -LiteralPath (Join-Path $Root "LICENSE") -Destination $Pkg
    Copy-Item -Path (Join-Path $Assets "fonts\LICENSE-*.txt") -Destination $Pkg

    @"
Sockrocket $Version (Windows x86_64)
====================================

1. Extract this ZIP anywhere.
2. Double-click Sockrocket.exe (icon is embedded in the executable).
3. Optional: right-click Sockrocket.exe → Create shortcut → pin to taskbar/Start.
   You can also set a custom shortcut icon to Sockrocket.ico.

TUN requests administrator approval when needed. The WinTun library is bundled.
Settings are in %APPDATA%\sockrocket. Keep gui-state.yaml private, as it can
contain subscription and node credentials.

Default listeners:
  SOCKS5  127.0.0.1:1080
  HTTP    127.0.0.1:1087

Docs: https://github.com/sockrockets/sockrocket
"@ | Set-Content -Path (Join-Path $Pkg "README.txt") -Encoding UTF8

    $OutDir = Split-Path -Parent $Out
    if ($OutDir -and -not (Test-Path $OutDir)) {
        New-Item -ItemType Directory -Path $OutDir -Force | Out-Null
    }
    if (Test-Path -LiteralPath $Out -PathType Leaf) { Remove-Item -LiteralPath $Out -Force }

    Compress-Archive -LiteralPath $Pkg -DestinationPath $Out -CompressionLevel Optimal
    $Zip = [System.IO.Compression.ZipFile]::OpenRead((Resolve-Path -LiteralPath $Out).Path)
    try {
        foreach ($Name in @("Sockrocket.exe", "wintun.dll", "Sockrocket.ico", "Sockrocket.png", "README.txt", "LICENSE")) {
            $Entry = $Zip.GetEntry("Sockrocket/$Name")
            if ($null -eq $Entry) { $Entry = $Zip.GetEntry("Sockrocket\$Name") }
            if ($null -eq $Entry -or $Entry.Length -eq 0) { throw "Missing package file: $Name" }
        }
    }
    finally {
        $Zip.Dispose()
    }
    Write-Host "Built: $Out"
}
finally {
    if (Test-Path $Stage) {
        Remove-Item $Stage -Recurse -Force
    }
}
