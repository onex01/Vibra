//! Small, versioned settings record. Loading never opens a writable window.
use super::*;
use crate::net::profile::Profile;
use alloc::format;
use core::net::Ipv4Addr;
#[path = "settings_text.rs"]
mod text;

static NETWORK: Mutex<Profile> = Mutex::new(Profile::Default);

pub(crate) fn network() -> Profile {
    *NETWORK.lock()
}

pub(crate) fn read_hostname() -> Result<String, FsError> {
    let bytes = read_bounded(vfs_open(HOST_PATH)?, TEXT_LIMIT)?;
    let host = core::str::from_utf8(&bytes).map_err(|_| FsError::InvalidPath)?.trim();
    Ok(Settings::new(host, Ipv4Addr::new(10, 0, 2, 3))?.hostname)
}

pub(super) const PATH: &str = "/VIBRA.CFG";
const LIMIT: usize = super::config_archive::MAX_RECORD;
pub(crate) const HOST_PATH: &str = "/etc/hostname";
pub(crate) const NETWORK_PATH: &str = "/etc/network.conf";
const TEXT_LIMIT: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    pub hostname: String,
    pub dns: Ipv4Addr,
    pub network: Profile,
    pub(super) extras: Option<super::config_archive::Extras>,
}

impl Settings {
    pub fn new(hostname: &str, dns: Ipv4Addr) -> Result<Self, FsError> {
        if !(1..=63).contains(&hostname.len())
            || hostname.starts_with('-')
            || hostname.ends_with('-')
            || !hostname
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || dns.octets()[0] == 0
            || dns.octets()[0] >= 224
            || dns.is_loopback()
        {
            return Err(FsError::InvalidPath);
        }
        Ok(Self {
            hostname: hostname.into(),
            dns,
            network: Profile::Default,
            extras: None,
        })
    }

    pub fn current(_active_dns: Ipv4Addr) -> Result<Self, FsError> {
        let host = read_bounded(vfs_open(HOST_PATH)?, TEXT_LIMIT)?;
        let network = read_bounded(vfs_open(NETWORK_PATH)?, TEXT_LIMIT)?;
        let mut settings = Self::from_text(&host, &network)?;
        settings.extras = Some(super::config_archive::capture()?);
        Ok(settings)
    }

    pub(crate) fn from_text(host: &[u8], network: &[u8]) -> Result<Self, FsError> {
        text::decode(host, network)
    }

    pub(crate) fn network_text(&self) -> String { text::encode_network(self) }

    /// Replace the editable files first, then publish selected settings in RAM.
    /// Individual files are staged. This is not a multi-file transaction.
    pub fn apply(&self) -> Result<(), FsError> {
        Self::new(&self.hostname, self.dns)?;
        if let Some(extras) = &self.extras { super::config_archive::install(extras)?; }
        let host = format!("{}\n", self.hostname);
        write_file(HOST_PATH, host.as_bytes())?;
        write_file(NETWORK_PATH, text::encode_network(self).as_bytes())?;
        self.activate();
        Ok(())
    }

    /// Select validated configuration without rewriting user comments.
    pub(crate) fn activate(&self) {
        *NETWORK.lock() = self.network;
        #[cfg(not(test))]
        {
            *crate::net::dns::SERVER.lock() = self.dns;
        }
    }

    pub(super) fn encode(&self, serial: u32) -> String {
        if let Some(extras) = &self.extras {
            return super::config_archive::encode(serial, self.hostname.as_bytes(), self.network_text().as_bytes(), extras);
        }
        // Preserve the original representation when no boot profile is set.
        let body = match self.network {
            Profile::Default => format!(
                "VIBRA1 {serial:08X}\nhostname={}\ndns={}\n",
                self.hostname, self.dns
            ),
            profile => format!(
                "VIBRA2 {serial:08X}\nhostname={}\ndns={}\nnetwork={profile}\n",
                self.hostname, self.dns
            ),
        };
        format!("{body}crc32={:08X}\n", partition::crc32(body.as_bytes()))
    }

