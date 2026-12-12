param(
    [Parameter(Mandatory)][ValidateSet('debug', 'release')][string]$BuildProfile
)

$ErrorActionPreference = 'Stop'

# Pinned mesa-dist-win build: bump version and hash together.
$version = '26.3.1'
$sha256 = '64e84cf13d67dd354640bf443ed0445e6a83afd06a5729f0750b3744d633b3f1'
$url = "https://github.com/pal1000/mesa-dist-win/releases/download/$version/mesa3d-$version-release-msvc.7z"

$work = Join-Path ([IO.Path]::GetTempPath()) "mesa-$version"
New-Item -ItemType Directory -Force $work | Out-Null
$archive = Join-Path $work 'mesa.7z'
Invoke-WebRequest $url -OutFile $archive
$actual = (Get-FileHash $archive -Algorithm SHA256).Hash
if ($actual -ne $sha256) { throw "Mesa archive hash mismatch: $actual" }
7z x $archive "-o$work" 'x64\opengl32.dll' 'x64\libgallium_wgl.dll' -y | Out-Null
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

# opengl32.dll is not a KnownDLL: a copy next to an exe wins over System32's GDI 1.1 one.
# examples/ holds the injected host. Test binaries move with cargo's build-dir layout:
# validate.ps1 copies them a set from target/mesa once cargo says where they are.
foreach ($dest in "target/$BuildProfile/examples", 'target/mesa') {
    New-Item -ItemType Directory -Force $dest | Out-Null
    Copy-Item (Join-Path $work 'x64\*.dll') $dest -Force
}
Write-Host "Mesa $version llvmpipe installed into target/$BuildProfile/examples and target/mesa"
