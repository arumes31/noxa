param(
    [Parameter(Position = 0)]
    [ValidateSet("server", "client", "version", "check")]
    [string]$Target = "server",

    [string]$UpdateRepo = "arumes31/noxa",
    [string]$UpdatePublicKeys = ""
)

$ErrorActionPreference = "Stop"
$projectRoot = Split-Path -Parent $PSScriptRoot
$rustRoot = Join-Path $projectRoot "rust"
Push-Location $rustRoot

try {
    if ($Target -eq "version") {
        & cargo run --locked -p noxa-cmd-version -- -root $projectRoot
        if ($LASTEXITCODE -ne 0) { throw "version calculation failed" }
        exit 0
    }
    if ($Target -eq "check") {
        & cargo run --locked -p noxa-cmd-version -- -root $projectRoot -check
        if ($LASTEXITCODE -ne 0) { throw "version check failed" }
        exit 0
    }

    $metaLines = & cargo run --locked -p noxa-cmd-version -- -root $projectRoot -format github
    if ($LASTEXITCODE -ne 0) { throw "version calculation failed" }

    $meta = @{}
    foreach ($line in $metaLines) {
        if ($line -match '^([A-Z0-9_]+)=(.*)$') {
            $meta[$Matches[1]] = $Matches[2]
        }
    }

    $env:NOXA_VERSION = $meta["NOXA_VERSION"]
    $env:NOXA_COMMIT = $meta["NOXA_COMMIT"]
    $env:NOXA_BUILD_DATE = $meta["NOXA_BUILD_DATE"]
    $env:NOXA_DIRTY = $meta["NOXA_DIRTY"]
    $env:NOXA_UPDATE_REPO = $UpdateRepo
    if ($UpdatePublicKeys) {
        $env:NOXA_UPDATE_PUBLIC_KEYS = $UpdatePublicKeys
    }
    $env:CARGO_PROFILE_RELEASE_STRIP = "symbols"

    $binDir = Join-Path $projectRoot "bin"
    New-Item -ItemType Directory -Force -Path $binDir | Out-Null

    if ($Target -eq "server") {
        & cargo build --release --locked -p noxa-cmd-server --bin noxa-server
        if ($LASTEXITCODE -ne 0) { throw "server build failed" }
        Copy-Item -Force (Join-Path $rustRoot "target/release/noxa-server.exe") (Join-Path $binDir "noxa-server.exe")
        exit 0
    }

    & cargo build --release --locked -p noxa-cmd-client --bin noxa-client
    if ($LASTEXITCODE -ne 0) { throw "client build failed" }
    Copy-Item -Force (Join-Path $rustRoot "target/release/noxa-client.exe") (Join-Path $binDir "noxa-client.exe")
}
finally {
    Pop-Location
}