    fn decode(bytes: &[u8], serial: u32) -> Result<Self, FsError> {
        if bytes.starts_with(b"VIBRA3 ") {
            let (host, network, extras) = super::config_archive::decode(bytes, serial)?;
            let mut settings = Self::from_text(&host, &network)?;
            settings.extras = Some(extras);
            return Ok(settings);
        }
        let text = core::str::from_utf8(bytes).map_err(|_| FsError::InvalidPath)?;
        let mut lines = text.lines();
        let header = lines.next().ok_or(FsError::InvalidPath)?;
        let host = lines
            .next()
            .and_then(|s| s.strip_prefix("hostname="))
            .ok_or(FsError::InvalidPath)?;
        let dns = lines
            .next()
            .and_then(|s| s.strip_prefix("dns="))
            .and_then(|s| s.parse().ok())
            .ok_or(FsError::InvalidPath)?;
        let mut settings = Self::new(host, dns)?;
        if header.starts_with("VIBRA2 ") {
            let value = lines
                .next()
                .and_then(|s| s.strip_prefix("network="))
                .ok_or(FsError::InvalidPath)?;
            let words: Vec<_> = value.split_ascii_whitespace().collect();
            settings.network = Profile::parse(&words).ok_or(FsError::InvalidPath)?;
        }
        // Require an exact canonical record including version, volume, CRC and EOF.
        if text != settings.encode(serial) {
            return Err(FsError::IoError);
        }
        Ok(settings)
    }

    pub fn save(&self, mount: &str) -> Result<(), FsError> {
        let (handle, ro) = exact(mount)?;
        if ro {
            return Err(FsError::ReadOnly);
        }
        handle.with(|fs| {
            let serial = fs.fat_serial().ok_or(FsError::NotSupported)?;
            // Never overwrite an unrelated file or silently repair damaged data.
            let replace = match read(fs.as_ref(), serial) {
                Ok(_) => true,
                Err(FsError::NotFound) => false,
                Err(e) => return Err(e),
            };
            store(fs.as_mut(), PATH, self.encode(serial).as_bytes(), replace)?;
            if read(fs.as_ref(), serial)? != *self {
                return Err(FsError::IoError);
            }
            Ok(())
        })
    }
}

