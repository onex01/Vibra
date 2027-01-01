#[path = "../kernel/src/net/ssh_keys.rs"]
mod ssh_keys;

use base64ct::{Base64, Encoding};
use ssh_keys::{authorized_key, MAX_AUTHORIZED_KEY_BYTES};

fn blob() -> [u8; 51] {
    let mut blob = [0; 51];
    blob[..19].copy_from_slice(b"\0\0\0\x0bssh-ed25519\0\0\0\x20");
    for (i, byte) in blob[19..].iter_mut().enumerate() { *byte = i as u8; }
    blob
}
fn line(bytes: &[u8]) -> String {
    let mut out = [0; 256];
    format!("ssh-ed25519 {}", Base64::encode(bytes, &mut out).unwrap())
}
#[test]
fn standard_key_comments_blank_lines_and_crlf_are_accepted() {
    let key = line(&blob());
    let expected: [u8; 32] = core::array::from_fn(|i| i as u8);
    assert_eq!(authorized_key(key.as_bytes()), Ok(expected));
    let text = format!("\r\n  # header\r\n\t{key}\tclient@host comment\r\n # footer\r\n");
    assert_eq!(authorized_key(text.as_bytes()), Ok(expected));
}
#[test]
fn missing_keys_options_wrong_algorithms_and_multiple_keys_are_rejected() {
    let valid = line(&blob());
    for text in [String::new(), "\n # comment\n".into(), "ssh-ed25519".into(),
                 valid.replacen("ssh-ed25519", "ssh-rsa", 1),
                 format!("restrict {valid}"), format!("{valid}\n{valid}"),
                 format!("{valid}\nunsupported key")] {
        assert!(authorized_key(text.as_bytes()).is_err(), "{text:?}");
    }
}
#[test]
fn every_truncation_and_wire_header_corruption_is_rejected() {
    let wire = blob();
    let valid = line(&wire);
    for end in 0..valid.len() {
        assert!(authorized_key(&valid.as_bytes()[..end]).is_err(), "prefix {end}");
    }
    for i in 0..19 {
        let mut wrong = wire;
        wrong[i] ^= 1;
        assert!(authorized_key(line(&wrong).as_bytes()).is_err(), "header byte {i}");
    }
    let mut long = wire.to_vec();
    long.push(0);
    assert!(authorized_key(line(&long).as_bytes()).is_err());
    assert!(authorized_key(line(&wire[..50]).as_bytes()).is_err());
}
#[test]
fn bad_base64_noncanonical_padding_and_embedded_whitespace_are_rejected() {
    let valid = line(&blob());
    for suffix in ["=", "==", "A"] {
        assert!(authorized_key(format!("{valid}{suffix}").as_bytes()).is_err());
    }
    for bad in [b'=', b'-', b'_', b'!', b'\t', b' '] {
        let mut bytes = valid.as_bytes().to_vec();
        bytes[22] = bad;
        assert!(authorized_key(&bytes).is_err());
    }
}
#[test]
fn invalid_utf8_nul_controls_and_oversized_inputs_are_rejected() {
    let valid = line(&blob());
    for bad in [0, 1, 11, 12, 27, 127, 255] {
        let mut bytes = valid.as_bytes().to_vec();
        bytes.push(b' ');
        bytes.push(bad);
        assert!(authorized_key(&bytes).is_err(), "byte {bad}");
    }
    let mut bounded = valid.into_bytes();
    bounded.push(b' ');
    bounded.resize(MAX_AUTHORIZED_KEY_BYTES, b'x');
    assert!(authorized_key(&bounded).is_ok());
    bounded.push(b'x');
    assert!(authorized_key(&bounded).is_err());
}
