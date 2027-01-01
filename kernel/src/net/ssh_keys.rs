//! Bounded parsing of a single OpenSSH Ed25519 public key. No cryptographic
//! verification is performed here. SSH authentication verifies signatures.
use base64ct::{Base64, Encoding};

pub const MAX_AUTHORIZED_KEY_BYTES: usize = 1024;

pub fn authorized_key(input: &[u8]) -> Result<[u8; 32], ()> {
    if input.len() > MAX_AUTHORIZED_KEY_BYTES
        || input.iter().any(|b| b.is_ascii_control() && !matches!(b, b'\t' | b'\r' | b'\n'))
    {
        return Err(());
    }
    let text = core::str::from_utf8(input).map_err(|_| ())?;
    let mut lines = text.lines().filter(|line| {
        !line.trim().is_empty() && !line.trim_start().starts_with('#')
    });
    let line = lines.next().ok_or(())?;
    if lines.next().is_some() { return Err(()); }
    let mut fields = line.split_whitespace();
    if fields.next() != Some("ssh-ed25519") { return Err(()); }
    let encoded = fields.next().ok_or(())?;
    // A 51-byte SSH blob has exactly 68 base64 characters without padding.
    if encoded.len() != 68 { return Err(()); }
    let mut binary = [0; 51];
    let blob = Base64::decode(encoded, &mut binary).map_err(|_| ())?;
    if blob.len() != 51 || &blob[..19] != b"\0\0\0\x0bssh-ed25519\0\0\0\x20" {
        return Err(());
    }
    blob[19..].try_into().map_err(|_| ())
}
