param(
    [switch]$SkipTests
)

$ErrorActionPreference = "Stop"

$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if (Test-Path $cargoBin) {
    $env:PATH = "$cargoBin;$env:PATH"
}

$shimDir = Join-Path $env:USERPROFILE ".local\gnu-dlltool-shim"
$rustSelf = Join-Path $env:USERPROFILE ".rustup\toolchains\stable-x86_64-pc-windows-gnu\lib\rustlib\x86_64-pc-windows-gnu\bin\self-contained"
$w64As = Join-Path $env:USERPROFILE ".local\w64devkit\bin\as.exe"

if (-not ((Test-Path (Join-Path $shimDir "dlltool.exe")) -and (Test-Path (Join-Path $shimDir "as.exe")))) {
    if ((Test-Path (Join-Path $rustSelf "dlltool.exe")) -and (Test-Path $w64As)) {
        New-Item -ItemType Directory -Force -Path $shimDir | Out-Null
        Copy-Item -Force (Join-Path $rustSelf "dlltool.exe") (Join-Path $shimDir "dlltool.exe")
        Copy-Item -Force $w64As (Join-Path $shimDir "as.exe")
    }
}

Write-Host "Using cargo: $((Get-Command cargo).Source)"
if ((Test-Path (Join-Path $shimDir "dlltool.exe")) -and (Test-Path (Join-Path $shimDir "as.exe"))) {
    $env:PATH = "$shimDir;$env:PATH"
    Write-Host "Using GNU dlltool+as shim: $shimDir"
} else {
    Write-Warning "GNU dlltool+as shim not found under $shimDir; ensure GNU dlltool.exe and as.exe are on PATH."
}

Push-Location $PSScriptRoot
try {
    if (-not $SkipTests) {
        Write-Host "`n==> Running workspace tests..."
        cargo test --workspace
        if ($LASTEXITCODE -ne 0) {
            throw "cargo test --workspace failed with exit code $LASTEXITCODE"
        }
    }

    Write-Host "`n==> Building release binary..."
    cargo build --release
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }

    $exe = Join-Path $PSScriptRoot "target\release\potacord.exe"
    if (-not (Test-Path $exe)) {
        throw "Expected binary not found: $exe"
    }
    $sizeMb = [Math]::Round((Get-Item $exe).Length / 1MB, 2)
    Write-Host "`n==> Done: $exe ($sizeMb MB)"
}
finally {
    Pop-Location
}
