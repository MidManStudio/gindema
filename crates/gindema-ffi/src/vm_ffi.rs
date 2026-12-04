// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-ffi.md, section "vm_ffi.rs"
// ============================================================================

//! C ABI over `gindema-vm`: load a program `gindema-cli assemble` (or
//! `ProgramBuilder`) produced, and run it against real caller-supplied
//! inputs. Deliberately generic — this crate ships no particular program;
//! which routine a game protects this way, and what its inputs and result
//! mean, is the integrator's own choice (see `docs/gindema-ffi.md`'s
//! Overview). Every value in and out is a plain `i64`: a program that
//! wants a bool result returns `0`/`1`, matching how `gindema-vm`'s own
//! comparison opcodes produce a `Value::Bool` that this layer also accepts
//! and converts the same way.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::slice;

use gindema_vm::{Value, Vm, VmError, DEFAULT_STEP_LIMIT};

use crate::status::{guard, GindemaStatus};

/// Opaque handle: see `gindema_vm_program_load`.
pub struct GindemaVmProgram(gindema_vm::Program);

/// Parses `data` (the bytes `gindema_vm::Program::to_bytes`/`gindema-cli
/// assemble` produced) into a program and writes a handle to `*out`. On
/// any failure, `*out` is left untouched.
///
/// Free with `gindema_vm_program_free`.
///
/// # Safety
/// `data` must be valid for `data_len` bytes, and `out` must be valid for
/// one pointer write.
#[no_mangle]
pub unsafe extern "C" fn gindema_vm_program_load(
    data: *const u8,
    data_len: usize,
    out: *mut *mut GindemaVmProgram,
) -> i32 {
    guard(|| {
        if data.is_null() || out.is_null() {
            return GindemaStatus::NullPointer.code();
        }
        // SAFETY: non-null, and valid per the function's own contract.
        let bytes = unsafe { slice::from_raw_parts(data, data_len) };
        let program = match gindema_vm::Program::from_bytes(bytes) {
            Ok(p) => p,
            Err(_) => return GindemaStatus::VmInvalidProgram.code(),
        };
        let handle = Box::new(GindemaVmProgram(program));
        // SAFETY: valid for one pointer write per the function's own contract.
        unsafe { *out = Box::into_raw(handle) };
        GindemaStatus::Ok.code()
    })
}

/// How many local slots `program` declares — the most `args` a call to
/// `gindema_vm_run_i64` against it can usefully pass (see
/// `gindema_vm::Vm::run_with_args`: more than this is rejected, fewer
/// zero-fills the rest). `0` if `program` is null.
///
/// # Safety
/// `program`, if non-null, must be a live value `gindema_vm_program_load`
/// returned.
#[no_mangle]
pub unsafe extern "C" fn gindema_vm_program_local_count(program: *const GindemaVmProgram) -> i32 {
    catch_unwind(AssertUnwindSafe(|| {
        if program.is_null() {
            0
        } else {
            // SAFETY: non-null, and live per the function's own contract.
            i32::from(unsafe { (*program).0.local_count() })
        }
    }))
    .unwrap_or(0)
}

/// Runs `program` with `args` seeding its locals (`args[i]` becomes local
/// slot `i`; a slot past the end of `args` starts at `0`, exactly like
/// `gindema_vm::Vm::run_with_args`) and writes whatever is left on top of
/// the stack to `*out` as an `i64` (a `Bool` result becomes `0`/`1`).
///
/// A fresh `Vm` is used for each call — cheap (an empty `Vec`) and avoids a
/// caller having to manage yet another handle's lifetime for what is, from
/// the C side, a single pure function call.
///
/// # Safety
/// `program` must be a live value `gindema_vm_program_load` returned.
/// `args` must be valid for `args_len` `i64`s (or null if `args_len` is
/// `0`). `out` must be valid for one `i64` write.
#[no_mangle]
pub unsafe extern "C" fn gindema_vm_run_i64(
    program: *const GindemaVmProgram,
    args: *const i64,
    args_len: usize,
    out: *mut i64,
) -> i32 {
    guard(|| {
        if program.is_null() || out.is_null() || (args.is_null() && args_len > 0) {
            return GindemaStatus::NullPointer.code();
        }
        // SAFETY: non-null, and live per the function's own contract.
        let program = unsafe { &(*program).0 };
        let args_slice = if args_len == 0 {
            &[][..]
        } else {
            // SAFETY: valid for args_len i64s per the function's own
            // contract (args_len is 0 whenever args is null, checked above).
            unsafe { slice::from_raw_parts(args, args_len) }
        };
        let values: Vec<Value> = args_slice.iter().map(|&n| Value::Int(n)).collect();

        let mut vm = Vm::new();
        let result = match vm.run_with_args(program, &values, DEFAULT_STEP_LIMIT) {
            Ok(r) => r,
            Err(VmError::TooManyArgs { .. }) => return GindemaStatus::VmTooManyArgs.code(),
            Err(VmError::StepLimitExceeded) => return GindemaStatus::VmStepLimitExceeded.code(),
            Err(_) => return GindemaStatus::VmProgramError.code(),
        };
        let as_i64 = match result {
            Some(Value::Int(n)) => n,
            Some(Value::Bool(b)) => i64::from(b),
            Some(Value::Float(_)) | None => return GindemaStatus::VmNoResult.code(),
        };
        // SAFETY: valid for one i64 write per the function's own contract.
        unsafe { *out = as_i64 };
        GindemaStatus::Ok.code()
    })
}

