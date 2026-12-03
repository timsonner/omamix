#!/usr/bin/env bash
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OLD_SHA="682ad39d5feebd0b711441ab58d19859a1a7d699"
NEW_SHA="$(git -C "$ROOT" rev-parse HEAD)"
OLD_DIR="$(mktemp -d /tmp/omamix-duck-old.XXXXXX)"
SCRATCH="$(mktemp -d /tmp/omamix-duck-proof.XXXXXX)"
EXAMPLE_REL="crates/omamix-core/examples/duck_bypass.rs"
cleanup() {
  rm -f "$ROOT/$EXAMPLE_REL"
  git -C "$ROOT" worktree remove --force "$OLD_DIR" >/dev/null 2>&1 || true
  rm -rf "$OLD_DIR" "$SCRATCH"
}
trap cleanup EXIT
git -C "$ROOT" worktree add --detach "$OLD_DIR" "$OLD_SHA" >/dev/null
cat >"$SCRATCH/duck_bypass.rs" <<'END'
use omamix_core::comp::CompReader;
use omamix_core::eq::EqReader;
use omamix_core::limit::LimitReader;
use omamix_core::params::{StripBlockInput, StripMeterBank, StripMixer, StripParamBank};
use omamix_core::scope::ScopeBank;

fn main() {
    let amp: f32 = std::env::var("OMAMIX_PROOF_AMP")
        .ok()
        .and_then(|text| text.parse().ok())
        .unwrap_or(0.4);
    let rate = 48_000u32;
    let frames = 256usize;
    let bank = StripParamBank::new();
    let mut mixer = StripMixer::new(rate);
    let (_eq_writer, mut eq) = omamix_core::eq::open();
    let (_comp_writer, mut comp) = omamix_core::comp::open();
    let (_limit_writer, mut limit) = omamix_core::limit::open();
    let _ = (CompReader::bypassed, EqReader::flat, LimitReader::bypassed);
    let meters = StripMeterBank::new();
    let mut scopes = ScopeBank::with_capacity(frames);
    let mic = vec![0.2f32; frames];
    let music = vec![amp; frames];
    let inputs = [
        Some(StripBlockInput {
            left: mic.as_slice(),
            right: mic.as_slice(),
        }),
        Some(StripBlockInput {
            left: music.as_slice(),
            right: music.as_slice(),
        }),
    ];
    let mut left = vec![0.0f32; frames];
    let mut right = vec![0.0f32; frames];
    mixer.process(
        &bank,
        &mut eq,
        &mut comp,
        &mut limit,
        &meters,
        &mut scopes,
        &inputs,
        &mut left,
        &mut right,
        rate,
    );
    for sample in left.iter().chain(right.iter()) {
        println!("{}", sample.to_bits());
    }
}
END
mkdir -p "$(dirname "$OLD_DIR/$EXAMPLE_REL")" "$(dirname "$ROOT/$EXAMPLE_REL")"
cp "$SCRATCH/duck_bypass.rs" "$OLD_DIR/$EXAMPLE_REL"
cp "$SCRATCH/duck_bypass.rs" "$ROOT/$EXAMPLE_REL"
echo "old $OLD_SHA"
echo "new $NEW_SHA"
set +e
(
  cd "$OLD_DIR"
  CARGO_TARGET_DIR="$OLD_DIR/target" cargo build -p omamix-core --example duck_bypass
)
old_build=$?
(
  cd "$ROOT"
  cargo build -p omamix-core --example duck_bypass
)
new_build=$?
set -e
echo "old build exit $old_build"
echo "new build exit $new_build"
if [[ "$old_build" -ne 0 || "$new_build" -ne 0 ]]; then
  exit 1
fi
set +e
OMAMIX_PROOF_AMP=0.4 "$OLD_DIR/target/debug/examples/duck_bypass" >"$SCRATCH/old.txt"
old_run=$?
OMAMIX_PROOF_AMP=0.4 "$ROOT/target/debug/examples/duck_bypass" >"$SCRATCH/new.txt"
new_run=$?
set -e
echo "old run exit $old_run"
echo "new run exit $new_run"
set +e
cmp -s "$SCRATCH/old.txt" "$SCRATCH/new.txt"
same=$?
set -e
echo "identical cmp exit $same"
if [[ "$same" -ne 0 ]]; then
  echo "fail-on-old: disabled mix differs from $OLD_SHA"
  exit 1
fi
OMAMIX_PROOF_AMP=0.5 "$ROOT/target/debug/examples/duck_bypass" >"$SCRATCH/loud.txt"
set +e
cmp -s "$SCRATCH/new.txt" "$SCRATCH/loud.txt"
loud=$?
set -e
echo "sensitivity amplitude cmp exit $loud"
if [[ "$loud" -eq 0 ]]; then
  echo "sensitivity: a louder strip matched the reference mix"
  exit 1
fi
awk 'NR==1 {print $1+1; next} {print}' "$SCRATCH/new.txt" >"$SCRATCH/nudge.txt"
set +e
cmp -s "$SCRATCH/new.txt" "$SCRATCH/nudge.txt"
nudge=$?
set -e
echo "sensitivity sample cmp exit $nudge"
if [[ "$nudge" -eq 0 ]]; then
  echo "sensitivity: a changed sample matched"
  exit 1
fi
echo "fail-on-old passed"
cp "$SCRATCH/old.txt" "$SCRATCH/kept-old.txt"
cp "$SCRATCH/new.txt" "$SCRATCH/kept-new.txt"
echo "scratch $SCRATCH"
trap - EXIT
rm -f "$ROOT/$EXAMPLE_REL"
git -C "$ROOT" worktree remove --force "$OLD_DIR" >/dev/null 2>&1 || true
rm -rf "$OLD_DIR"
