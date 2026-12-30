<!-- tallow -->
# Rune

A Rust GPU UI framework (`rune-gpu`, `rune-window`) for apps that feel like SwiftUI on iOS at 120 Hz on Mac, Windows, Linux, web, iOS and Android. Views are plain Rust.

## Fork & branches

- **This fork (`origin`, `fairly-certain/rune`):** active branch is **`fairly-certain`**.
- **Upstream (`upstream`, `anomalyco/rune`):** default integration branch is **`dev`** (fast-forward-only; never force-push or rewrite `dev` because apps pin its revs). `production` deploys the site.

## Key docs

- [`ARCHITECTURE.md`](ARCHITECTURE.md): crate layering, single-thread frame flow, state ownership, hosts, renderer.
- [`docs/api-index.md`](docs/api-index.md): generated flat, greppable index of public `El`, `Cx`, `Tx`, `App`, and `AppSpec` methods (`rg <name> docs/api-index.md`).
- [`docs/agent-reference.md`](docs/agent-reference.md): full crate map, state-machine/timer rules, pixel-stability torture matrix, memory summary, Rust best practices summary, and media/GPU backend contracts.
- [`docs/memory.md`](docs/memory.md): deep per-subsystem memory and runtime invariants.
- [`docs/rust-best-practices.md`](docs/rust-best-practices.md): systems-Rust codegen, layout, allocation, concurrency, I/O, and provenance rules.
- [`PLAN.md`](PLAN.md), [`research/README.md`](research/README.md): direction, milestones, and historical decision notes.

## Commands

- **Core tests:** `cargo test -p rune -p rune-mermaid -p rune-kit --features rune-kit/markdown,rune-kit/mermaid`
- **Workspace check:** `cargo check --workspace --all-targets`
- **Local hygiene & clippy (`scripts/check-local.sh`):** `bash scripts/check-local.sh` runs file-size/folder-shape, public-repo hygiene, `check-android-tls.mjs`, `check_docs_sync.py`, and `cargo clippy --lib --bins` (flags: `--wasm`, `--strict`, `--hot`, `--features`, `--all`, `--tests`). Run `bash lint/planted/check.sh` after changing `clippy.toml` (`std::env::var`, `SystemTime::now`, `Instant::now` bans -> `rune_core::{env,time}`).
- **GPU & media feature matrix (`scripts/check-matrix.sh`):** `bash scripts/check-matrix.sh` unsets `RUSTUP_TOOLCHAIN`/`RUSTFLAGS`/`CARGO_BUILD_BUILD_DIR` and checks shipping no-WGSL-compiler Metal builds, noop dead-code, and Vulkan completion tests. Run before pushing GPU/media changes.
- **Cargo aliases (`.cargo/config.toml`):** `cargo lint`, `cargo lint-all`, `cargo check-wasm`, `cargo check-webgl`, `cargo lint-wasm`, `cargo lint-webgl`, `cargo check-hot`, `cargo check-gpu-tests`, `cargo check-win-material`, `cargo check-linux-noop`, `cargo test-fast`, `cargo test-quick`.
- **Workspace vs default members:** `--workspace` also builds `crates/rune-psychoscript` and `examples/psychoscript-panel`; `rune-ref`, `rune-i18n`, and `rune-psychoscript` are not default members (test with `-p`).
- **GPU counters & headless Linux:** add `--features rune/test-gpu-counters,rune-gpu/test-gpu-counters` (and `rune/test-gpu-noop` on Linux). On GPU-less Linux hosts, opt into `RUNE_ALLOW_NO_GPU=1 cargo test -p rune -p rune-mermaid -p rune-kit --features rune-kit/markdown,rune-kit/mermaid,rune/test-gpu-noop --no-fail-fast`.
- **Benchmarks & debug:** tests run in debug; benchmarks use `--profile perf` (runtime bench scripts refuse other builds).
- **CI note:** `.github/workflows/macos-tests.yml` runs on schedule and `workflow_dispatch` only (owner decision, 2026-11-12); do not re-add push/PR triggers.

## Essential rules

- **Public API & docs sync:** after changing public methods on `El`, `Cx`, `Tx`, `App`, or `AppSpec`, run `python3 scripts/gen-api-index.py` (`--check` in CI). After changing public API names, CLI commands, or examples, run `python3 scripts/check_docs_sync.py`.
- **File size & folder shape:** keep non-test Rust files under 800 lines (hard cap 1,500; shrinking exceptions in `scripts/file-size-exceptions.txt`). Group `x.rs` + 2 `x_*.rs` (or 3 `x_*.rs`) into `x/`; folders warn at 40 files and error at 60 (`scripts/folder-shape-exceptions.txt`). Put tests in sibling `tests.rs` or `*_tests.rs` under 1,000 lines. Verify with `scripts/file-size.sh`.
- **Changelog:** for changes that move app output or break builds, add `changelog/unreleased/<YYYY-MM-DD>-<slug>.md` with one top-level bullet.
- **Public-field literals:** do not add `pub` fields to `AppSpec`, `Env`, `PaletteSeed`, `TextStyle`, `RunOptions`, `ScrollSpec`, `Span`, `ByteFrame`, `SurfaceDraw`, `LayerSpec`, or `WindowSpec<S>` (add builder methods). `WindowOptions` and `OverlaySpec<T>` are `#[non_exhaustive]`.
- **Sorted `lib.rs`:** keep `mod` and `pub use` lists one item per line, sorted.
- **State, perf, pixel stability, memory & Rust rules:** read [`docs/agent-reference.md`](docs/agent-reference.md) before touching runtime state, layout/scroll/paint, `pixel_snap`, GPU backends, or `unsafe`/FFI code.
- **Shipping Apple metallib & WGSL drift:** precompile new `.wgsl` shaders via `scripts/precompile-metal-shaders.sh` and keep `crates/rune-media-surface/src/native_surface/wgsl_gen.rs.inc` in sync with `video.wgsl` (`python3 scripts/check-video-wgsl-gen.py`).
- **Cargo env rule:** unset `RUSTUP_TOOLCHAIN`, `RUSTFLAGS`, and `CARGO_BUILD_BUILD_DIR` when invoking `cargo` directly.

## Public repo hygiene

Everything pushed stays public in history. Before committing, run:

```sh
git diff --cached | rg -n '/Users/|/private/var/|\.ts\.net|ses_[A-Za-z0-9]{20}'
```

Never commit secrets, home/temp paths, machine/tailnet hostnames (use `host.example.ts.net`), session IDs, chat links, private quotes, internal guide citations, agent handoff notes, raw benchmark dumps, or unlinked generated videos.
