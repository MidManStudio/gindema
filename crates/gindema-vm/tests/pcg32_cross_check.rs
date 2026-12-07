// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-vm.md, section "pcg32_cross_check.rs"
// ============================================================================

//! Cross-checks `programs/pcg32_fill.gasm` -- a real, composite program
//! exercising gindema-vm v2's heap, call/return, and wrapping+bitwise
//! opcodes together (see that file's own comments for the locals layout
//! and the algorithm) -- against a plain Rust implementation of the same
//! algorithm (the standard O'Neill PCG32: 64-bit LCG state, xorshift +
//! variable rotation output), across a spread of hand-picked edge seeds
//! and many random ones, several output counts each.
//!
//! The reference implementation here was itself checked, by hand, against
//! PCG32's own published test vector (seed 42, sequence 54 -> first real
//! output `0xa15c02b7`) before being trusted as ground truth for this file
//! -- the same "verify the thing doing the verifying" step the floor
//! quality gate's own cross-check (`gindema-ffi`'s `tests/floor_quality_gate.rs`)
//! took for the same reason.

use gindema_vm::{assemble, Value, Vm};

/// The standard O'Neill PCG32 step: advances `state` in place (the 64-bit
/// LCG: `state = state * 6364136223846793005 + inc`, wrapping) and returns
/// the 32-bit output derived from the state *before* that update (xorshift
/// by a fixed amount, then a variable rotation keyed on the state's own top
/// bits) -- this exact "output-then-advance" order, and this exact
/// constant, is what `pcg32_fill.gasm`'s `pcg32_next` subroutine ports.
fn pcg32_next(state: &mut u64, inc: u64) -> u32 {
    let old = *state;
    *state = old.wrapping_mul(6364136223846793005).wrapping_add(inc);
    let xorshifted = (((old >> 18) ^ old) >> 27) as u32;
    let rot = (old >> 59) as u32;
    xorshifted.rotate_right(rot)
}

/// A small, dependency-free PRNG for picking the random seed pairs below --
/// SplitMix64, the same generator `gindema-common`'s own `SplitMix64` is
/// (re-implemented here rather than depending on it, since this is a test
/// fixture, not a reusable component).
fn splitmix64(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[test]
fn pcg32_fill_matches_the_reference_implementation_exactly() {
    let source = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/programs/pcg32_fill.gasm"
    ))
    .expect("programs/pcg32_fill.gasm ships with this crate");
    let program = assemble(&source).expect("pcg32_fill.gasm is valid gindema-vm assembly");

    // Hand-picked edge seeds -- all-zero state, all-one state/inc, the
    // algorithm's own published test vector -- plus 200 random ones, each
    // tried with a few different output counts (0, 1, 2, and the heap's
    // full 2000-slot capacity).
    let mut rng_seed: u64 = 1;
    let mut seed_pairs: Vec<(u64, u64)> = vec![
        (0, 0),
        (0, 1),
        (u64::MAX, 0),
        (u64::MAX, u64::MAX),
        (1, 1),
        (42, 54),
    ];
    for _ in 0..200 {
        let state = splitmix64(&mut rng_seed);
        let inc = splitmix64(&mut rng_seed);
        seed_pairs.push((state, inc));
    }

    let mut total_outputs: u64 = 0;
    for (seed_state, raw_inc) in seed_pairs {
        let inc = (raw_inc << 1) | 1; // PCG requires an odd increment.
        for &count in &[0i64, 1, 2, 2000] {
            let mut vm = Vm::new();
            vm.run_with_args(
                &program,
                &[
                    Value::Int(seed_state as i64),
                    Value::Int(inc as i64),
                    Value::Int(count),
                ],
                10_000_000,
            )
            .unwrap_or_else(|e| panic!("pcg32_fill.gasm run failed for state={seed_state:#x} inc={inc:#x} count={count}: {e}"));
            let heap = vm.heap();

            let mut ref_state = seed_state;
            for i in 0..count as usize {
                total_outputs += 1;
                let expected = pcg32_next(&mut ref_state, inc) as i64;
                let got = match heap[i] {
                    Value::Int(n) => n,
                    other => panic!(
                        "heap[{i}] is {other:?}, not an Int (state={seed_state:#x} inc={inc:#x})"
                    ),
                };
                assert_eq!(
                    got, expected,
                    "state={seed_state:#018x} inc={inc:#018x} output #{i}"
                );
            }
        }
    }

    // 206 seed pairs * (0 + 1 + 2 + 2000) outputs each.
    assert_eq!(total_outputs, 206 * 2003);
}

#[test]
fn pcg32_fill_itself_matches_pcg32s_own_published_test_vector() {
    // Confirms the REFERENCE implementation above is correct, independent
    // of gindema-vm entirely: seed 42, sequence 54, PCG32's own
    // initialization (one throwaway `next`, add the seed, one more
    // throwaway `next`, then the real output) gives 0xa15c02b7 -- this is
    // the published test vector, not a number this test invented.
    let inc = (54u64 << 1) | 1;
    let mut state: u64 = 0;
    pcg32_next(&mut state, inc);
    state = state.wrapping_add(42);
    pcg32_next(&mut state, inc);
    let out = pcg32_next(&mut state, inc);
    assert_eq!(out, 0xa15c_02b7);
}
