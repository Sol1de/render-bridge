param(
    [Parameter(Mandatory)][ValidateSet('debug', 'release')][string]$BuildProfile
)

$ErrorActionPreference = 'Stop'

# Default features only (opengl): the vulkan feature needs a Vulkan loader the runner lacks.
$cargoArgs = @('--locked')
if ($BuildProfile -eq 'release') { $cargoArgs += '--release' }
cargo clippy --all-targets @cargoArgs -- -D warnings
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
# Newer cargo builds test binaries under build/<pkg>/<hash>/out/, not deps/:
# ask cargo where they are and put Mesa's opengl32.dll next to each.
$tests = cargo test @cargoArgs --no-run --message-format=json
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$tests | ConvertFrom-Json | Where-Object executable | ForEach-Object { Split-Path $_.executable } |
    Sort-Object -Unique | ForEach-Object { Copy-Item 'target/mesa/*.dll' $_ -Force }
cargo test @cargoArgs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo doc --no-deps @cargoArgs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo package --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
