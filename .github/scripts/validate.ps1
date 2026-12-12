param(
    [Parameter(Mandatory)][ValidateSet('debug', 'release')][string]$BuildProfile
)

$ErrorActionPreference = 'Stop'

# Default features only (opengl): the vulkan feature needs a Vulkan loader the runner lacks.
$cargoArgs = @('--locked')
if ($BuildProfile -eq 'release') { $cargoArgs += '--release' }
cargo clippy --all-targets @cargoArgs -- -D warnings
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo test @cargoArgs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo doc --no-deps @cargoArgs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
cargo package --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
