//! Portable identity of the VM object, distinct from script storage offsets.
use super::{KcsProgram, Result, ScriptError, Vm};

impl Vm {
    pub fn native_context_identity(&self) -> Option<u32> { self.native_context_identity }

    /// Content identity for the loaded program's immutable instruction bytes.
    pub fn program_code_sha256(&self) -> Option<&str> {
        self.program().map(KcsProgram::code_sha256)
    }

    /// The host's object allocator supplies this identity. Moving the Rust VM
    /// or loading another program in the same object does not change it.
    pub fn bind_native_context_identity(&mut self, identity: u32) -> Result<()> {
        if identity == 0 || identity == u32::MAX
            || self.native_context_identity.is_some_and(|old| old != identity)
        {
            return Err(ScriptError::InvalidStructuredText {
                offset: 0, message: "invalid or conflicting native VM object identity",
            });
        }
        self.native_context_identity = Some(identity);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn shared_program_computes_an_identity_on_the_first_request() -> Result<()> {
        let program = Arc::new(KcsProgram::from_code(&[0x3b], vec![], 32)?);
        let mut first = Vm::default();
        let mut second = Vm::default();
        first.load_program(program.clone(), vec![])?;
        second.load_program(program.clone(), vec![])?;
        assert!(program.code_sha256.get().is_none());

        let digest = first.program_code_sha256().unwrap();
        assert_eq!(digest, crate::sha256(&[0x3b]));
        assert!(std::ptr::eq(digest, second.program_code_sha256().unwrap()));
        let equal = KcsProgram::from_code(&[0x3b], vec![], 32)?;
        assert_eq!(*program, equal);

        second.load_program(KcsProgram::from_code(&[0x3b, 0x3b], vec![], 32)?, vec![])?;
        assert_ne!(first.program_code_sha256(), second.program_code_sha256());
        Ok(())
    }
}
