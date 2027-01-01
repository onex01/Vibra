//! Editable settings with strict bounded parsing before runtime changes.
use super::{FsError, Ipv4Addr, Profile, Settings, TEXT_LIMIT};
use alloc::{format, string::String};

pub(super) fn decode(host: &[u8], bytes: &[u8]) -> Result<Settings, FsError> {
    if host.len() > TEXT_LIMIT || bytes.len() > TEXT_LIMIT {
        return Err(FsError::ResourceLimit);
    }
    if bytes.iter().any(|b| b.is_ascii_control() && !matches!(b, b'\n' | b'\r' | b'\t')) {
        return Err(FsError::InvalidPath);
    }
    let hostname = core::str::from_utf8(host).map_err(|_| FsError::InvalidPath)?.trim();
    let input = core::str::from_utf8(bytes).map_err(|_| FsError::InvalidPath)?;
    let (mut mode, mut address, mut gateway, mut dns) = (None, None, None, None);
    for line in input.lines() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() { continue; }
        let (key, value) = line.split_once('=').ok_or(FsError::InvalidPath)?;
        let value = value.trim();
        let slot = match key.trim() {
            "mode" => &mut mode,
            "address" => &mut address,
            "gateway" => &mut gateway,
            "dns" => &mut dns,
            _ => return Err(FsError::InvalidPath),
        };
        if slot.replace(value).is_some() { return Err(FsError::InvalidPath); }
    }
    let server = dns.and_then(|value| value.parse::<Ipv4Addr>().ok()).ok_or(FsError::InvalidPath)?;
    let mut settings = Settings::new(hostname, server)?;
    settings.network = match mode.ok_or(FsError::InvalidPath)? {
        "default" if address.unwrap_or("").is_empty() && gateway.unwrap_or("").is_empty() => Profile::Default,
        "dhcp" if address.unwrap_or("").is_empty() && gateway.unwrap_or("").is_empty() => Profile::Dhcp,
        "static" => Profile::parse(&[
            "static", address.ok_or(FsError::InvalidPath)?, gateway.ok_or(FsError::InvalidPath)?,
        ]).ok_or(FsError::InvalidPath)?,
        _ => return Err(FsError::InvalidPath),
    };
    Ok(settings)
}

pub(super) fn encode_network(settings: &Settings) -> String {
    let (mode, address, gateway) = match settings.network {
        Profile::Default => ("default", String::new(), String::new()),
        Profile::Dhcp => ("dhcp", String::new(), String::new()),
        Profile::Static(config) => {
            let (address, mask, gateway) = config.parts();
            ("static", format!("{}/{}", Ipv4Addr::from(address), u32::from_be_bytes(mask).leading_ones()),
                format!("{}", Ipv4Addr::from(gateway)))
        }
    };
    format!("# Edit this file, then run config check and config apply.\n# Changes stay in RAM until config save <rw FAT32 mount>.\n# mode accepts default, dhcp or static.\n# Static example uses address=192.168.1.50/24 and gateway=192.168.1.1.\n# Leave address and gateway empty in default or dhcp mode.\nmode={mode}\naddress={address}\ngateway={gateway}\n# DHCP supplies its own active DNS. This value remains configured for static mode.\ndns={}\n", settings.dns)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn editable_network_accepts_comments_crlf_and_each_mode() {
        for words in [
            alloc::vec!["default"], alloc::vec!["dhcp"],
            alloc::vec!["static", "192.168.1.50/24", "192.168.1.1"],
        ] {
            let mut settings = Settings::new("lab-host", Ipv4Addr::new(192, 168, 1, 1)).unwrap();
            settings.network = Profile::parse(&words).unwrap();
            assert_eq!(decode(b"lab-host\n", encode_network(&settings).as_bytes()), Ok(settings));
        }
        let input = b"# manual\r\n mode = static # address profile\r\n address=192.168.1.50/24\r\ngateway=192.168.1.1\r\ndns=1.1.1.1\r\n";
        assert_eq!(decode(b"lab\n", input).unwrap().network, Profile::parse(&["static", "192.168.1.50/24", "192.168.1.1"]).unwrap());
    }

    #[test]
    fn rejects_duplicate_unknown_missing_and_invalid_fields() {
        for input in [
            "dns=1.1.1.1", "mode=dhcp",
            "mode=dhcp\ndns=1.1.1.1\ndns=8.8.8.8",
            "mode=dhcp\ndns=1.1.1.1\nmode=static",
            "mode=default\ndns=1.1.1.1\nunknown=true",
            "mode=dhcp\ndns=1.1.1.1\naddress=192.168.1.50/24",
            "mode=static\ndns=1.1.1.1\naddress=192.168.1.50/24",
            "mode=static\ndns=1.1.1.1\naddress=192.168.1.50/24\ngateway=192.168.2.1",
            "mode=static\ndns=1.1.1.1\naddress=192.168.1.255/24\ngateway=192.168.1.1",
            "mode=static\ndns=1.1.1.1\naddress=192.168.1.50/32\ngateway=192.168.1.1",
            "mode=default\ndns=127.0.0.1", "mode=default\ndns=224.1.1.1",
            "mode=default\ndns=0.0.0.0", "mode=broken\ndns=1.1.1.1",
            "mode default\ndns=1.1.1.1", "mode=default\ndns=1.1.1.1\0",
        ] {
            assert!(decode(b"lab", input.as_bytes()).is_err(), "{input}");
        }
        for hostname in [b"".as_slice(), b"bad name", b"-bad", b"bad-", b"one\ntwo", &[255]] {
            assert!(decode(hostname, b"mode=dhcp\ndns=1.1.1.1").is_err());
        }
        assert_eq!(decode(b"lab", &alloc::vec![b' '; TEXT_LIMIT + 1]), Err(FsError::ResourceLimit));
    }
}
