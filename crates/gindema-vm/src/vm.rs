// ============================================================================
// NOTICE: Full documentation, design decisions, and fix history for this file
// live in docs/gindema-vm.md, section "vm.rs"
// ============================================================================

use gindema_bits::BitReader;

use crate::error::VmError;
use crate::fluff::skip_fluff;
use crate::opcode::{OpCode, CONST_INDEX_WIDTH, JUMP_TARGET_WIDTH, LOCAL_SLOT_WIDTH, OPCODE_WIDTH};
use crate::program::Program;
use crate::value::Value;

/// A safety net against a runaway unbounded loop in a malformed or
/// adversarial program — not an architectural limit on legitimate ones.
/// [`Vm::run`] uses this; call [`Vm::run_with_step_limit`] directly for a
/// different bound.
pub const DEFAULT_STEP_LIMIT: u64 = 10_000_000;

/// A safety net against unbounded recursion via [`OpCode::Call`] — not an
/// architectural limit on legitimate (non-recursive) call chains, which this
/// first version of `Call`/`Return` doesn't support deep nesting of anyway
/// (no per-call frames: see `docs/gindema-vm.md`'s "v2: call/return"
/// section). [`VmError::CallStackOverflow`] past this depth.
pub const MAX_CALL_DEPTH: usize = 1024;

/// The gindema-vm interpreter: a stack machine that decodes and executes a
/// [`Program`]'s bit-packed instruction stream one instruction at a time.
///
/// Holds only the value stack between runs — a fresh local-slot array, heap
/// (sized from [`Program::heap_size`]), and return-address stack (for
/// [`OpCode::Call`]/[`OpCode::Return`]) are each allocated per [`Vm::run`]
/// call, so one `Vm` can run multiple (unrelated) programs in sequence.
#[derive(Debug, Default)]
pub struct Vm {
    stack: Vec<Value>,
    /// The most recent run's heap — see [`Vm::heap`]. Empty before any run,
    /// or if the program it last ran declared no heap at all.
    heap: Vec<Value>,
    /// The number of instructions the most recent [`Vm::run_with_args`] call
    /// actually executed — `0` before any run. Exposed via
    /// [`Vm::last_step_count`] mainly for benchmarking (see
    /// `gindema-cli`'s `bench` subcommand): a `Program`'s own static size
    /// says nothing about how many instructions a loop-heavy run of it
    /// actually executes.
    steps: u64,
}

impl Vm {
    /// Creates a `Vm` with an empty stack.
    pub fn new() -> Self {
        Self::default()
    }

    /// The current stack contents — exposed mainly for tests and debugging
    /// tools; a running program only ever sees its own top of stack.
    pub fn stack(&self) -> &[Value] {
        &self.stack
    }

    /// The number of instructions the most recent [`Vm::run`]/
    /// [`Vm::run_with_step_limit`]/[`Vm::run_with_args`] call executed, or
    /// `0` if this `Vm` has never run anything. See the struct-level docs.
    pub fn last_step_count(&self) -> u64 {
        self.steps
    }

    /// The heap contents left behind by the most recent [`Vm::run`]/
    /// [`Vm::run_with_step_limit`]/[`Vm::run_with_args`] call — the only
    /// way to read back what a program's own [`OpCode::StoreHeap`]s wrote,
    /// since (unlike the single value [`Vm::run_with_args`] returns) heap
    /// contents are never put on the stack for the caller to receive
    /// directly. Its length is always exactly the `Program`'s own
    /// [`Program::heap_size`] (zero if it ran a heap-less program, or if
    /// this `Vm` has never run anything).
    pub fn heap(&self) -> &[Value] {
        &self.heap
    }

    /// Runs `program` to completion (a `Halt` instruction, or the stream
    /// running out) and returns whatever is left on top of the stack, if
    /// anything. Uses [`DEFAULT_STEP_LIMIT`] as a runaway-loop safety net —
    /// see [`Vm::run_with_step_limit`] to change that. Every local starts at
    /// `Value::Int(0)` — see [`Vm::run_with_args`] to seed them instead.
    pub fn run(&mut self, program: &Program) -> Result<Option<Value>, VmError> {
        self.run_with_step_limit(program, DEFAULT_STEP_LIMIT)
    }

