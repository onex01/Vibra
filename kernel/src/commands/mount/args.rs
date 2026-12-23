#[derive(Debug, PartialEq)]
pub struct MountArgs<'a> {
    pub path: &'a str,
    pub fs_type: &'a str,
    pub device: Option<&'a str>,
    pub write: bool,
}

/// Отделяем режим до перестановки аргументов: `rw` не является типом ФС.
/// Список без аргументов обрабатывает вызывающий код.
pub fn parse<'a>(args: &[&'a str]) -> Option<MountArgs<'a>> {
    if args.iter().any(|s| s.is_empty()) {
        return None;
    }
    if let [path, "ramfs"] = args {
        return Some(MountArgs {
            path,
            fs_type: "ramfs",
            device: None,
            write: false,
        });
    }
    let (args, write) = match args {
        [rest @ .., "rw"] => (rest, true),
        [rest @ .., "ro"] => (rest, false),
        _ => (args, false),
    };
    // Короткие формы: `mount /mnt sdb1` и `mount sdb1 /mnt`.
    // `mount /mnt fat32 rw` с пропущенным устройством сокращением не является.
    const TYPES: &[&str] = &[
        "auto", "fat32", "vfat", "vibrafs", "ext", "ext2", "ext3", "ext4", "ntfs", "exfat", "iso9660", "ramfs",
    ];
    let (path, fs_type, dev) = match args {
        [dev, path, rest @ ..]
            if path.starts_with('/') && (!dev.starts_with('/') || dev.starts_with("/dev/")) =>
        {
            let kind = match rest {
                [] => "auto",
                [kind] => *kind,
                _ => return None,
            };
            (*path, kind, *dev)
        }
        [path, dev]
            if path.starts_with('/') && !path.starts_with("/dev/") && !TYPES.contains(dev) =>
        {
            (*path, "auto", *dev)
        }
        [path, kind, dev] => (*path, *kind, *dev),
        _ => return None,
    };
    let dev = dev.strip_prefix("/dev/").unwrap_or(dev);
    if matches!(dev, "" | "rw" | "ro" | "LABEL=")
        || dev.contains('/')
        || matches!(fs_type, "rw" | "ro" | "ramfs")
    {
        return None;
    }
    Some(MountArgs {
        path,
        fs_type,
        device: Some(dev),
        write,
    })
}