/// Frees a program. Safe to call with null (does nothing).
///
/// # Safety
/// `program`, if non-null, must be a live value `gindema_vm_program_load`
/// returned, and must not be used (including freed again) afterward.
#[no_mangle]
pub unsafe extern "C" fn gindema_vm_program_free(program: *mut GindemaVmProgram) {
    let _ = catch_unwind(AssertUnwindSafe(|| {
        if program.is_null() {
            return;
        }
        // SAFETY: non-null, live per the function's own contract, and not
        // used again after this (the caller's contract).
        let _ = unsafe { Box::from_raw(program) };
    }));
}

#[cfg(test)]
mod tests {
    use super::*;
    use gindema_vm::assemble;

    fn add_two_locals_program() -> *mut GindemaVmProgram {
        let program = assemble(".locals 2\nload_local 0\nload_local 1\nadd\nhalt\n").unwrap();
        let bytes = program.to_bytes();
        let mut out: *mut GindemaVmProgram = std::ptr::null_mut();
        let status = unsafe { gindema_vm_program_load(bytes.as_ptr(), bytes.len(), &mut out) };
        assert_eq!(status, GindemaStatus::Ok.code());
        assert!(!out.is_null());
        out
    }

    #[test]
    fn load_run_free_round_trips_a_real_program() {
        let handle = add_two_locals_program();
        assert_eq!(unsafe { gindema_vm_program_local_count(handle) }, 2);

        let args = [7i64, 35i64];
        let mut out: i64 = -1;
        let status = unsafe { gindema_vm_run_i64(handle, args.as_ptr(), args.len(), &mut out) };
        assert_eq!(status, GindemaStatus::Ok.code());
        assert_eq!(out, 42);

        unsafe { gindema_vm_program_free(handle) };
    }

    #[test]
    fn run_with_fewer_args_than_locals_zero_fills_the_rest() {
        let handle = add_two_locals_program();
        let args = [9i64];
        let mut out: i64 = -1;
        let status = unsafe { gindema_vm_run_i64(handle, args.as_ptr(), args.len(), &mut out) };
        assert_eq!(status, GindemaStatus::Ok.code());
        assert_eq!(out, 9);
        unsafe { gindema_vm_program_free(handle) };
    }

    #[test]
    fn too_many_args_is_reported_not_panicked() {
        let handle = add_two_locals_program();
        let args = [1i64, 2, 3];
        let mut out: i64 = -1;
        let status = unsafe { gindema_vm_run_i64(handle, args.as_ptr(), args.len(), &mut out) };
        assert_eq!(status, GindemaStatus::VmTooManyArgs.code());
        unsafe { gindema_vm_program_free(handle) };
    }

    #[test]
    fn a_bool_result_becomes_zero_or_one() {
        let program = assemble(".locals 2\nload_local 0\nload_local 1\nlt\nhalt\n").unwrap();
        let bytes = program.to_bytes();
        let mut out: *mut GindemaVmProgram = std::ptr::null_mut();
        unsafe { gindema_vm_program_load(bytes.as_ptr(), bytes.len(), &mut out) };

        let args = [3i64, 10i64];
        let mut result: i64 = -1;
        let status = unsafe { gindema_vm_run_i64(out, args.as_ptr(), args.len(), &mut result) };
        assert_eq!(status, GindemaStatus::Ok.code());
        assert_eq!(result, 1);

        let args_false = [10i64, 3i64];
        let status2 =
            unsafe { gindema_vm_run_i64(out, args_false.as_ptr(), args_false.len(), &mut result) };
        assert_eq!(status2, GindemaStatus::Ok.code());
        assert_eq!(result, 0);

        unsafe { gindema_vm_program_free(out) };
    }

    #[test]
    fn invalid_bytes_are_reported_not_panicked() {
        let garbage = [0xFFu8; 8];
        let mut out: *mut GindemaVmProgram = std::ptr::null_mut();
        let status = unsafe { gindema_vm_program_load(garbage.as_ptr(), garbage.len(), &mut out) };
        assert_eq!(status, GindemaStatus::VmInvalidProgram.code());
        assert!(out.is_null());
    }

    #[test]
    fn null_pointers_are_reported_not_dereferenced() {
        let mut out: *mut GindemaVmProgram = std::ptr::null_mut();
        assert_eq!(
            unsafe { gindema_vm_program_load(std::ptr::null(), 0, &mut out) },
            GindemaStatus::NullPointer.code()
        );
        assert_eq!(
            unsafe { gindema_vm_program_local_count(std::ptr::null()) },
            0
        );
        unsafe { gindema_vm_program_free(std::ptr::null_mut()) }; // must not crash
    }

    #[test]
    fn a_program_that_leaves_nothing_on_the_stack_is_no_result() {
        let program = assemble(".locals 0\nhalt\n").unwrap();
        let bytes = program.to_bytes();
        let mut out: *mut GindemaVmProgram = std::ptr::null_mut();
        unsafe { gindema_vm_program_load(bytes.as_ptr(), bytes.len(), &mut out) };
        let mut result: i64 = -1;
        let status = unsafe { gindema_vm_run_i64(out, std::ptr::null(), 0, &mut result) };
        assert_eq!(status, GindemaStatus::VmNoResult.code());
        unsafe { gindema_vm_program_free(out) };
    }
}
