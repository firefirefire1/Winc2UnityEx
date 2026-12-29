param(
    [string]$SourceRepo = ".local/s0/own"
)
$ErrorActionPreference = "Stop"
$base = $PSScriptRoot
Set-Location $base

$revision = "dc7c62297cf7df8fef6d521316fe6b7389ebc1f4"
$work = Join-Path ([System.IO.Path]::GetTempPath()) ("winc-ownself-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $work | Out-Null

try {
    $tarPath = Join-Path $work "snapshot.tar"
    git -C $SourceRepo archive --format=tar -o $tarPath $revision src Directory.Build.props LICENSE
    if ($LASTEXITCODE -ne 0) { throw "git archive failed" }
    tar -xf $tarPath -C $work
    if ($LASTEXITCODE -ne 0) { throw "tar extract failed" }
    Remove-Item $tarPath -Force

    foreach ($patch in @(
        (Join-Path $base "shader-lsp\shaderlab-ls.patch"),
        (Join-Path $base "shader-lsp\backend\program.patch"),
        (Join-Path $base "shader-lsp\backend\reuse.patch")
    )) {
        git -C $work apply $patch
        if ($LASTEXITCODE -ne 0) { throw "git apply failed for $patch" }
    }

    Copy-Item (Join-Path $base "shader-lsp\backend\ExpansionReuse.cs") (Join-Path $work "src\ShaderLab.Preprocessing\") -Force
    Copy-Item (Join-Path $base "shader-lsp\backend\ProgramAnalysis.cs") (Join-Path $work "src\ShaderLab.LanguageServer\") -Force

    $outDir = Join-Path $work "out"
    dotnet publish (Join-Path $work "src\ShaderLab.LanguageServer") -c Release --no-self-contained -o $outDir
    if ($LASTEXITCODE -ne 0) { throw "dotnet publish failed" }

    Copy-Item (Join-Path $work "LICENSE") $outDir -Force
    $dest = Join-Path $base ".tools\ownself"
    New-Item -ItemType Directory -Path $dest -Force | Out-Null
    Copy-Item (Join-Path $outDir "*") $dest -Recurse -Force
    Write-Host "Built ownself backend into $dest"
} finally {
    if (Test-Path $work) {
        Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}
