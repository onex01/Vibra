use rand_core::{CryptoRng, UnwrapErr};
#[allow(unused_imports)]
use {
    crate::error::{Error, Result, TrapBug},
    log::{debug, error, info, log, trace, warn},
};

pub(crate) fn rng() -> impl CryptoRng {
    UnwrapErr(getrandom::SysRng)
}

pub fn fill_random(buf: &mut [u8]) -> Result<(), Error> {
    getrandom::fill(buf).map_err(|_| Error::msg("RNG failed"))
}

/// Bridge the fallible system RNG to dalek's infallible 32-byte constructor.
/// All entropy is obtained before entering the constructor. No random stream
/// expansion takes place here, and an entropy failure remains a Result.
pub(crate) fn ephemeral_key() -> Result<x25519_dalek::EphemeralSecret, Error> {
    use rand_core::{Infallible, Rng, TryCryptoRng, TryRng};
    use zeroize::{Zeroize, ZeroizeOnDrop};
    #[derive(ZeroizeOnDrop)]
    struct Bytes { bytes: [u8; 32], offset: usize }
    impl TryRng for Bytes {
        type Error = Infallible;
        fn try_next_u32(&mut self) -> core::result::Result<u32, Infallible> {
            let mut b = [0; 4]; self.fill_bytes(&mut b); Ok(u32::from_le_bytes(b))
        }
        fn try_next_u64(&mut self) -> core::result::Result<u64, Infallible> {
            let mut b = [0; 8]; self.fill_bytes(&mut b); Ok(u64::from_le_bytes(b))
        }
        fn try_fill_bytes(&mut self, out: &mut [u8]) -> core::result::Result<(), Infallible> {
            // x25519-dalek 3.0 consumes exactly 32 bytes once.
            let end = self.offset.checked_add(out.len()).expect("entropy request overflow");
            assert!(end <= self.bytes.len(), "unexpected dalek entropy request");
            out.copy_from_slice(&self.bytes[self.offset..end]);
            self.bytes[self.offset..end].zeroize();
            self.offset = end;
            Ok(())
        }
    }
    impl TryCryptoRng for Bytes {}
    let mut bytes = Bytes { bytes: [0;32], offset: 0 };
    fill_random(&mut bytes.bytes)?;
    Ok(x25519_dalek::EphemeralSecret::random_from_rng(&mut bytes))
}
