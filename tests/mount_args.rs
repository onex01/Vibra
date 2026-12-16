#[path = "../kernel/src/commands/mount/args.rs"]
mod args;
use args::{parse, MountArgs};

#[test]
fn linux_short_form_defaults_to_read_only() {
    for device in ["sda1", "/dev/sda1", "nvme0n1p1", "LABEL=VIBRA"] {
        assert_eq!(
            parse(&[device, "/mnt/"]),
            Some(MountArgs {
                path: "/mnt/",
                fs_type: "auto",
                device: Some(device.strip_prefix("/dev/").unwrap_or(device)),
                write: false,
            })
        );
        assert!(parse(&[device, "/mnt/", "rw"]).unwrap().write);
    }
    assert!(parse(&["/tmp/file", "/mnt/"]).is_none());
}

#[test]
fn linux_rw_is_a_mode_not_a_type() {
    for dev in ["/dev/sdb1", "sdb1"] {
        for mode in ["", " ro", " rw"] {
            let line = format!("{dev} /mnt{mode}");
            let input = line.split_whitespace().collect::<Vec<_>>();
            assert_eq!(
                parse(&input),
                Some(MountArgs {
                    path: "/mnt",
                    fs_type: "auto",
                    device: Some("sdb1"),
                    write: mode == " rw",
                })
            );
        }
        assert_eq!(
            parse(&[dev, "/mnt", "fat32", "rw"]),
            Some(MountArgs {
                path: "/mnt",
                fs_type: "fat32",
                device: Some("sdb1"),
                write: true,
            })
        );
    }
}

#[test]
fn documented_forms_and_aliases() {
    for kind in [
        "auto", "fat32", "vfat", "ext", "ext2", "ext3", "ext4", "ntfs", "iso9660", "exfat",
    ] {
        for dev in ["sda1", "sr0", "2", "LABEL=VIBRALOG"] {
            assert_eq!(
                parse(&["/mnt", kind, dev]),
                Some(MountArgs {
                    path: "/mnt",
                    fs_type: kind,
                    device: Some(dev),
                    write: false,
                })
            );
        }
    }
    assert_eq!(
        parse(&["/mnt", "ramfs"]),
        Some(MountArgs {
            path: "/mnt",
            fs_type: "ramfs",
            device: None,
            write: false
        })
    );
    assert_eq!(parse(&["/mnt", "sdb1"]), parse(&["/mnt", "auto", "sdb1"]));
    assert!(parse(&["/mnt", "fat32", "2", "rw"]).unwrap().write);
}

#[test]
fn malformed_modes_are_not_write_permission() {
    for line in [
        "/dev/sdb1 /mnt rw rw",
        "/dev/sdb1 /mnt ro rw",
        "/mnt fat32 sdb1 typo rw",
        "/mnt auto sdb1 rw ro",
        "/mnt ramfs rw",
        "/mnt ramfs ro",
        "/mnt auto rw",
        "/dev/ /mnt rw",
        "/mnt fat32",
        "/mnt auto LABEL=",
        "/mnt",
    ] {
        assert_eq!(
            parse(&line.split_whitespace().collect::<Vec<_>>()),
            None,
            "{line}"
        );
    }
}