    /// Same as [`Vm::run`], with an explicit cap on the number of
    /// instructions executed before giving up with
    /// [`VmError::StepLimitExceeded`].
    pub fn run_with_step_limit(
        &mut self,
        program: &Program,
        step_limit: u64,
    ) -> Result<Option<Value>, VmError> {
        self.run_with_args(program, &[], step_limit)
    }

    /// Same as [`Vm::run_with_step_limit`], but `args` seeds the program's
    /// locals before it starts: `args[i]` becomes the initial value of local
    /// slot `i`, for every slot `args` has a value for. Any remaining slot
    /// (`args` shorter than [`Program::local_count`], including the empty
    /// slice [`Vm::run`]/[`Vm::run_with_step_limit`] pass) starts at
    /// `Value::Int(0)`, exactly as before this existed.
    ///
    /// This is how a caller — gindema-ffi's C ABI, in particular — passes
    /// real inputs into a program instead of only ever running it against
    /// whatever constants were compiled into it: a program meant to be
    /// called like a function declares one local per parameter and reads
    /// them with `LoadLocal` at the slots `args` fills.
    ///
    /// Errors with [`VmError::TooManyArgs`] if `args` has more values than
    /// the program has locals — this is almost certainly the wrong program
    /// or the wrong argument list, not something to silently truncate.
    ///
    /// Transparently skips state-dependent fluff bits if `program` carries
    /// any (see `docs/gindema-vm.md`'s `fluff.rs` section) — nothing about
    /// running a fluffed program looks different from the caller's side.
    pub fn run_with_args(
        &mut self,
        program: &Program,
        args: &[Value],
        step_limit: u64,
    ) -> Result<Option<Value>, VmError> {
        let local_count = program.local_count() as usize;
        if args.len() > local_count {
            return Err(VmError::TooManyArgs {
                given: args.len(),
                local_count,
            });
        }
        let mut locals = vec![Value::Int(0); local_count];
        locals[..args.len()].copy_from_slice(args);
        self.heap = vec![Value::Int(0); program.heap_size() as usize];
        let mut call_stack: Vec<u64> = Vec::new();
        let mut reader = BitReader::new(&program.code);
        self.steps = 0;

        loop {
            if self.steps >= step_limit {
                return Err(VmError::StepLimitExceeded);
            }
            self.steps += 1;

            skip_fluff(&mut reader, program)?;
            let opcode_byte = reader.read_bits(OPCODE_WIDTH)? as u8;
            let opcode = program
                .opcode_map()
                .decode(opcode_byte)
                .ok_or(VmError::InvalidOpcode(opcode_byte))?;

            match opcode {
                OpCode::Halt => break,
                OpCode::Pop => {
                    self.pop()?;
                }
                OpCode::Dup => {
                    let top = *self.stack.last().ok_or(VmError::StackUnderflow)?;
                    self.stack.push(top);
                }
                OpCode::Swap => {
                    let len = self.stack.len();
                    if len < 2 {
                        return Err(VmError::StackUnderflow);
                    }
                    self.stack.swap(len - 1, len - 2);
                }
                OpCode::Add => self.binary(Value::try_add)?,
                OpCode::Sub => self.binary(Value::try_sub)?,
                OpCode::Mul => self.binary(Value::try_mul)?,
                OpCode::Div => self.binary(Value::try_div)?,
                OpCode::Neg => {
                    let a = self.pop()?;
                    self.stack.push(a.try_neg()?);
                }
                OpCode::Not => {
                    let a = self.pop()?;
                    self.stack.push(a.try_not()?);
                }
                OpCode::Eq => {
                    let b = self.pop()?;
                    let a = self.pop()?;
                    self.stack.push(a.eq_value(b));
                }
                OpCode::Lt => self.binary(Value::try_lt)?,
                OpCode::LoadConst => {
                    let idx = reader.read_bits(CONST_INDEX_WIDTH)? as u16;
                    let value = *program
                        .constants()
                        .get(idx as usize)
                        .ok_or(VmError::InvalidConstIndex(idx))?;
                    self.stack.push(value);
                }
                OpCode::LoadLocal => {
                    let slot = reader.read_bits(LOCAL_SLOT_WIDTH)? as u8;
                    let value = *locals
                        .get(slot as usize)
                        .ok_or(VmError::InvalidLocalSlot(slot))?;
                    self.stack.push(value);
                }
                OpCode::StoreLocal => {
                    let slot = reader.read_bits(LOCAL_SLOT_WIDTH)? as u8;
                    let value = self.pop()?;
                    let dst = locals
                        .get_mut(slot as usize)
                        .ok_or(VmError::InvalidLocalSlot(slot))?;
                    *dst = value;
                }
                OpCode::Jump => {
                    let target = reader.read_bits(JUMP_TARGET_WIDTH)?;
                    reader.seek_to_bit(target)?;
                }
                OpCode::JumpIfFalse => {
                    let target = reader.read_bits(JUMP_TARGET_WIDTH)?;
                    let cond = self.pop()?;
                    let cond = cond.as_bool().ok_or(VmError::TypeMismatch)?;
                    if !cond {
                        reader.seek_to_bit(target)?;
                    }
                }
                OpCode::LoadHeap => {
                    let addr = self.pop()?;
                    let idx = heap_index(addr, self.heap.len())?;
                    self.stack.push(self.heap[idx]);
                }
                OpCode::StoreHeap => {
                    let addr = self.pop()?;
                    let value = self.pop()?;
                    let idx = heap_index(addr, self.heap.len())?;
                    self.heap[idx] = value;
                }
                OpCode::Call => {
                    let target = reader.read_bits(JUMP_TARGET_WIDTH)?;
                    if call_stack.len() >= MAX_CALL_DEPTH {
                        return Err(VmError::CallStackOverflow);
                    }
                    call_stack.push(reader.bit_pos());
                    reader.seek_to_bit(target)?;
                }
                OpCode::Return => {
                    let return_addr = call_stack.pop().ok_or(VmError::CallStackUnderflow)?;
                    reader.seek_to_bit(return_addr)?;
                }
                OpCode::AddWrap => self.binary(Value::wrapping_add)?,
                OpCode::MulWrap => self.binary(Value::wrapping_mul)?,
                OpCode::And => self.binary(Value::try_bit_and)?,
                OpCode::Or => self.binary(Value::try_bit_or)?,
                OpCode::Xor => self.binary(Value::try_bit_xor)?,
                OpCode::Shl => self.binary(Value::try_shift_left)?,
                OpCode::Shr => self.binary(Value::try_shift_right)?,
                OpCode::RotL => self.binary(Value::rotl)?,
                OpCode::RotR => self.binary(Value::rotr)?,
                OpCode::SubWrap => self.binary(Value::wrapping_sub)?,
                OpCode::UDiv => self.binary(Value::try_udiv)?,
                OpCode::URem => self.binary(Value::try_urem)?,
            }
        }

        Ok(self.stack.pop())
    }

