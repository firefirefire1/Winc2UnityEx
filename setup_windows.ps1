param(
    [switch]$SkipPath,
    [switch]$EnableInWinc
)
$ErrorActionPreference = "Stop"
$base = $PSScriptRoot
Set-Location $base

Write-Host "[1/3] Checking Python & .NET SDK..."
$py = Get-Command python, python3, py -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $py) {
    throw "Python 3.9+ not found in PATH. Please install Python and ensure 'python' is in PATH."
}
$dn = Get-Command dotnet -ErrorAction SilentlyContinue
if (-not $dn) {
    throw ".NET SDK 10 not found in PATH. Please install .NET SDK 10 first."
}
Write-Host "  Python: $($py.Source)"
Write-Host "  dotnet: $(dotnet --version)"

Write-Host "[2/3] Installing csharp-ls 0.28.0 into .tools/..."
$csharpLs = Join-Path $base ".tools\csharp-ls.exe"
if (-not (Test-Path $csharpLs)) {
    dotnet tool install csharp-ls --version 0.28.0 --tool-path (Join-Path $base ".tools")
    if ($LASTEXITCODE -ne 0) { throw "Failed to install csharp-ls 0.28.0" }
} else {
    Write-Host "  Already installed: $csharpLs"
}

if (-not $SkipPath) {
    Write-Host "[3/3] Adding plugin directory to User PATH..."
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $parts = ($userPath -split ';') | Where-Object { $_ -ne '' }
    if ($parts -notcontains $base) {
        $newPath = ($parts + $base) -join ';'
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        Write-Host "  Added to User PATH: $base"
    } else {
        Write-Host "  Already in User PATH: $base"
    }
}

if ($EnableInWinc) {
    $cfgPath = Join-Path $env:APPDATA "winc\config.json"
    if (Test-Path $cfgPath) {
        $cfg = Get-Content $cfgPath -Raw -Encoding UTF8 | ConvertFrom-Json
        if (-not $cfg.lsp) { $cfg | Add-Member -NotePropertyName lsp -NotePropertyValue ([pscustomobject]@{ enabled = $true }) }
        else { $cfg.lsp.enabled = $true }
        if (-not $cfg.plugins) { $cfg | Add-Member -NotePropertyName plugins -NotePropertyValue ([pscustomobject]@{ enabled = $true; active = [pscustomobject]@{} }) }
        else {
            $cfg.plugins.enabled = $true
            if (-not $cfg.plugins.active) { $cfg.plugins | Add-Member -NotePropertyName active -NotePropertyValue ([pscustomobject]@{}) }
        }
        $cfg.plugins.active | Add-Member -NotePropertyName "laevatain.unity" -NotePropertyValue $true -Force
        ($cfg | ConvertTo-Json -Depth 10) + "`n" | Set-Content $cfgPath -Encoding UTF8
        Write-Host "  Enabled laevatain.unity in $cfgPath"
    } else {
        Write-Host "  Winc config not found at $cfgPath (skipped)"
    }
}

Write-Host ""
Write-Host "Setup complete! Please completely restart Winc to pick up PATH changes."
