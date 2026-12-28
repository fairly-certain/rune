# Agent Deep Reference

Detailed crate layout, memory invariants, pixel-stability checks, and systems-Rust rules moved from `AGENTS.md` so the root guide stays compact. See also [`ARCHITECTURE.md`](../ARCHITECTURE.md), [`docs/memory.md`](memory.md), [`docs/rust-best-practices.md`](rust-best-practices.md), and [`docs/api-index.md`](api-index.md).

## Crate layout & layering

- **Core crates:**
  - `crates/rune`: layout, runtime, renderer, windows, overlays, dev tooling.
  - `crates/rune-core`: foundation primitives (colour, tokens, themes, shapes, state machines, clocks, tasks, tracked reads, growth, live values, latest-wins requests, marks, dirs, prefs; no GPU or windowing).
  - `crates/rune-paint`: resolved 128-byte device-pixel `Instance` ABI, WGSL-derived `shader_consts`, `LayerSpec`, fade/clip-radius packing, bounds, and point-translation tables (no GPU, runtime, or windowing).
  - `crates/rune-present`: independent presentation engine (`InlinePresenter` and native `ThreadedPresenter`), retained-layer composition bridge and frame-pacing state machines (no GPU or windowing).
  - `crates/rune-gpu`: GPU adapter selection, backend dispatch, device error logging, first-party direct GPU backends (Metal, DX12, Vulkan, WebGPU, Noop), and zero-dependency `#![forbid(unsafe_code)]` WGSL compiler; zero vendored packages remain (`0 / 13`).
  - `crates/rune-window`: first-party cross-platform windowing backend (Win32, macOS AppKit, Linux Wayland/X11, Web, iOS, Android); replaces vendored `winit`.
  - `crates/rune-image`: content-addressed image decoding, linear-light mips, pixel buffers, SVG/AVIF codecs, OS app icons and placement math.
  - `crates/rune-spell`: platform spellchecking (Windows `ISpellChecker`, macOS `NSSpellChecker`, Linux and web Hunspell).
  - `crates/rune-media-surface`: zero-copy native surfaces (IOSurface, D3D shared textures, Linux dmabufs, AHardwareBuffer, web external textures), refcounted video frame handles, and rational time primitives.
  - `crates/rune-media-av`: video and audio playback, color grading, remote streaming, thumbnails, voice, and audio recording.
  - `crates/rune-text`: text shaping, layout, font discovery, glyph rasterization and icons.
  - `crates/rune-cpu-boot`: software CPU rasterizer for first-frame startup, GPU-less fallback, permanent CPU overlays, and synchronous subtree captures (no GPU, render, runtime, or windowing).
  - `crates/rune-edit`: the text editing model (`TextEdit`, keys and modifiers, IME composition, undo history, rich text and its HTML form).
  - `crates/rune-transfer`: cross-platform clipboard and drag-out payload codecs and OS byte transport.
  - `crates/rune-preview`: static-first story preview bundle schema, HTML/SVG sanitizer, deterministic renderer, viewport diff engine and delivery state machine (no GPU, windowing or Rune dependencies).
  - `crates/rune-motion`: springs and transitions.
  - `crates/rune-justify`: total-fit paragraph line breaking and word spacing (Knuth-Plass style), from measured widths.
- **Layering:** `rune-alloc`, `rune-layout`, `rune-justify`, `rune-preview` and `procwatch` have no Rune dependencies; `rune-motion` depends only on `rune-alloc` (`#![no_std]` + `alloc`); `rune-core` depends on `rune-alloc` and `rune-motion`; `rune-paint` depends on `rune-core` and `rune-motion`; `rune-present` depends on `procwatch`, `rune-core`, `rune-motion` and `rune-paint`; `rune-gpu` depends on `rune-core`; `rune-staging` depends on `rune-gpu`; `rune-a11y`, `rune-image` and `rune-spell` depend on `rune-core`; `rune-text` depends on `procwatch`, `rune-core`, `rune-image`, `rune-justify` and `rune-motion`; `rune-cpu-boot` depends on `procwatch`, `rune-core`, `rune-image`, `rune-paint` and `rune-text`; `rune-edit` depends on `rune-core` and `rune-text`; `rune-transfer` depends on `rune-core`, `rune-edit` and `rune-image`; `rune-media-surface` depends on `rune-core`, `rune-gpu`, `rune-image` and `rune-staging`; `rune-media-av` depends on `rune-core`, `rune-gpu`, `rune-image`, `rune-media-surface` and `rune-staging`; `crates/rune` depends on all of them (including `procwatch`) and re-exports their public APIs so apps depend on `rune` only. Above `rune` sit `rune-headless`, `rune-kit-core` (also `rune-headless`, `rune-motion`, `procwatch` and optional `studio`, `rune-highlights`, `rune-mermaid`), `rune-kit` (facade over `rune-kit-core` with `studio` always enabled), `rune-mermaid` (also `procwatch`), `rune-knobs`, `rune-embed`, `rune-perf-monitor` (`rune`, `rune-perf`, `procwatch`), `rune-psychoscript` (optional `rune`) and `rune-ref` (optional `rune`, `rune-fx`, `rune-gpu`); beside it sit `rune-cli` (`rune-preview`), `rune-i18n` (`rune-core`), `rune-fx` (`rune-gpu`, `rune-motion`, `rune-staging`), `rune-light` (`rune-gpu`, `rune-staging`), `rune-mac` (`rune-notify`) and `rune-perf` (`procwatch`).
- **Companion crates:** `crates/rune-kit` (components), `crates/rune-mermaid` (17 Mermaid diagram types), `crates/rune-i18n` (message catalogs from JSON, CLDR plurals/numbers), `crates/rune-fx`/`crates/rune-light` (effects), `crates/rune-ref` (reference renderer), `crates/rune-register` (distributed registration slices), `crates/procwatch` (footprint, counting allocator, gauges, warnings, loopback JSON; libc only).

