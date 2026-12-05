# Kynora Java Engine M1.3.1 - Windows Verification & Benchmark Script
$ErrorActionPreference = "Stop"

if (-not (Test-Path "Cargo.lock")) {
    Write-Host "0. Generating Cargo.lock..." -ForegroundColor Cyan
    cargo generate-lockfile
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

Write-Host "1. Checking formatting..." -ForegroundColor Cyan
cargo fmt --all -- --check
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "`n2. Running cargo check --locked..." -ForegroundColor Cyan
cargo check --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "`n3. Running all unit, hardening, coordinator, and LSP E2E tests (--locked)..." -ForegroundColor Cyan
cargo test --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "`n4. Running clippy lints (--locked)..." -ForegroundColor Cyan
cargo clippy --all-targets --locked -- -D warnings
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "`n5. Building release LSP & benchmark binaries (--locked)..." -ForegroundColor Cyan
cargo build --release --locked
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

Write-Host "`n6. Running cold startup, post-init RAM, & parsing benchmark (--locked)..." -ForegroundColor Cyan
cargo run --release --locked --bin kynora-bench
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }

$exe = "target\release\kynora-java-lsp.exe"
if (Test-Path $exe) {
    $sizeMB = [math]::Round((Get-Item $exe).Length / 1MB, 2)
    Write-Host "`n7. Windows Release Summary:" -ForegroundColor Green
    Write-Host "   Binary Size : $sizeMB MB"
    Write-Host "   Cargo.lock  : $((Test-Path 'Cargo.lock'))"
}
