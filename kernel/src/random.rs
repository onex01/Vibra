//! Bounded CPU entropy source. Failure is propagated, never replaced by time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Unavailable,
    Failed,
}
pub fn available() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        unsafe { core::arch::x86_64::__cpuid(1).ecx & (1 << 30) != 0 }
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        false
    }
}
fn word() -> Option<u64> {
    #[cfg(target_arch = "x86_64")]
    for _ in 0..32 {
        let mut value = 0;
        if unsafe { core::arch::x86_64::_rdrand64_step(&mut value) } == 1 {
            return Some(value);
        }
        core::hint::spin_loop();
    }
    None
}
fn fill_from(out: &mut [u8], mut next: impl FnMut() -> Option<u64>) -> Result<(), Error> {
    for chunk in out.chunks_mut(8) {
        let Some(value) = next() else {
            out.fill(0);
            return Err(Error::Failed);
        };
        chunk.copy_from_slice(&value.to_le_bytes()[..chunk.len()]);
    }
    Ok(())
}
pub fn fill(out: &mut [u8]) -> Result<(), Error> {
    if out.is_empty() {
        return Ok(());
    }
    if !available() {
        out.fill(0);
        return Err(Error::Unavailable);
    }
    fill_from(out, word)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handles_unaligned_lengths_and_erases_partial_results_on_failure() {
        let mut data = [0; 19];
        fill_from(&mut data, || Some(0x0807060504030201)).unwrap();
        assert_eq!(&data[16..], &[1, 2, 3]);
        let mut calls = 0;
        assert_eq!(
            fill_from(&mut data, || {
                calls += 1;
                (calls == 1).then_some(42)
            }),
            Err(Error::Failed)
        );
        assert_eq!(data, [0; 19]);
        fill_from(&mut [], || panic!("empty fill used entropy")).unwrap();
    }
}
