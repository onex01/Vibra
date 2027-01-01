//! Editable service configuration. Loading files never starts a service.
use super::{File, FileSystem, FileType, FsError};
use alloc::{format, string::String, vec::Vec};
use core::net::Ipv4Addr;

pub(crate) const NETLOG_PATH: &str = "/etc/netlog.conf";
pub(crate) const SSHD_PATH: &str = "/etc/sshd.conf";
pub(crate) const LIMIT: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NetlogConfig {
    pub enabled: bool,
    pub destination: Ipv4Addr,
    pub port: u16,
}

impl Default for NetlogConfig {
    fn default() -> Self {
        Self { enabled: false, destination: Ipv4Addr::new(192, 0, 2, 1), port: 5514 }
    }
}

impl NetlogConfig {
    pub fn parse(bytes: &[u8]) -> Result<Self, FsError> {
        let values = fields(bytes, &["enabled", "destination", "port"])?;
        let enabled = match values[0] { "true" => true, "false" => false, _ => return Err(FsError::InvalidPath) };
        let destination: Ipv4Addr = values[1].parse().map_err(|_| FsError::InvalidPath)?;
        if !crate::net::profile::unicast(destination.octets()) { return Err(FsError::InvalidPath); }
        Ok(Self { enabled, destination, port: port(values[2])? })
    }

    pub fn encode(&self) -> String {
        format!("# Apply explicitly with netlog apply. UDP logs are plaintext.\n# Replace the documentation address with your trusted collector.\nenabled={}\ndestination={}\nport={}\n", self.enabled, self.destination, self.port)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshConfig {
    pub host_seed: String,
    pub authorized_keys: String,
    pub port: u16,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self { host_seed: "/etc/ssh/host.seed".into(), authorized_keys: "/etc/ssh/authorized_keys".into(), port: 22 }
    }
}

impl SshConfig {
    pub fn parse(bytes: &[u8]) -> Result<Self, FsError> {
        let values = fields(bytes, &["host_seed", "authorized_keys", "port"])?;
        if !valid_path(values[0]) || !valid_path(values[1]) || values[0] == values[1] {
            return Err(FsError::InvalidPath);
        }
        Ok(Self { host_seed: values[0].into(), authorized_keys: values[1].into(), port: port(values[2])? })
    }

    pub fn encode(&self) -> String {
        format!("# Start explicitly with sshd. No keys are generated automatically.\n# host_seed contains exactly 32 private bytes.\n# authorized_keys contains one OpenSSH Ed25519 public key.\nhost_seed={}\nauthorized_keys={}\nport={}\n", self.host_seed, self.authorized_keys, self.port)
    }
}

fn port(text: &str) -> Result<u16, FsError> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) { return Err(FsError::InvalidPath); }
    text.parse::<u16>().ok().filter(|p| *p != 0).ok_or(FsError::InvalidPath)
}

fn valid_path(path: &str) -> bool {
    path.starts_with('/') && path.len() <= 255
        && path.bytes().all(|b| b.is_ascii_graphic() && !matches!(b, b'#' | b'='))
        && path[1..].split('/').all(|part| !part.is_empty() && part != "." && part != "..")
}

fn fields<'a>(bytes: &'a [u8], names: &[&str]) -> Result<Vec<&'a str>, FsError> {
    if bytes.len() > LIMIT { return Err(FsError::ResourceLimit); }
    if bytes.iter().any(|b| b.is_ascii_control() && !matches!(b, b'\n' | b'\r' | b'\t')) {
        return Err(FsError::InvalidPath);
    }
    let text = core::str::from_utf8(bytes).map_err(|_| FsError::InvalidPath)?;
    let mut output = alloc::vec![None; names.len()];
    for line in text.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() { continue; }
        let (key, value) = line.split_once('=').ok_or(FsError::InvalidPath)?;
        let index = names.iter().position(|name| *name == key.trim()).ok_or(FsError::InvalidPath)?;
        let value = value.trim();
        if value.is_empty() || output[index].replace(value).is_some() { return Err(FsError::InvalidPath); }
    }
    output.into_iter().map(|value| value.ok_or(FsError::InvalidPath)).collect()
}

fn read_handle(mut file: alloc::boxed::Box<dyn File>) -> Result<Vec<u8>, FsError> {
    let size = file.size();
    if size > LIMIT { return Err(FsError::ResourceLimit); }
    let mut bytes = alloc::vec![0; size];
    let mut offset = 0;
    while offset < size {
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        let count = file.read(&mut bytes[offset..])?;
        if count == 0 || count > size - offset { return Err(FsError::IoError); }
        offset += count;
    }
    let mut extra = [0];
    if file.read(&mut extra)? != 0 { return Err(FsError::IoError); }
    file.close()?;
    Ok(bytes)
}

