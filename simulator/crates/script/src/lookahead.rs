//! Conservative inspection of literal argument pushes preceding one native call.
use super::*;
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaticNativeCall { pub index: u32, pub arguments: Vec<u8> }

pub(super) struct StaticNativePlan { index: u32, bytes: usize, pushed: Vec<u8> }

impl Vm {
    /// Inspect one native boundary; every call is a barrier because its result
    /// or callbacks can affect subsequent argument construction.
    pub fn static_native_lookahead(&self) -> Option<StaticNativeCall> {
        let mut arguments = Vec::new();
        let index = self.static_native_lookahead_into(&mut arguments)?;
        Some(StaticNativeCall { index, arguments })
    }

    /// Reuse caller storage for polling a stopped interpreter. Only literal
    /// pushes are cached. The active stack is sampled on every observation.
    pub fn static_native_lookahead_into(&self, arguments: &mut Vec<u8>) -> Option<u32> {
        arguments.clear();
        let available = self.sp.checked_sub(self.frame_top)?;
        let mut cached = self.static_lookahead.borrow_mut();
        if cached.as_ref().is_none_or(|(pc, _)| *pc != self.instruction_pointer) {
            *cached = Some((self.instruction_pointer, self.static_native_plan()));
        }
        let plan = cached.as_ref()?.1.as_ref()?;
        let total = available.checked_add(plan.pushed.len())?;
        if available > 4096 || (!plan.pushed.is_empty() && total - 4 >= 4096) || plan.bytes > total { return None; }
        arguments.reserve(plan.bytes);
        if plan.bytes > plan.pushed.len() {
            let existing = plan.bytes - plan.pushed.len();
            if existing > available { return None; }
            arguments.extend_from_slice(self.memory.get(self.sp - existing..self.sp)?);
            arguments.extend_from_slice(&plan.pushed);
        } else {
            arguments.extend_from_slice(&plan.pushed[plan.pushed.len() - plan.bytes..]);
        }
        Some(plan.index)
    }

    fn static_native_plan(&self) -> Option<StaticNativePlan> {
        let program = self.program.as_ref()?;
        let start = program.instructions.binary_search_by_key(&self.instruction_pointer, |i| i.offset).ok()?;
        let mut pushed = Vec::new();
        for instruction in program.instructions.iter().skip(start).take(128) {
            let immediate = |operand: &Operand| (operand.flags.bits() == 3).then_some(operand.payload);
            match instruction.opcode {
                0x00 => {},
                0x2e => pushed.extend_from_slice(&immediate(instruction.operands.first()?)?.to_le_bytes()),
                NATIVE_CALL_OPCODE => {
                    let index = immediate(instruction.operands.first()?)?;
                    let bytes = immediate(instruction.operands.get(1)?)? as usize;
                    return Some(StaticNativePlan { index, bytes, pushed });
                }
                _ => return None,
            }
        }
        None
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn push(code: &mut Vec<u8>, value: u32) {
        code.extend_from_slice(&[0x2e, 3]); code.extend_from_slice(&value.to_le_bytes());
    }
    fn call(code: &mut Vec<u8>, index: u32, bytes: u32) {
        code.extend_from_slice(&[0x2b, 3]); code.extend_from_slice(&index.to_le_bytes());
        code.push(3); code.extend_from_slice(&bytes.to_le_bytes());
    }
    #[test]
    fn static_native_lookahead_reads_literal_native_arguments_without_running() {
        let mut code = Vec::new();
        push(&mut code, 12); push(&mut code, 34); call(&mut code, 435, 8);
        let vm = Vm::from_program(KcsProgram::from_code(&code, vec![0;64], 512).unwrap()).unwrap();
        let before = vm.instruction_pointer;
        assert_eq!(vm.static_native_lookahead(), Some(StaticNativeCall { index: 435,
            arguments: [12u32.to_le_bytes(),34u32.to_le_bytes()].concat() }));
        assert_eq!(before, vm.instruction_pointer);
        assert!(vm.stack_bytes().is_empty());
    }
    #[test]
    fn static_native_lookahead_stops_at_write_branch_and_nonliteral_push() {
        for barrier in [vec![0x3b], vec![0x2e,0x43,0,0,0,0], vec![0x29,3,0,0,0,0]] {
            let mut code=barrier;
            call(&mut code,435,0);
            let vm=Vm::from_program(KcsProgram::from_code(&code,vec![0;64],512).unwrap()).unwrap();
            assert!(vm.static_native_lookahead().is_none());
        }
    }

    #[test]
    fn polling_lookahead_reuses_storage_but_rereads_live_stack_arguments() {
        let mut code = Vec::new();
        push(&mut code, 34);
        call(&mut code, 435, 8);
        let mut vm = Vm::from_program(KcsProgram::from_code(&code, vec![0; 64], 512).unwrap()).unwrap();
        let mut args = Vec::with_capacity(8);
        let allocation = args.as_ptr();
        let stack = vm.sp;
        vm.sp += 4;
        for value in [21u32, 37] {
            vm.memory[stack..stack + 4].copy_from_slice(&value.to_le_bytes());
            assert_eq!(vm.static_native_lookahead_into(&mut args), Some(435));
            assert_eq!(allocation, args.as_ptr());
            assert_eq!(args, [value.to_le_bytes(), 34u32.to_le_bytes()].concat());
        }
        vm.sp = stack;
        assert_eq!(vm.static_native_lookahead_into(&mut args), None);
        assert!(args.is_empty());
    }
}
