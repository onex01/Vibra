//! rustc --edition=2021 --test tests/log_policy.rs -o /tmp/vibra-log-policy

#[path = "../kernel/src/boot_log/policy.rs"]
mod policy;

use policy::{Policy, Volume, VOLUME_LABEL};

fn volume(id: u32) -> Volume {
    let mut bpb = [0; 512];
    bpb[66] = 0x29;
    bpb[67..71].copy_from_slice(&id.to_le_bytes());
    bpb[71..82].copy_from_slice(&VOLUME_LABEL);
    bpb[510..].copy_from_slice(&[0x55, 0xaa]);
    Volume::from_bpb(&bpb, false).unwrap()
}

#[test]
fn default_and_malformed_options_do_not_probe_disks() {
    for line in [
        "",
        "quiet",
        "log=ram",
        "other=log=vibralog",
        "log",
        "log=",
        "log=usb",
        "log=vibralog log",
        "log=vibralog log=ram",
        "log=ram log=vibralog",
        "log=vibralog log=vibralog",
        "log=vibralog:",
        "log=vibralog:bad",
        "log=vibralog:12345678",
        "log=vibralog:+123-4567",
        "log=vibralog:1234-56G8",
        "log=vibralog:0000-0000:extra",
        "log=vibralog:0000-0000 log=vibralog",
    ] {
        let mode = Policy::parse(line);
        assert!(!mode.enabled(), "{line}");
        assert!(mode.to_string().starts_with("log=ram"));
        assert!(mode
            .select(core::iter::from_fn(|| panic!("probe for {line}")))
            .is_err());
    }
}

#[test]
fn image_configs_pick_the_expected_policy() {
    fn mode(config: &str) -> Policy {
        let cmdline = config
            .lines()
            .find_map(|l| l.trim().strip_prefix("cmdline:"))
            .unwrap();
        Policy::parse(cmdline)
    }
    assert_eq!(mode(include_str!("../limine.conf")), Policy::Ram);
    assert_eq!(
        mode(include_str!("../limine-debug.conf")),
        Policy::VibraLog(None)
    );
}

#[test]
fn only_one_writable_labeled_fat32_is_eligible() {
    let mode = Policy::parse("quiet\tlog=vibralog console=fb");
    let log = volume(1);
    let foreign = Volume {
        label: *b"VIBRA-ESP  ",
        ..log
    };
    let ro = Volume {
        read_only: true,
        ..volume(2)
    };
    assert!(mode.select([]).is_err());
    assert!(mode
        .select([Ok(None), Ok(Some(foreign)), Ok(Some(ro))])
        .is_err());
    assert_eq!(
        mode.select([Ok(None), Ok(Some(foreign)), Ok(Some(ro)), Ok(Some(log))]),
        Ok((3, log.id))
    );
    assert!(mode.select([Ok(Some(log)), Ok(Some(volume(2)))]).is_err());
    assert!(mode.select([Ok(Some(log)), Err("I/O error")]).is_err());
}

#[test]
fn fat_id_is_little_endian_and_does_not_bypass_the_label_or_uniqueness() {
    let mode = Policy::parse("debug log=vibralog:00ab-cD01");
    let log = volume(0x00ab_cd01);
    let other = volume(5);
    let wrong = Volume {
        label: *b"VIBRA      ",
        ..log
    };
    assert_eq!(mode.to_string(), "log=vibralog:00AB-CD01");
    assert_eq!(
        mode.select([Ok(Some(other)), Ok(Some(log))]),
        Ok((1, log.id))
    );
    assert!(mode.select([Ok(Some(other)), Ok(Some(wrong))]).is_err());
    assert!(mode.select([Ok(Some(log)), Ok(Some(log))]).is_err());
    let ro = Volume {
        read_only: true,
        ..log
    };
    assert!(mode.select([Ok(Some(ro)), Ok(Some(other))]).is_err());
}

#[test]
fn missing_bpb_signatures_do_not_authorize_a_label() {
    let mut bpb = [0; 512];
    bpb[71..82].copy_from_slice(&VOLUME_LABEL);
    bpb[66] = 0x29;
    assert!(Volume::from_bpb(&bpb, false).is_none());
    bpb[510..].copy_from_slice(&[0x55, 0xaa]);
    bpb[66] = 0x28;
    assert!(Volume::from_bpb(&bpb, false).is_none());
}
