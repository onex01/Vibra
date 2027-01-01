//! Versioned snapshot of effective text configuration. Key material is excluded.
use super::{File, FsError};
use alloc::{format, string::String, vec::Vec};

pub(super) const MAX_RECORD: usize = 32768;
pub(crate) const MAX_FILE: usize = 4096;
const PATHS: [&str; 4] = ["/etc/netlog.conf", "/etc/sshd.conf", "/etc/fstab", "/etc/passwd"];

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Extras(Vec<Vec<u8>>);

fn validate(path: &str, bytes: &[u8]) -> Result<(), FsError> {
    if bytes.len() > MAX_FILE { return Err(FsError::ResourceLimit); }
    match path {
        "/etc/netlog.conf" => { super::service_config::NetlogConfig::parse(bytes)?; }
        "/etc/sshd.conf" => { super::service_config::SshConfig::parse(bytes)?; }
        _ => super::system_config::validate(path, bytes)?,
    }
    Ok(())
}

pub(crate) fn read_bounded(mut file: alloc::boxed::Box<dyn File>) -> Result<Vec<u8>, FsError> {
    if file.size() > MAX_FILE { return Err(FsError::ResourceLimit); }
    let mut bytes = alloc::vec![0; file.size()];
    let mut done = 0;
    while done < bytes.len() {
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        let n = file.read(&mut bytes[done..])?;
        if n == 0 || n > bytes.len() - done { return Err(FsError::IoError); }
        done += n;
    }
    file.close()?;
    Ok(bytes)
}

pub(super) fn capture() -> Result<Extras, FsError> {
    let mut files = Vec::new();
    for path in PATHS {
        let bytes = read_bounded(super::vfs_open(path)?)?;
        validate(path, &bytes)?;
        files.push(bytes);
    }
    Ok(Extras(files))
}

pub(super) fn install(extras: &Extras) -> Result<(), FsError> {
    check(extras)?;
    for (path, bytes) in PATHS.iter().zip(&extras.0) {
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        super::write_file(path, bytes)?;
    }
    Ok(())
}

fn check(extras: &Extras) -> Result<(), FsError> {
    if extras.0.len() != PATHS.len() { return Err(FsError::InvalidPath); }
    for (path, bytes) in PATHS.iter().zip(&extras.0) { validate(path, bytes)?; }
    Ok(())
}

pub(super) fn encode(serial: u32, host: &[u8], network: &[u8], extras: &Extras) -> String {
    let mut text = format!("VIBRA3 {serial:08X}\n");
    for (path, bytes) in ["/etc/hostname", "/etc/network.conf"].iter().copied()
        .zip([host, network]).chain(PATHS.iter().copied().zip(extras.0.iter().map(Vec::as_slice))) {
        text.push_str(&format!("file={path} bytes={}\n", bytes.len()));
        text.push_str(core::str::from_utf8(bytes).unwrap_or(""));
        text.push('\n');
    }
    text.push_str(&format!("crc32={:08X}\n", super::partition::crc32(text.as_bytes())));
    text
}

fn take_line<'a>(input: &mut &'a [u8]) -> Result<&'a str, FsError> {
    let end = input.iter().position(|b| *b == b'\n').ok_or(FsError::InvalidPath)?;
    let line = core::str::from_utf8(&input[..end]).map_err(|_| FsError::InvalidPath)?;
    *input = &input[end + 1..];
    Ok(line)
}

pub(super) fn decode(bytes: &[u8], serial: u32) -> Result<(Vec<u8>, Vec<u8>, Extras), FsError> {
    if bytes.len() > MAX_RECORD { return Err(FsError::ResourceLimit); }
    let mut rest = bytes;
    if take_line(&mut rest)? != format!("VIBRA3 {serial:08X}") { return Err(FsError::IoError); }
    let mut files = Vec::new();
    for path in ["/etc/hostname", "/etc/network.conf"].iter().chain(PATHS.iter()) {
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        let header = take_line(&mut rest)?;
        let size = header.strip_prefix(&format!("file={path} bytes="))
            .and_then(|s| s.parse::<usize>().ok()).ok_or(FsError::InvalidPath)?;
        if size > MAX_FILE { return Err(FsError::ResourceLimit); }
        if rest.len() <= size || rest[size] != b'\n' { return Err(FsError::InvalidPath); }
        core::str::from_utf8(&rest[..size]).map_err(|_| FsError::InvalidPath)?;
        files.push(rest[..size].to_vec());
        rest = &rest[size + 1..];
    }
    let host = files.remove(0);
    let network = files.remove(0);
    let extras = Extras(files);
    check(&extras)?;
    if encode(serial, &host, &network, &extras).as_bytes() != bytes { return Err(FsError::IoError); }
    Ok((host, network, extras))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{FileSystem, RamFs};

    fn fixture() -> (Vec<u8>, Vec<u8>, Extras) {
        let mut fs = RamFs::new(); fs.mount().unwrap();
        super::super::settings::initialize(&mut fs).unwrap();
        super::super::service_config::initialize(&mut fs).unwrap();
        super::super::system_config::initialize(&mut fs).unwrap();
        let host = read_bounded(fs.open("/etc/hostname").unwrap()).unwrap();
        let net = read_bounded(fs.open("/etc/network.conf").unwrap()).unwrap();
        let extras = Extras(PATHS.iter().map(|path| read_bounded(fs.open(path).unwrap()).unwrap()).collect());
        (host, net, extras)
    }

    #[test]
    fn archive_roundtrip_binds_every_file_and_volume_without_key_material() {
        let (host, net, extras) = fixture();
        let record = encode(42, &host, &net, &extras);
        assert!(record.len() <= MAX_RECORD);
        assert_eq!(decode(record.as_bytes(), 42).unwrap(), (host, net, extras));
        assert!(decode(record.as_bytes(), 43).is_err());
        assert!(!record.contains("file=/etc/ssh/host.seed"));
        for offset in 0..record.len() {
            let mut damaged = record.as_bytes().to_vec(); damaged[offset] ^= 1;
            assert!(decode(&damaged, 42).is_err(), "offset {offset}");
        }
        assert!(decode(format!("{record}extra").as_bytes(), 42).is_err());
        assert!(decode(&record.as_bytes()[..record.len()-1], 42).is_err());
    }

    #[test]
    fn archive_rejects_invalid_files_even_with_recomputed_crc() {
        let (host, net, mut extras) = fixture();
        extras.0[0] = b"enabled=true\nport=0\n".to_vec();
        assert!(decode(encode(42, &host, &net, &extras).as_bytes(), 42).is_err());
        assert!(decode(&alloc::vec![b'x'; MAX_RECORD + 1], 42).is_err());
    }
}