/// Populate a new configuration directory without replacing user files.
pub(crate) fn initialize(fs: &mut dyn FileSystem) -> Result<(), FsError> {
    match fs.stat("/etc") {
        Ok(metadata) if metadata.file_type == FileType::Directory => (),
        Ok(_) => return Err(FsError::NotADirectory),
        Err(FsError::NotFound) => fs.mkdir("/etc")?,
        Err(error) => return Err(error),
    }
    let defaults = Settings::new("vibra", Ipv4Addr::new(10, 0, 2, 3))?;
    for (path, bytes) in [
        (HOST_PATH, String::from("vibra\n")),
        (NETWORK_PATH, text::encode_network(&defaults)),
    ] {
        match fs.stat(path) {
            Ok(metadata) if metadata.file_type == FileType::File => (),
            Ok(_) => return Err(FsError::IsADirectory),
            Err(FsError::NotFound) => store_text(fs, path, bytes.as_bytes(), false)?,
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn read_bounded(mut file: Box<dyn File>, limit: usize) -> Result<Vec<u8>, FsError> {
    if file.size() > limit { return Err(FsError::ResourceLimit); }
    let mut buffer = alloc::vec![0; file.size()];
    let mut done = 0;
    while done < buffer.len() {
        if crate::poll_cancel() { return Err(FsError::Cancelled); }
        let count = file.read(&mut buffer[done..])?;
        if count == 0 || count > buffer.len() - done { return Err(FsError::IoError); }
        done += count;
    }
    file.close()?;
    Ok(buffer)
}

fn store_text(fs: &mut dyn FileSystem, path: &str, bytes: &[u8], replace: bool) -> Result<(), FsError> {
    if bytes.len() > TEXT_LIMIT { return Err(FsError::ResourceLimit); }
    let pending = fs.stage(path, replace)?;
    operations::publish(pending, |output| operations::write_all(output, bytes))?;
    fs.sync(path)?;
    if read_bounded(fs.open(path)?, TEXT_LIMIT)? != bytes { return Err(FsError::IoError); }
    Ok(())
}

pub(super) fn exact(path: &str) -> Result<(mount::FsHandle, bool), FsError> {
    if !path.starts_with('/') {
        return Err(FsError::InvalidPath);
    }
    let normalized = resolve_path("/", path);
    VFS_MANAGER.mount_table.lock().exact_handle(&normalized)
}

fn small_file(fs: &dyn FileSystem, path: &str) -> Result<Vec<u8>, FsError> {
    let mut file = fs.open(path)?;
    if file.size() > LIMIT {
        return Err(FsError::ResourceLimit);
    }
    let mut buf = alloc::vec![0;file.size()];
    let mut rest = &mut buf[..];
    while !rest.is_empty() {
        let count = file.read(rest)?;
        if count == 0 || count > rest.len() {
            return Err(FsError::IoError);
        }
        rest = &mut rest[count..];
    }
    file.close()?;
    Ok(buf)
}

pub(super) fn store(
    fs: &mut dyn FileSystem,
    path: &str,
    data: &[u8],
    replace: bool,
) -> Result<(), FsError> {
    let pending = fs.stage(path, replace)?;
    operations::publish(pending, |out| operations::write_all(out, data))?;
    fs.sync(path)?;
    if small_file(fs, path)? != data {
        return Err(FsError::IoError);
    }
    Ok(())
}

fn read(fs: &dyn FileSystem, serial: u32) -> Result<Settings, FsError> {
    Settings::decode(&small_file(fs, PATH)?, serial)
}

pub(crate) fn reload(mount: &str) -> Result<Settings, FsError> {
    exact(mount)?
        .0
        .with(|fs| read(fs.as_ref(), fs.fat_serial().ok_or(FsError::NotSupported)?))
}

fn selector(cmdline: &str) -> Result<Option<u32>, FsError> {
    let mut args = cmdline
        .split_ascii_whitespace()
        .filter(|s| *s == "config" || s.starts_with("config="));
    let Some(token) = args.next() else {
        return Ok(None);
    };
    let hex = token.strip_prefix("config=").ok_or(FsError::InvalidPath)?;
    if args.next().is_some() || hex.len() != 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(FsError::InvalidPath);
    }
    u32::from_str_radix(hex, 16)
        .ok()
        .filter(|n| *n != 0)
        .map(Some)
        .ok_or(FsError::InvalidPath)
}

pub(crate) fn load(cmdline: &str) -> Result<Option<Settings>, FsError> {
    let Some(serial) = selector(cmdline)? else {
        return Ok(None);
    };
    let entries = get_disk_manager().lock().entries().to_vec();
    select(&entries, serial).map(Some)
}

fn select(entries: &[disk_manager::DiskEntry], serial: u32) -> Result<Settings, FsError> {
    let mut selected = None;
    for entry in entries.iter().filter(|e| e.fs_type == "fat32") {
        let mut disk = entry.open(false)?;
        let mut bpb = [0; 512];
        disk.read(0, &mut bpb)?;
        if bpb[66] != 0x29 || bpb[67..71] != serial.to_le_bytes() {
            continue;
        }
        if selected.is_some() {
            return Err(FsError::Busy);
        }
        let fs = Fat32Fs::new(disk)?;
        if fs.fat_serial() != Some(serial) || fs.label() == fat32::LOG_VOLUME_LABEL {
            return Err(FsError::InvalidPath);
        }
        selected = Some(fs);
    }
    read(&selected.ok_or(FsError::NotFound)?, serial)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn initializes_editable_files_without_overwriting_and_validates_local_edits() {
        let mut root = RamFs::new();
        root.mount().unwrap();
        initialize(&mut root).unwrap();
        let host = read_bounded(root.open(HOST_PATH).unwrap(), TEXT_LIMIT).unwrap();
        let network = read_bounded(root.open(NETWORK_PATH).unwrap(), TEXT_LIMIT).unwrap();
        let defaults = Settings::from_text(&host, &network).unwrap();
        assert_eq!(defaults.hostname, "vibra");
        assert_eq!(defaults.network, Profile::Default);
        let edited = b"# my LAN\nmode=static\naddress=192.168.1.50/24\ngateway=192.168.1.1\ndns=1.1.1.1\n";
        root.write_data(NETWORK_PATH, edited).unwrap();
        root.write_data(HOST_PATH, b"thinkpad\n").unwrap();
        initialize(&mut root).unwrap();
        assert_eq!(root.read_data(NETWORK_PATH).unwrap(), edited);
        let parsed = Settings::from_text(&root.read_data(HOST_PATH).unwrap(), &root.read_data(NETWORK_PATH).unwrap()).unwrap();
        assert_eq!(parsed.hostname, "thinkpad");
        assert_eq!(parsed.dns, Ipv4Addr::new(1, 1, 1, 1));
        assert_eq!(parsed.network, Profile::parse(&["static", "192.168.1.50/24", "192.168.1.1"]).unwrap());
        root.write_data(NETWORK_PATH, b"mode=invalid\ndns=1.1.1.1\n").unwrap();
        let before = root.read_data(NETWORK_PATH).unwrap();
        assert!(Settings::from_text(&root.read_data(HOST_PATH).unwrap(), &before).is_err());
        assert_eq!(root.read_data(NETWORK_PATH).unwrap(), before);
        root.write_data(HOST_PATH, &alloc::vec![b'a'; TEXT_LIMIT + 1]).unwrap();
        assert!(matches!(read_bounded(root.open(HOST_PATH).unwrap(), TEXT_LIMIT), Err(FsError::ResourceLimit)));
    }
    #[test]
    fn settings_require_rw_valid_data_and_an_unambiguous_volume() {
        use crate::memdisk::MemDisk;
        let disk = MemDisk::fat32();
        {
            let mut d = disk.0.lock().unwrap();
            d.image[66] = 0x29;
            d.image[67] = 12;
        }
        let mount = "/config-test";
        let s = Settings::new("host", [10, 0, 2, 3].into()).unwrap();
        mount_fat32(mount, Box::new(disk.clone())).unwrap();
        assert_eq!(s.save(mount), Err(FsError::ReadOnly));
        vfs_unmount(mount).unwrap();
        mount_fat32_rw(mount, Box::new(disk.clone())).unwrap();
        s.save(mount).unwrap();
        assert_eq!(reload(mount).unwrap(), s);
        assert_eq!(s.save("/config-test/child"), Err(FsError::NotFound));
        vfs_unmount(mount).unwrap();
        let manager = DiskManager::new();
        let shared = manager
            .register_disk(1, 128, false, Box::new(disk.clone()))
            .unwrap();
        let entry = disk_manager::DiskEntry {
            name: "cfg".into(),
            kind: "partition",
            sectors: 128,
            offset: 0,
            fs_type: "fat32",
            driver: "test",
            model: String::new(),
            serial: String::new(),
            sector_size: 512,
            label: String::new(),
            disk: shared,
        };
        let before = disk.snapshot();
        assert_eq!(select(core::slice::from_ref(&entry), 12).unwrap(), s);
        assert_eq!(select(&[entry.clone(), entry], 12), Err(FsError::Busy));
        assert_eq!(disk.snapshot(), before);
        mount_fat32_rw(mount, Box::new(disk.clone())).unwrap();
        write_file("/config-test/VIBRA.CFG", b"foreign").unwrap();
        let before = disk.snapshot();
        assert!(s.save(mount).is_err());
        assert_eq!(disk.snapshot(), before);
        vfs_unmount(mount).unwrap();
    }

    #[test]
    fn boot_profiles_are_canonical_bounded_and_validate_both_hosts() {
        let mut s = Settings::new(&"a".repeat(63), Ipv4Addr::new(192, 168, 100, 123)).unwrap();
        assert!(s.encode(11).starts_with("VIBRA1 "));
        for mode in ["dhcp", "static 192.168.100.252/24 192.168.100.253"] {
            s.network = Profile::parse(&mode.split(' ').collect::<Vec<_>>()).unwrap();
            let text = s.encode(11);
            assert!(text.len() <= LIMIT && text.starts_with("VIBRA2 "));
            assert_eq!(Settings::decode(text.as_bytes(), 11).unwrap(), s);
            assert!(Settings::decode(text.as_bytes(), 12).is_err());
            for i in 0..text.len() {
                let mut bytes = text.as_bytes().to_vec();
                bytes[i] ^= 1;
                assert!(Settings::decode(&bytes, 11).is_err());
            }
        }
        for addr in [
            "10.0.2.0/24",
            "10.0.2.255/24",
            "10.0.2.2/24",
            "10.1.2.3/24",
            "10.0.2.3/0",
            "10.0.2.3/32",
            "10.0.2.3/255",
            "127.0.0.1/8",
        ] {
            assert!(Profile::parse(&["static", addr, "10.0.2.2"]).is_none());
        }
    }

    #[test]
    fn record_is_bounded_and_bound_to_one_volume() {
        let settings = Settings::new("one-1", Ipv4Addr::new(10, 0, 2, 3)).unwrap();
        let text = settings.encode(7);
        assert_eq!(Settings::decode(text.as_bytes(), 7), Ok(settings));
        assert!(Settings::decode(text.as_bytes(), 8).is_err());
        for i in 0..text.len() {
            let mut bytes = text.as_bytes().to_vec();
            bytes[i] ^= 1;
            assert!(Settings::decode(&bytes, 7).is_err());
        }
        assert_eq!(selector("log=ram"), Ok(None));
        assert_eq!(selector("log=ram config=11AAbb22"), Ok(Some(0x11aabb22)));
        for s in [
            "config",
            "config=0",
            "config=00000000",
            "config=0000123z",
            "config=00001234 config=00001234",
        ] {
            assert!(selector(s).is_err());
        }
    }
}
