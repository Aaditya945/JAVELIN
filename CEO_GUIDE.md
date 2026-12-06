# Kynora Java Engine — M1.3.1 (Final Stable Core)

Boss, is final M1.3.1 package mein saare concurrency, notification-ordering, lifecycle cleanup, aur benchmark accuracy blockers fix kar diye gaye hain:
1. **Per-URI FIFO Actor (`src/coordinator.rs`)**: Atomic queue registration (`DashMap::entry`), bounded queue backpressure, aur close par zero-race cleanup.
2. **Strict LSP Ordering (`src/main.rs`)**: `concurrency_level(1)` + per-URI actor barrier se `didOpen -> didChange -> didClose` aur `documentSymbol`/`completion` hamesha exact latest state dekhte hain.
3. **Seeded LineIndex & Close/Reopen Tests**: Reproducible fuzz tests, same-URI multithreaded verification, aur full 12-step LSP E2E lifecycle test.
4. **Accurate Benchmark (`src/bin/kynora_bench.rs`)**: Complete JSON-RPC `initialize` validation aur post-init Idle RAM measurement.

## Windows Verification Steps
PowerShell mein folder ke andar jaakar run karein:
```powershell
Set-ExecutionPolicy -Scope Process -ExecutionPolicy Bypass
.\run_m1_3_checks.ps1
```
Script automatically `Cargo.lock` generate karegi, `fmt`, `check --locked`, `test --locked`, `clippy --locked`, `build --release --locked`, aur `kynora-bench` chalayegi.
