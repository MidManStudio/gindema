//! `programs/floor_quality_gate.gvasm` is a line-for-line port of Tower of
//! Babylon's `dungeon_generator.c` (`MeetsTargets`/`RouteMinFor`) — see
//! that file's own header comment for the exact C it was ported from.
//!
//! This test exercises it through the real public FFI
//! (`gindema_vm_program_load`/`gindema_vm_run_i64`/`gindema_vm_program_free`),
//! not `gindema_vm` directly, since that boundary is what Tower of
//! Babylon's own C code actually calls. The Rust reference function below
//! was cross-checked, once, by hand against a real compiled C program
//! implementing the identical formula across 57,024 input combinations —
//! 0 mismatches — before trusting it here; see `docs/gindema-ffi.md` for
//! that session.

// The crate's own [lib] name (Cargo.toml) is "gindema", not "gindema_ffi" --
// matching the one published library's own C-visible name.
use gindema::{gindema_vm_program_free, gindema_vm_program_load, gindema_vm_run_i64};

const SOURCE: &str = include_str!("../programs/floor_quality_gate.gvasm");

/// The same formula as `floor_quality_gate.gvasm`, in Rust, as the
/// independent reference this test checks the real bytecode against.
fn meets_targets_reference(path_length: i64, open_tiles: i64, w: i64, h: i64) -> i64 {
    let hall_area = (w - 2) * (h - 2);
    let route_min = 52 + (h - 45) * 7 / 6;
    i64::from(
        path_length >= route_min
            && open_tiles * 100 >= 55 * hall_area
            && open_tiles * 100 <= 90 * hall_area,
    )
}

fn run_quality_gate(path_length: i64, open_tiles: i64, w: i64, h: i64) -> i64 {
    let program = gindema_vm::assemble(SOURCE).expect("the checked-in .gvasm must assemble");
    let bytes = program.to_bytes();

    let mut handle = std::ptr::null_mut();
    // SAFETY: `bytes` is a valid slice for its own length, and `&mut handle`
    // is valid for one pointer write, per `gindema_vm_program_load`'s contract.
    let load_status = unsafe { gindema_vm_program_load(bytes.as_ptr(), bytes.len(), &mut handle) };
    assert_eq!(load_status, 0, "gindema_vm_program_load failed");

    let args = [path_length, open_tiles, w, h];
    let mut out: i64 = -1;
    // SAFETY: `handle` is the live value `gindema_vm_program_load` just
    // returned, `args` is valid for its own length, and `&mut out` is valid
    // for one i64 write, per `gindema_vm_run_i64`'s contract.
    let run_status = unsafe { gindema_vm_run_i64(handle, args.as_ptr(), args.len(), &mut out) };
    assert_eq!(run_status, 0, "gindema_vm_run_i64 failed");

    // SAFETY: `handle` is still the same live value, used here for the last
    // time, per `gindema_vm_program_free`'s contract.
    unsafe { gindema_vm_program_free(handle) };
    out
}

#[test]
fn matches_the_c_formula_on_realistic_and_edge_inputs() {
    // A representative sweep (realistic floor sizes, 45 is Tower of
    // Babylon's own FLOOR_TILES_MIN) plus the exact boundary points of
    // each of the three checks, where a one-off-by-one bug would show up
    // first if the port were wrong.
    let mut cases = Vec::new();
    for w in [45i64, 46, 64, 90, 127, 128] {
        for h in [45i64, 46, 64, 90, 127, 128] {
            let hall_area = (w - 2) * (h - 2);
            let route_min = 52 + (h - 45) * 7 / 6;
            // Manual ceiling division (`div_ceil` on signed integers isn't
            // stable on this project's toolchain): valid since both
            // operands are positive here (hall_area always is, w/h >= 45).
            let min_open = (55 * hall_area + 99) / 100;
            let max_open = (90 * hall_area) / 100;
            for path_length in [0, route_min - 1, route_min, route_min + 1, 500] {
                for open_tiles in [
                    0,
                    min_open.saturating_sub(1),
                    min_open,
                    (min_open + max_open) / 2,
                    max_open,
                    max_open + 1,
                    hall_area,
                ] {
                    cases.push((path_length, open_tiles, w, h));
                }
            }
        }
    }
    assert!(cases.len() > 1000, "sanity: this should be a real sweep");

    let mut checked = 0;
    for (path_length, open_tiles, w, h) in cases {
        let want = meets_targets_reference(path_length, open_tiles, w, h);
        let got = run_quality_gate(path_length, open_tiles, w, h);
        assert_eq!(
            got, want,
            "mismatch at pathLength={path_length} openTiles={open_tiles} w={w} h={h}"
        );
        checked += 1;
    }
    assert!(checked > 1000);
}

#[test]
fn a_known_good_floor_passes() {
    // w=h=45 (the minimum size): hallArea=1849, so the walkable band is
    // [1017, 1664] open tiles and the minimum path is 52 -- 1200/60 sits
    // comfortably inside both.
    assert_eq!(run_quality_gate(60, 1200, 45, 45), 1);
}

#[test]
fn a_too_short_path_fails_even_with_good_coverage() {
    assert_eq!(run_quality_gate(0, 1200, 45, 45), 0);
}

#[test]
fn too_little_open_space_fails() {
    assert_eq!(run_quality_gate(60, 0, 45, 45), 0);
}

#[test]
fn too_much_open_space_fails() {
    let hall_area = (45 - 2) * (45 - 2);
    assert_eq!(run_quality_gate(60, hall_area, 45, 45), 0);
}