pub(crate) fn read_netlog() -> Result<NetlogConfig, FsError> {
    NetlogConfig::parse(&read_handle(super::open_file(NETLOG_PATH)?)?)
}

pub(crate) fn read_sshd() -> Result<SshConfig, FsError> {
    SshConfig::parse(&read_handle(super::open_file(SSHD_PATH)?)?)
}

pub(crate) fn validate_files(fs: &dyn FileSystem) -> Result<(), FsError> {
    NetlogConfig::parse(&read_handle(fs.open(NETLOG_PATH)?)?)?;
    SshConfig::parse(&read_handle(fs.open(SSHD_PATH)?)?)?;
    Ok(())
}

/// Populate defaults only where files are absent. Never creates credentials.
pub(crate) fn initialize(fs: &mut dyn FileSystem) -> Result<(), FsError> {
    for path in ["/etc", "/etc/ssh"] {
        match fs.stat(path) {
            Ok(meta) if meta.file_type == FileType::Directory => {},
            Ok(_) => return Err(FsError::NotADirectory),
            Err(FsError::NotFound) => fs.mkdir(path)?,
            Err(error) => return Err(error),
        }
    }
    for (path, text) in [(NETLOG_PATH, NetlogConfig::default().encode()), (SSHD_PATH, SshConfig::default().encode())] {
        match fs.stat(path) {
            Ok(_) => continue,
            Err(FsError::NotFound) => {},
            Err(error) => return Err(error),
        }
        let pending = fs.stage(path, false)?;
        super::operations::publish(pending, |out| super::operations::write_all(out, text.as_bytes()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_defaults_roundtrip_and_comments_are_accepted() {
        let log = NetlogConfig::default();
        let ssh = SshConfig::default();
        assert_eq!(NetlogConfig::parse(log.encode().as_bytes()), Ok(log));
        assert_eq!(SshConfig::parse(ssh.encode().as_bytes()), Ok(ssh));
        assert_eq!(NetlogConfig::parse(b"port = 5555 # collector\nenabled=true\ndestination=10.0.2.2\n").unwrap().port, 5555);
    }

    #[test]
    fn refuses_missing_duplicate_unknown_control_and_oversized_values() {
        for text in [
            "enabled=true\ndestination=10.0.2.2\n",
            "enabled=true\ndestination=10.0.2.2\nport=5514\nport=22\n",
            "enabled=true\ndestination=10.0.2.2\nport=5514\nextra=yes\n",
            "enabled=yes\ndestination=10.0.2.2\nport=5514\n",
            "enabled=true\ndestination=127.0.0.1\nport=5514\n",
            "enabled=true\ndestination=224.0.0.1\nport=5514\n",
            "enabled=true\ndestination=10.0.2.2\nport=0\n",
            "enabled=true\ndestination=10.0.2.2\nport=65536\n",
            "enabled=true\ndestination=10.0.2.2\nport=+22\n",
            "enabled=true\ndestination=10.0.2.2\nport=5514\0\n",
        ] { assert!(NetlogConfig::parse(text.as_bytes()).is_err(), "{text:?}"); }
        assert_eq!(NetlogConfig::parse(&alloc::vec![b' '; LIMIT + 1]), Err(FsError::ResourceLimit));
        for path in ["relative", "/", "/etc//host.seed", "/etc/../seed", "/etc/./seed", "/etc/ssh/", "/etc/a=b"] {
            let text = format!("host_seed={path}\nauthorized_keys=/etc/key\nport=22\n");
            assert!(SshConfig::parse(text.as_bytes()).is_err(), "{path}");
        }
        assert!(SshConfig::parse(b"host_seed=/same\nauthorized_keys=/same\nport=22\n").is_err());
    }

    #[test]
    fn initialization_creates_real_files_without_replacing_edits_or_creating_keys() {
        let mut fs = super::super::RamFs::new();
        fs.mount().unwrap();
        initialize(&mut fs).unwrap();
        validate_files(&fs).unwrap();
        assert_eq!(fs.stat("/etc/ssh/host.seed").unwrap_err(), FsError::NotFound);
        let text = b"enabled=true\ndestination=10.0.2.2\nport=5514\n";
        let pending = fs.stage(NETLOG_PATH, true).unwrap();
        super::super::operations::publish(pending, |out| super::super::operations::write_all(out, text)).unwrap();
        initialize(&mut fs).unwrap();
        assert_eq!(read_handle(fs.open(NETLOG_PATH).unwrap()).unwrap(), text);
        validate_files(&fs).unwrap();
    }
}