## State machines & timers

- Behaviour with modes or phases (hover delays, drags, IME composition, scroll modes, requests and retries) is an explicit state machine: one `enum State` whose variants carry only the data valid in them, and one `fn step(state: &mut State, event: Event) -> Effects<Effect>` (`rune::machine`) that returns effects instead of performing them.
- Timers are events: a timed variant stores its `Attempt` and due time on `Tx::clock`/the runtime clock, the caller turns its effect into `Tx::wake_at`, and `poll` (or the runtime's frame) feeds the timer back into `step`. Stale attempts change nothing.

## Performance rules

App-side rules live in "Launching fast" in `crates/rune/README.md` and the "Launch fast" docs page. In examples and in Rune itself:

- Start slow work (network, indexing, status items) from `on_ready`, after the first frame. Land state arriving just after launch with `tx.instant()`.
- `poll` returns true only when visible state changed; an idle window draws nothing.
- Read sizes with `Cx::layout_size` or `Cx::layout_with`, not whole rects. A handler that only moves a live value calls `Tx::live_only()`.
- Build only mounted rows (`virtual_rows`, with row content inside its closure; `memo` for rows that rarely change).
- Bound every cache in entries and bytes (counting decoded pixels, not encoded size).
- Take numbers from `--profile perf`; compare paired, alternating runs by median, keep outliers, and note what headless numbers omit (GPU upload, presentation).
- Motion changes pass `scripts/motion-audit` with their scenario added.
- No file I/O in the frame loop on the UI thread during frames, input, or animation.
- No background rewrite churn: diagnostics/logs (`rune-perf`, traces) keep one open handle and write summaries on incidents or shutdown.
- Keep persistence APIs free of `std::fs` and `PathBuf` so `wasm32` targets can back them with browser storage.
- Preserve commit, paint and interaction fast paths: carry `TreeScanSummary` across `memo_reused` spans, close `PaintKeep` (`keep_close(None)`) before `close_layers(None)` at normal-to-lifted overlay boundaries, dirty only active/previous link nodes (`mark_links_dirty`), key `InteractionStamp` on `hit_geom_gen` + `nodes_gen` + `hover_paused` (never `build_gen`) with `text_rows_stamp` + `text_fill_gen`, and skip `report_layout`/`report_drawn`/`report_visible` when measured inputs are unchanged (see `docs/memory.md`).
- Keep `VirtualList` (`LeafGens` bijection, `SelectBudget::PinnedFirst` + `PinnedFill::Deferred` updated only when `committing`) and `RetainedRegion` isolated subtree layout (`touch_kept_layouts()` before `end_commit()`) intact; pass explicit `*_key` memo keys on capturing `rune-kit` Markdown link callbacks and route live streaming fences through `Highlighter::highlight_streaming` (see `docs/memory.md`).

## Pixel stability

Keep text, icons, and boxes free of +-1 device-pixel jitter across fractional scales (`1.1x`, `1.25x`, `1.333x`, `1.5x`, `1.667x`, `1.75x`, `1.8x`, `2.0x`):

- Never feed continuous spring state into viewport-global `SnapPhase` (guarded by `debug_assert!` in `runtime/scroll/drawn.rs`).
- Never skip mid-flight animation frames in pixel-stability tests: assert stationary-element rect and glyph stability on every frame with `set_paint_keep_strict(true)`.
- Keep `motion_gate`'s `pixel-jitter` rule clean (`>= 0.25` device px shifts fail).
- Cancel-pair offsets (such as `RollingText`) must call `El::pixel_snap_offset(false)`.
- **Pixel Stability Torture Matrix** (run when touching `pixel_snap`, `scroll_pose`, `scroll/drawn`, `paint/build`, `paint/content/text`, or `RollingText`):
  - `cargo test-quick -p rune --test pixel_stability`
  - `cargo test-quick -p rune --lib motion_gate_pixel_jitter_rule_catches_stationary_glyph_and_box_shifts`
  - `cargo test -p rune-kit-core --lib rolled_digits_keep_identical_baseline_at_fractional_scales`

## Memory summary

Full invariants live in [`docs/memory.md`](memory.md):

- **Struct packing & `Cold<T>` / `Rare` boxing:** Keep `size_of` locks green (`El == 160 B`, `Node == 144 B`, `Visual == 32 B`, `CompactStyle == 48 B`, `RetainedSlot == 144 B`, `NodeCold <= 160 B`, `TextSpec == 112 B`, `TextCold <= 96 B`, `Instance == 128 B`, `GlyphQuad == 56 B`, `Tx <= 400 B`, `Inh <= 96 B`). Guard resets, redactions and `Drop` with `get_mut_if_some()`.
- **Zero-alloc hot paths & thread hygiene:** Share `NodePath(Option<Rc<str>>)`, synthesize selectable cursors via `TextFlags::SELECTABLE_CURSOR`, never allocate on the Rust heap under OS heap locks (`HeapLock`/`HeapWalk`), and schedule delayed native tasks on `task::spawn_after`.
- **Three-tier trim cadence (`crates/rune/src/window/state/rest.rs`):** `TrimUnused` (30 s active), `GiveBackUnused` (10 s idle / 1 s low-mem), `GiveBackAll` / `release_hidden`. Skip `prewarm_gpu()` on windowless launches, keep `MemoCache` `has_pixels` separate from `has_surface`, and bound `rune-staging` rings.
- **Text & fonts (`rune-text`):** Mmap disk system fonts outside locks via `blobs::load_blob` + `register_fonts(blob, None)` + `FamilyAliases`. Call `sync_external_fonts()` before snapshotting `text_epoch`, call `touch_kept_layouts()` before `end_commit()`, keep `AtlasBacking::Gpu` / non-Apple `OutlineBacking::Gpu`.
- **GPU common:** Keep `GpuMemoryPolicy::MemoryUsage` default `GpuOnly` blocks at `4..8 MiB`, defer `"last frame"` partial-damage allocation until 2 consecutive partial frames, drop `wgpu::ShaderModule`s only on idle `give_back()`/`clear_for_park()` and post-startup settle (never inside `take_pinned()`/`wait_pinned()`), drop GPU/COM handles outside mutexes, and join background workers on `Drop` ahead of `wgpu::Device`.
- **Metal (Apple Silicon):** Avoid `MTLBlitCommandEncoder` on steady frames (tag blits with `reason: &'static str` under `RUNE_GPU_LOG=1`). Use `MTLStorageMode::Shared` on physical Apple Silicon for sampled textures/Windfoil atlases while keeping colour targets `Private` and `outline_texture` off `COPY_SRC`; keep macOS main windows at 3 drawables (`desired_maximum_frame_latency = 2`, launch-capped to 2 via `LaunchDrawables`) across all refresh rates including 60 Hz with `framebufferOnly = true`.
- **DX12 (Windows):** Keep host-visible buffers committed (off `gpu-allocator`), clamp sampler heap to 2,048, clear `dx12::Device::shader_cache` on idle `give_back()`/`clear_for_park()` and post-startup settle, open `ID3D12GraphicsCommandList`s lazily, keep `AllocatorTrimState` disabled on NVIDIA (`0x10DE`), and never `ReadProcessMemory` untouched WDDM shadow spans.
- **Vulkan (Linux/Android):** Dedicate `>= 256 KiB` host-visible buffers only when Vulkan 1.1+ or `VK_KHR_dedicated_allocation` is supported, recreate bloated `TRANSIENT` command pools on shrink, default-skip Linux proprietary NVIDIA (`0x10DE`) `VkPipelineCache`, and release `wgpu::PipelineCache` only on `give_back()`/`clear_for_park()`.
- **Telemetry:** Report Rust-heap engine caches with `procwatch::Gauge::heap` + `Lease` (never `Gauge::new` for Rust heap), deduplicate shared `Arc`/`Rc` once, gate traversals/assertions on `procwatch::gauges_enabled()`, keep `MemoryDomain` separated with `residency_tracking_enabled` off by default.
- **Pre-merge check:** Run `scripts/file-size.sh`, `cargo check-wasm`, and relevant `size_of` / `Gauge::heap` / subsystem tests.

## Systems-Rust summary

Full patterns live in [`docs/rust-best-practices.md`](rust-best-practices.md):

- **Codegen & outlining:** Delegate generic public builders to non-generic `*_inner` functions, erase chunk-buffered I/O sinks (`&mut dyn Read`/`Write`), outline slow/error paths with `#[cold] #[inline(never)]`, `Box::pin` large cold sub-futures, add `#[track_caller]` on indexing/invariant helpers.
- **Layout, ownership & collections:** Box cold `*Error` payloads and skewed `enum` variants with 64-bit `size_of` locks; freeze immutable tails as `Box<str>`/`Box<[T]>`/`Arc<str>`/`Arc<[T]>`; reuse capacity with `clone_from`/`clone_into` and `mem::take`; pack optional indices in `Option<NonZeroU32>`; use `Vec::retain` and `VecDeque::pop_front`.
- **Strings, UTF-8 & Serde:** Bypass `format!` in hot exporters (`push_str` + `Display` adapters; use `write!(...).ok()`), add ASCII fast paths preserving Unicode parity, return `Cow::Borrowed` when clean, use `split_once`/iterators, stream JSON via `serde_json::to_writer` + `BufWriter` (`flush()?`) and `T::deserialize(&val)`.
- **Algorithms & data planes:** Use dominating sub-slices and `chunks_exact`, drain channels in bounded batches, hoist loop-invariant `if`s, use `FxHashMap` + single-probe `entry` on trusted internal keys, `sort_unstable*`/`select_nth_unstable*` on total orders only, `x * x` over `powi(2)`, `[u8; 256]` LUTs, and cache immutable launch flags in `LazyLock`/`OnceLock`.
- **Concurrency & I/O:** Bind `.lock()`/`.read()`/`.write()` extractions in standalone `let` statements before `match`/`if let`/`while let`, drop retired allocations and run I/O outside locks, isolate hot atomics (`#[repr(align(64))]`), use `DirEntry::file_type()`, open untrusted files with `O_NOFOLLOW | O_NONBLOCK` / `FILE_FLAG_OPEN_REPARSE_POINT`.
- **Unsafe & strict provenance:** Use `.addr()`, `with_addr`, `ptr::without_provenance*`, `ptr::with_exposed_provenance*`, `ptr::from_ref`/`from_mut`; `&raw const`/`&raw mut`; full-slice `.as_ptr()` to FFI; `read_unaligned`; typed `objc2` bindings. Keep Win32 `lParam` buffers raw (checked by `node scripts/check-win32-lparam-casts.mjs`).

## Media & GPU backend contracts

- **Shipping Apple metallib contract:** Downstream Apple apps compile `rune-media-surface` with `--no-default-features --features metal-backend` (no `metal-wgsl-compiler` and no `wgsl-compiler`). Precompile new `.wgsl` shaders into `crates/rune-media-surface/shaders/metal/video_native{,_ios,_ios_sim}.metallib` and register them in `crates/rune-media-surface/src/native_surface/metal_table.rs` via `scripts/precompile-metal-shaders.sh`. Verify with `bash scripts/check-matrix.sh` and `python3 scripts/check-video-wgsl-gen.py`.
- **Metal completion & drawable drop invariants:** Never drop an unpresented drawable without flushing its held command buffer (`State::active_drawables` and `MetalOutput::drop`), associate completion timestamps with exact submission serials atomically, and keep `ArmedWakes` scoped per-submission/worker.
- **Vulkan completion invariant:** Reap already-completed timeline batches before waiting and on timeout/device-loss (`VulkanSync::wait_for_next_completion` / `VulkanDevice::wait_for_next_completion`).
- **Cargo env rule:** Unset `RUSTUP_TOOLCHAIN`, `RUSTFLAGS`, and `CARGO_BUILD_BUILD_DIR` when running `cargo` directly (handled automatically by `scripts/check-matrix.sh`).

## Public repository hygiene

Everything pushed stays public in history. Before committing, run:

```sh
git diff --cached | rg -n '/Users/|/private/var/|\.ts\.net|ses_[A-Za-z0-9]{20}'
```

Keep out: secrets/tokens, home/temp paths, machine/tailnet hostnames (use `host.example.ts.net` in tests), session IDs, chat links, private quotes, teammates' names tied to internal discussions, internal guide citations, agent handoff notes, raw evidence/logs/dumps, and unlinked generated videos/strips.
