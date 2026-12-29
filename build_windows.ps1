param(
    [switch]$AddToPath,
    [string]$OwnselfRepo = ".local/s0/own"
)
$ErrorActionPreference = "Stop"
$base = $PSScriptRoot
Set-Location $base

Write-Host "[1/4] Checking csharp-ls 0.28.0..."
$csharpLs = Join-Path $base ".tools\csharp-ls.exe"
if (-not (Test-Path $csharpLs)) {
    dotnet tool install csharp-ls --version 0.28.0 --tool-path (Join-Path $base ".tools")
    if ($LASTEXITCODE -ne 0) { throw "Failed to install csharp-ls" }
} else {
    Write-Host "  Already installed: $csharpLs"
}

Write-Host "[2/4] Building ownself/shaderlab-ls backend..."
$ownGit = Join-Path $OwnselfRepo ".git"
if (-not (Test-Path $ownGit)) {
    git clone https://github.com/ownself/shaderlab-ls.git $OwnselfRepo
    if ($LASTEXITCODE -ne 0) { throw "Failed to clone ownself/shaderlab-ls" }
}
& (Join-Path $base "build_shader_backend.ps1") -SourceRepo $OwnselfRepo
if ($LASTEXITCODE -ne 0) { throw "Failed to build ownself backend" }

Write-Host "[3/4] Building winc-unity-shader-lsp.exe..."
$hostTriple = (rustc -vV | Select-String '^host:').ToString().Split(' ')[1].Trim()
$prevRustFlags = $env:RUSTFLAGS
try {
    if ($hostTriple -like "*windows-gnu*") {
        $env:RUSTFLAGS = if ($prevRustFlags) { "$prevRustFlags -l advapi32" } else { "-l advapi32" }
    }
    cargo build --release --locked --manifest-path (Join-Path $base "shader-lsp\Cargo.toml")
    if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }
} finally {
    $env:RUSTFLAGS = $prevRustFlags
}
Copy-Item (Join-Path $base "shader-lsp\target\release\winc-unity-shader-lsp.exe") (Join-Path $base "winc-unity-shader-lsp.exe") -Force

Write-Host "[4/4] Building winc-unity-csharp-lsp.exe..."
rustc -O (Join-Path $base "winc_csharp_launcher.rs") -o (Join-Path $base "winc-unity-csharp-lsp.exe")
if ($LASTEXITCODE -ne 0) { throw "rustc failed to build winc-unity-csharp-lsp.exe" }

if ($AddToPath) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $parts = ($userPath -split ';') | Where-Object { $_ -ne '' }
    if ($parts -notcontains $base) {
        $newPath = ($parts + $base) -join ';'
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "Added $base to User PATH. Restart Winc to take effect."
    } else {
        Write-Host "Already in User PATH: $base"
    }
}

Write-Host "Done! Built winc-unity-csharp-lsp.exe and winc-unity-shader-lsp.exe in $base"
