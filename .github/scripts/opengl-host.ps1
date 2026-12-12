param(
    [Parameter(Mandatory)][ValidateSet('debug', 'release')][string]$BuildProfile
)

$ErrorActionPreference = 'Stop'

$cargoArgs = @('--locked')
if ($BuildProfile -eq 'release') { $cargoArgs += '--release' }
cargo build --examples @cargoArgs
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
# Launches the in-repo opengl_test host and injects inject_payload.dll: no external app.
& "target/$BuildProfile/examples/injector.exe"
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