    fn pop(&mut self) -> Result<Value, VmError> {
        self.stack.pop().ok_or(VmError::StackUnderflow)
    }

    /// Pops `b` then `a` and pushes `f(a, b)` — the shared shape of every
    /// binary operator.
    fn binary(
        &mut self,
        f: impl FnOnce(Value, Value) -> Result<Value, VmError>,
    ) -> Result<(), VmError> {
        let b = self.pop()?;
        let a = self.pop()?;
        self.stack.push(f(a, b)?);
        Ok(())
    }
}

/// Validates a popped [`OpCode::LoadHeap`]/[`OpCode::StoreHeap`] address and
/// converts it to a plain `usize` index — shared by both opcodes' handlers
/// in [`Vm::run_with_args`].
///
/// # Errors
/// [`VmError::TypeMismatch`] if `addr` isn't `Value::Int`.
/// [`VmError::InvalidHeapAddr`] if it is, but is negative or `>= heap_len`.
fn heap_index(addr: Value, heap_len: usize) -> Result<usize, VmError> {
    match addr {
        Value::Int(i) if i >= 0 && (i as u64) < heap_len as u64 => Ok(i as usize),
        Value::Int(i) => Err(VmError::InvalidHeapAddr(i)),
        Value::Float(_) | Value::Bool(_) => Err(VmError::TypeMismatch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::program::ProgramBuilder;

    #[test]
    fn arithmetic_leaves_the_result_on_top() {
        // (2 + 3) * 4 == 20
        let mut b = ProgramBuilder::new(0);
        let two = b.add_const(Value::Int(2)).unwrap();
        let three = b.add_const(Value::Int(3)).unwrap();
        let four = b.add_const(Value::Int(4)).unwrap();
        b.load_const(two)
            .load_const(three)
            .add()
            .load_const(four)
            .mul()
            .halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(20)));
    }

    #[test]
    fn locals_round_trip_through_store_and_load() {
        let mut b = ProgramBuilder::new(1);
        let five = b.add_const(Value::Int(5)).unwrap();
        b.load_const(five)
            .store_local(0)
            .load_local(0)
            .load_local(0)
            .add()
            .halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(10)));
    }

    #[test]
    fn run_with_args_seeds_locals_the_caller_passes() {
        // local 0 + local 1, with both supplied as arguments rather than compiled in.
        let mut b = ProgramBuilder::new(2);
        b.load_local(0).load_local(1).add().halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        let result = vm
            .run_with_args(
                &program,
                &[Value::Int(7), Value::Int(35)],
                DEFAULT_STEP_LIMIT,
            )
            .unwrap();
        assert_eq!(result, Some(Value::Int(42)));
    }

    #[test]
    fn run_with_args_zero_fills_locals_past_the_given_args() {
        // local 0 (given) + local 1 (not given, must default to 0, same as run()'s own behaviour).
        let mut b = ProgramBuilder::new(2);
        b.load_local(0).load_local(1).add().halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        let result = vm
            .run_with_args(&program, &[Value::Int(9)], DEFAULT_STEP_LIMIT)
            .unwrap();
        assert_eq!(result, Some(Value::Int(9)));
    }

    #[test]
    fn run_with_args_rejects_more_args_than_locals() {
        let program = ProgramBuilder::new(1).halt().build().unwrap();
        let mut vm = Vm::new();
        let err = vm
            .run_with_args(
                &program,
                &[Value::Int(1), Value::Int(2)],
                DEFAULT_STEP_LIMIT,
            )
            .unwrap_err();
        assert_eq!(
            err,
            VmError::TooManyArgs {
                given: 2,
                local_count: 1
            }
        );
    }

    #[test]
    fn run_and_run_with_step_limit_still_zero_fill_every_local() {
        // run()/run_with_step_limit() are now run_with_args(..., &[], ...) under the hood --
        // confirm that is still exactly the old all-zero-locals behaviour, not a regression.
        let mut b = ProgramBuilder::new(1);
        b.load_local(0).halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(0)));
        let mut vm2 = Vm::new();
        assert_eq!(
            vm2.run_with_step_limit(&program, DEFAULT_STEP_LIMIT)
                .unwrap(),
            Some(Value::Int(0))
        );
    }

    #[test]
    fn forward_jump_skips_the_dead_branch() {
        // if (3 == 4) { push 1 } else { push 2 } -- condition is false, so
        // the else branch's value (2) is what's left on the stack.
        let mut b = ProgramBuilder::new(0);
        let else_branch = b.new_label();
        let end = b.new_label();
        let one = b.add_const(Value::Int(1)).unwrap();
        let two = b.add_const(Value::Int(2)).unwrap();
        let three = b.add_const(Value::Int(3)).unwrap();
        let four = b.add_const(Value::Int(4)).unwrap();

        b.load_const(three).load_const(four).eq();
        b.jump_if_false(else_branch);
        b.load_const(one);
        b.jump(end);
        b.place_label(else_branch);
        b.load_const(two);
        b.place_label(end);
        b.halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(2)));
    }

    #[test]
    fn backward_jump_implements_a_counting_loop() {
        // local[0] = 0; while local[0] < 5 { local[0] = local[0] + 1 }; return local[0]
        let mut b = ProgramBuilder::new(1);
        let zero = b.add_const(Value::Int(0)).unwrap();
        let one = b.add_const(Value::Int(1)).unwrap();
        let five = b.add_const(Value::Int(5)).unwrap();

        b.load_const(zero).store_local(0);
        let loop_start = b.new_label();
        let loop_end = b.new_label();
        b.place_label(loop_start);
        b.load_local(0).load_const(five).lt();
        b.jump_if_false(loop_end);
        b.load_local(0).load_const(one).add().store_local(0);
        b.jump(loop_start);
        b.place_label(loop_end);
        b.load_local(0);
        b.halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(5)));
    }

    #[test]
    fn stack_underflow_is_reported_not_panicked() {
        let program = ProgramBuilder::new(0).add().halt().build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::StackUnderflow));
    }

    #[test]
    fn an_infinite_loop_hits_the_step_limit_instead_of_hanging() {
        let mut b = ProgramBuilder::new(0);
        let top = b.new_label();
        b.place_label(top);
        b.jump(top);
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(
            vm.run_with_step_limit(&program, 1_000),
            Err(VmError::StepLimitExceeded)
        );
    }

    #[test]
    fn heap_round_trips_a_value_through_a_computed_address() {
        // heap[local[0] + 1] = 99; return heap[2]  (local[0] = 1)
        let mut b = ProgramBuilder::new(1);
        b.with_heap(4);
        let one = b.add_const(Value::Int(1)).unwrap();
        let ninety_nine = b.add_const(Value::Int(99)).unwrap();
        b.load_const(one).store_local(0);
        // value, then address (address is popped first -- see StoreHeap's docs)
        b.load_const(ninety_nine);
        b.load_local(0).load_const(one).add();
        b.store_heap();
        b.load_const(one).load_const(one).add();
        b.load_heap();
        b.halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(99)));
    }

    #[test]
    fn heap_size_defaults_to_zero_so_any_address_is_out_of_range() {
        let mut b = ProgramBuilder::new(0);
        let zero = b.add_const(Value::Int(0)).unwrap();
        b.load_const(zero).load_heap().halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::InvalidHeapAddr(0)));
    }

    #[test]
    fn negative_or_too_large_heap_addresses_are_rejected() {
        let mut b = ProgramBuilder::new(0);
        b.with_heap(4);
        let neg_one = b.add_const(Value::Int(-1)).unwrap();
        b.load_const(neg_one).load_heap().halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::InvalidHeapAddr(-1)));

        let mut b = ProgramBuilder::new(0);
        b.with_heap(4);
        let four = b.add_const(Value::Int(4)).unwrap();
        b.load_const(four).load_heap().halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::InvalidHeapAddr(4)));
    }

    #[test]
    fn a_non_int_heap_address_is_a_type_mismatch() {
        let mut b = ProgramBuilder::new(0);
        b.with_heap(4);
        let t = b.add_const(Value::Bool(true)).unwrap();
        b.load_const(t).load_heap().halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::TypeMismatch));
    }

    #[test]
    fn heap_starts_zeroed_every_run_even_on_the_same_vm_instance() {
        let mut b = ProgramBuilder::new(0);
        b.with_heap(1);
        let zero = b.add_const(Value::Int(0)).unwrap();
        let five = b.add_const(Value::Int(5)).unwrap();
        b.load_const(five).load_const(zero).store_heap();
        b.load_const(zero).load_heap();
        b.halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(5)));
        // Running it again on the same Vm starts from a fresh heap, not the
        // 5 the previous run left behind (there's nothing to leave behind
        // anyway -- a fresh heap is allocated every run -- but this pins
        // that down as a real guarantee, not an accident).
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(5)));
    }

    #[test]
    fn heap_contents_are_readable_after_a_run() {
        // Fill heap[0..3] with 10, 20, 30 and leave them there.
        let mut b = ProgramBuilder::new(0);
        b.with_heap(3);
        let ten = b.add_const(Value::Int(10)).unwrap();
        let twenty = b.add_const(Value::Int(20)).unwrap();
        let thirty = b.add_const(Value::Int(30)).unwrap();
        let zero = b.add_const(Value::Int(0)).unwrap();
        let one = b.add_const(Value::Int(1)).unwrap();
        let two = b.add_const(Value::Int(2)).unwrap();
        b.load_const(ten).load_const(zero).store_heap();
        b.load_const(twenty).load_const(one).store_heap();
        b.load_const(thirty).load_const(two).store_heap();
        b.halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        vm.run(&program).unwrap();
        assert_eq!(vm.heap(), &[Value::Int(10), Value::Int(20), Value::Int(30)]);
    }

    #[test]
    fn heap_is_empty_before_any_run_and_for_a_heap_less_program() {
        let vm = Vm::new();
        assert_eq!(vm.heap(), &[]);

        let program = ProgramBuilder::new(0).halt().build().unwrap();
        let mut vm = Vm::new();
        vm.run(&program).unwrap();
        assert_eq!(vm.heap(), &[]);
    }

    #[test]
    fn call_and_return_implement_a_subroutine() {
        // A "double" subroutine: local[0] = local[0] + local[0]; return.
        // Call it once, halt with the doubled value on top.
        let mut b = ProgramBuilder::new(1);
        let seven = b.add_const(Value::Int(7)).unwrap();
        b.load_const(seven).store_local(0);
        let double = b.new_label();
        let after_call = b.new_label();
        b.call(double);
        b.jump(after_call);
        b.place_label(double);
        b.load_local(0).load_local(0).add().store_local(0);
        b.ret();
        b.place_label(after_call);
        b.load_local(0);
        b.halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(14)));
    }

    #[test]
    fn calling_the_same_subroutine_twice_in_a_row_works() {
        // Same "double" subroutine, called twice: 3 -> 6 -> 12.
        let mut b = ProgramBuilder::new(1);
        let three = b.add_const(Value::Int(3)).unwrap();
        b.load_const(three).store_local(0);
        let double = b.new_label();
        let after_first = b.new_label();
        let after_second = b.new_label();
        b.call(double);
        b.jump(after_first);
        b.place_label(double);
        b.load_local(0).load_local(0).add().store_local(0);
        b.ret();
        b.place_label(after_first);
        b.call(double);
        b.jump(after_second);
        b.place_label(after_second);
        b.load_local(0);
        b.halt();
        let program = b.build().unwrap();

        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(12)));
    }

    #[test]
    fn return_with_no_matching_call_is_reported_not_panicked() {
        let program = ProgramBuilder::new(0).ret().build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::CallStackUnderflow));
    }

    #[test]
    fn unbounded_recursive_call_hits_the_call_depth_limit() {
        // A subroutine that calls itself, forever -- MAX_CALL_DEPTH should
        // catch this long before DEFAULT_STEP_LIMIT would, and without
        // growing the return-address stack without bound in the meantime.
        let mut b = ProgramBuilder::new(0);
        let top = b.new_label();
        b.place_label(top);
        b.call(top);
        b.halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::CallStackOverflow));
    }

    #[test]
    fn wrapping_and_bitwise_opcodes_run_through_the_interpreter() {
        let mut b = ProgramBuilder::new(0);
        let max = b.add_const(Value::Int(i64::MAX)).unwrap();
        let one = b.add_const(Value::Int(1)).unwrap();
        b.load_const(max).load_const(one).add_wrap();
        b.halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(i64::MIN)));

        let mut b = ProgramBuilder::new(0);
        let twelve = b.add_const(Value::Int(0b1100)).unwrap();
        let ten = b.add_const(Value::Int(0b1010)).unwrap();
        b.load_const(twelve).load_const(ten).xor();
        b.halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(0b0110)));

        let mut b = ProgramBuilder::new(0);
        let one = b.add_const(Value::Int(1)).unwrap();
        let four = b.add_const(Value::Int(4)).unwrap();
        b.load_const(one).load_const(four).shl();
        b.halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(16)));
    }

    #[test]
    fn sub_wrap_and_udiv_urem_opcodes_run_through_the_interpreter() {
        let mut b = ProgramBuilder::new(0);
        let min = b.add_const(Value::Int(i64::MIN)).unwrap();
        let one = b.add_const(Value::Int(1)).unwrap();
        b.load_const(min).load_const(one).sub_wrap();
        b.halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program).unwrap(), Some(Value::Int(i64::MAX)));

        // -1's bit pattern is u64::MAX; unsigned-divided by 2, that's
        // u64::MAX / 2, which does not fit back in an i64 as a small
        // positive number the way a naive cast might suggest -- confirming
        // the interpreter actually goes through the unsigned path, not Div.
        let mut b = ProgramBuilder::new(0);
        let neg_one = b.add_const(Value::Int(-1)).unwrap();
        let two = b.add_const(Value::Int(2)).unwrap();
        b.load_const(neg_one).load_const(two).udiv();
        b.halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(
            vm.run(&program).unwrap(),
            Some(Value::Int((u64::MAX / 2) as i64))
        );

        let mut b = ProgramBuilder::new(0);
        let neg_one = b.add_const(Value::Int(-1)).unwrap();
        let two = b.add_const(Value::Int(2)).unwrap();
        b.load_const(neg_one).load_const(two).urem();
        b.halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(
            vm.run(&program).unwrap(),
            Some(Value::Int((u64::MAX % 2) as i64))
        );

        // Division by zero still errors, same as the signed opcodes.
        let mut b = ProgramBuilder::new(0);
        let five = b.add_const(Value::Int(5)).unwrap();
        let zero = b.add_const(Value::Int(0)).unwrap();
        b.load_const(five).load_const(zero).udiv();
        b.halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::DivisionByZero));
    }

    #[test]
    fn last_step_count_reports_steps_for_the_most_recent_run() {
        // halt alone is one instruction / one step.
        let program = ProgramBuilder::new(0).halt().build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.last_step_count(), 0);
        vm.run(&program).unwrap();
        assert_eq!(vm.last_step_count(), 1);

        // A five-iteration loop: body is 6 instructions/iteration, plus the
        // setup and the final failing condition check and the trailing load
        // and halt -- exact count isn't the point, just that it tracks a
        // real multi-step run and resets per call, not accumulating.
        let program = {
            let mut b = ProgramBuilder::new(1);
            let zero = b.add_const(Value::Int(0)).unwrap();
            let one = b.add_const(Value::Int(1)).unwrap();
            let five = b.add_const(Value::Int(5)).unwrap();
            b.load_const(zero).store_local(0);
            let top = b.new_label();
            let end = b.new_label();
            b.place_label(top);
            b.load_local(0).load_const(five).lt();
            b.jump_if_false(end);
            b.load_local(0).load_const(one).add().store_local(0);
            b.jump(top);
            b.place_label(end);
            b.load_local(0);
            b.halt();
            b.build().unwrap()
        };
        vm.run(&program).unwrap();
        let loop_steps = vm.last_step_count();
        assert!(
            loop_steps > 10,
            "a 5-iteration loop should take more than a handful of steps, got {loop_steps}"
        );
        // Running the trivial one-step program again drops it back down --
        // confirms this isn't an accumulating total across runs.
        vm.run(&ProgramBuilder::new(0).halt().build().unwrap())
            .unwrap();
        assert_eq!(vm.last_step_count(), 1);
    }

    #[test]
    fn invalid_const_and_local_indices_are_reported() {
        let mut b = ProgramBuilder::new(0);
        b.load_const(0).halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::InvalidConstIndex(0)));

        let mut b = ProgramBuilder::new(0);
        b.load_local(0).halt();
        let program = b.build().unwrap();
        let mut vm = Vm::new();
        assert_eq!(vm.run(&program), Err(VmError::InvalidLocalSlot(0)));
    }
}
