#!/usr/bin/env bash
# Cross-feature build, lint, and backend test matrix for `rune-gpu` and `rune-media-surface`.
# Catches shipping no-WGSL-compiler Metal builds, noop dead-code regressions, and Vulkan
# completion checks before pushing.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"

run_cargo() {
  if [ "${RUNE_KEEP_CARGO_ENV:-0}" = "1" ]; then
    cargo "$@"
  else
    env -u RUSTUP_TOOLCHAIN -u RUSTFLAGS -u CARGO_BUILD_BUILD_DIR cargo "$@"
  fi
}

step_names=()
step_status=()
step_secs=()
failures=0

run_step() {
  local name="$1"
  shift
  printf '\n==> %s\n' "$name"
  local start="$SECONDS"
  local rc=0
  "$@" || rc=$?
  local elapsed=$((SECONDS - start))
  step_names+=("$name")
  step_secs+=("$elapsed")
  if [ "$rc" -eq 0 ]; then
    step_status+=("PASS")
  else
    step_status+=("FAIL")
    failures=$((failures + 1))
  fi
}

run_fmt_step() {
  # Note: the upstream branch currently has pre-existing formatting diffs outside this wave's
  # scope, so pure formatting diffs (exit 1) record WARN when `RUNE_STRICT_FMT=0` and FAIL when
  # `RUNE_STRICT_FMT=1`. Any tool/config/signal error (exit > 1) ALWAYS records FAIL regardless
  # of `RUNE_STRICT_FMT`. Scoped to the two crates under test so check-matrix stays fast.
  local name="cargo fmt (rune-gpu + rune-media-surface)"
  printf '\n==> %s\n' "$name"
  local start="$SECONDS"
  local log
  log="$(mktemp "${TMPDIR:-/tmp}/rune-fmt.XXXXXX")"
  local rc=0
  run_cargo fmt -p rune-gpu -p rune-media-surface -- --check >"$log" 2>&1 || rc=$?
  local elapsed=$((SECONDS - start))
  step_names+=("$name")
  step_secs+=("$elapsed")
  if [ "$rc" -eq 0 ]; then
    step_status+=("PASS")
  elif [ "$rc" -eq 1 ] && [ "${RUNE_STRICT_FMT:-0}" != "1" ]; then
    echo "warning: cargo fmt -p rune-gpu -p rune-media-surface -- --check reported pre-existing diffs (set RUNE_STRICT_FMT=1 to enforce)" >&2
    step_status+=("WARN")
  else
    cat "$log" >&2
    if [ "$rc" -gt 1 ]; then
      echo "error: cargo fmt -p rune-gpu -p rune-media-surface -- --check failed with exit code $rc" >&2
    fi
    step_status+=("FAIL")
    failures=$((failures + 1))
  fi
  rm -f "$log"
}

total_start="$SECONDS"

run_step "git diff --check" git diff --check
run_fmt_step

case "$(uname -s)" in
  Darwin)
    run_step "check default features" \
      run_cargo check -p rune-gpu -p rune-media-surface --all-targets
    run_step "check metal-backend (no WGSL compiler)" \
      run_cargo check -p rune-gpu -p rune-media-surface --no-default-features --features metal-backend --all-targets
    run_step "clippy metal-backend + test-gpu-noop" \
      run_cargo clippy -p rune-gpu -p rune-media-surface --no-default-features --features metal-backend,rune-gpu/test-gpu-noop --all-targets --no-deps -- -D warnings
    run_step "test rune-media-surface metal_tests (no WGSL compiler)" \
      run_cargo test -p rune-media-surface --no-default-features --features metal-backend --lib native_surface::metal_tests
    run_step "test rune-gpu metal::" \
      run_cargo test -p rune-gpu --lib metal::
    ;;
  Linux)
    # On Linux, Vulkan is enabled unconditionally when `test-gpu-noop` is disabled (there is no
    # separate `vulkan-backend` Cargo feature).
    run_step "check linux no-default-features (vulkan)" \
      run_cargo check -p rune-gpu -p rune-media-surface --no-default-features --all-targets
    run_step "clippy rune-media-surface (linux)" \
      run_cargo clippy -p rune-media-surface --no-default-features --all-targets --no-deps -- -D warnings
    run_step "test rune-gpu vulkan::" \
      run_cargo test -p rune-gpu --lib vulkan::
    run_step "test rune-media-surface completion (linux)" \
      run_cargo test -p rune-media-surface --no-default-features --lib native_surface::completion
    ;;
  *)
    echo "unsupported host OS: $(uname -s) (expected Darwin or Linux)" >&2
    exit 1
    ;;
esac

total_elapsed=$((SECONDS - total_start))
if [ "$failures" -eq 0 ]; then
  overall="PASS"
else
  overall="FAIL"
fi

printf '\nSummary:\n'
printf '  %-54s  %-6s  %8s\n' "step" "status" "elapsed"
printf '  %-54s  %-6s  %8s\n' "------------------------------------------------------" "------" "--------"
i=0
while [ "$i" -lt "${#step_names[@]}" ]; do
  printf '  %-54s  %-6s  %7ds\n' "${step_names[$i]}" "${step_status[$i]}" "${step_secs[$i]}"
  i=$((i + 1))
done
printf '  %-54s  %-6s  %8s\n' "------------------------------------------------------" "------" "--------"
printf '  %-54s  %-6s  %7ds\n' "total" "$overall" "$total_elapsed"

[ "$failures" -eq 0 ]
