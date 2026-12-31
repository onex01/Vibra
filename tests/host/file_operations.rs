use crate::{cp, framebuffer::Console, fs::*, memdisk::MemDisk, mv, touch, CANCEL_AFTER};

#[test]
fn fat32_creates_and_reopens_long_file_names() {
    let disk = MemDisk::fat32();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();

    let mut file = fs.create("/Long file name.txt").unwrap();
    assert_eq!(file.write(b"long-name-data"), Ok(14));
    fs.sync("/").unwrap();

    let reopened = Fat32Fs::new(Box::new(disk)).unwrap();
    let mut file = reopened.open("/Long file name.txt").unwrap();
    let mut contents = [0; 14];
    assert_eq!(file.read(&mut contents), Ok(contents.len()));
    assert_eq!(&contents, b"long-name-data");
}

#[test]
fn fat32_rw_mount_requires_a_working_barrier_before_any_write() {
    let disk = MemDisk::fat32();
    let before = disk.snapshot();
    disk.0.lock().unwrap().fail_flush = Some(1);
    assert_eq!(mount_fat32_rw("/barrier-unsupported", Box::new(disk.clone())), Err(FsError::WriteBarrierFailed));
    assert!(!is_mounted("/barrier-unsupported"));
    assert_eq!(disk.0.lock().unwrap().writes, 0);
    assert_eq!(disk.snapshot(), before);
    let fs = Fat32Fs::new(Box::new(disk.clone())).unwrap();
    assert!(fs.stat("/").is_ok());
    assert_eq!(disk.0.lock().unwrap().flushes, 1);
}

#[test]
fn damaged_chains_fail_before_mutation() {
    for next in [0u32, 1, 3, 0x0fff_fff7, 0x0fff_ffff] {
        let disk = MemDisk::fat32();
        let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
        fs.create("/DATA").unwrap().write(&[42; 700]).unwrap();
        disk.0.lock().unwrap().image[524..528].copy_from_slice(&next.to_le_bytes());
        let before = disk.snapshot();
        assert!(matches!(fs.open("/DATA"), Err(FsError::IoError)));
        assert_eq!(fs.truncate("/DATA"), Err(FsError::IoError));
        assert_eq!(fs.remove("/DATA"), Err(FsError::IoError));
        assert!(matches!(fs.stage("/NEW", false), Err(FsError::IoError)));
        assert_eq!(disk.snapshot(), before);
    }
}

#[test]
fn shared_file_tail_and_directory_clusters_are_never_mutated() {
    let disk = MemDisk::fat32();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    fs.create("/A").unwrap().write(&[42; 700]).unwrap();  // clusters 3 -> 4
    fs.mkdir("/DIR").unwrap();
    fs.create("/DIR/B").unwrap().write(b"canary").unwrap();
    let (_, _, slot) = fs.lookup("/DIR/B").unwrap().unwrap();
    for cluster in [4u16, 2] {
        let start = slot.sector as usize * 512 + slot.offset + 26;
        disk.0.lock().unwrap().image[start..start + 2].copy_from_slice(&cluster.to_le_bytes());
        let before = disk.snapshot();
        assert_eq!(fs.remove("/A"), Err(FsError::IoError));
        assert!(matches!(fs.stage("/A", true), Err(FsError::IoError)));
        assert_eq!(fs.open("/A").unwrap().write(b"bad"), Err(FsError::IoError));
        assert_eq!(fs.mkdir("/NEW"), Err(FsError::IoError));
        assert_eq!(disk.snapshot(), before);
    }
}

#[test]
fn cross_volume_file_and_tree_move_preflight_ownership_without_publishing() {
    let src = MemDisk::fat32();
    let dst = MemDisk::fat32();
    mount_fat32_rw("/own-src", Box::new(src.clone())).unwrap();
    mount_fat32_rw("/own-dst", Box::new(dst.clone())).unwrap();
    vfs_mkdir("/own-src/TREE").unwrap();
    write_file("/own-src/TREE/A", &[42; 700]).unwrap();
    write_file("/own-src/Z", b"shared").unwrap();
    write_file("/own-dst/OLD", b"keep destination").unwrap();
    let probe = Fat32Fs::new(Box::new(src.clone())).unwrap();
    let (start, _, _) = probe.lookup("/TREE/A").unwrap().unwrap();
    let (_, _, z) = probe.lookup("/Z").unwrap().unwrap();
    let addr = z.sector as usize * 512 + z.offset + 26;
    src.0.lock().unwrap().image[addr..addr+2].copy_from_slice(&((start + 1) as u16).to_le_bytes());
    let before = (src.snapshot(), dst.snapshot());
    assert_eq!(move_file("/own-src/TREE/A", "/own-dst/OLD"), Err(FsError::IoError));
    let mut console = Console::default();
    mv::run(&["/own-src/TREE", "/own-dst"], &mut console);
    assert!(console.0.contains("checking move source ownership"));
    assert_eq!((src.snapshot(), dst.snapshot()), before);
    assert_eq!(read_file("/own-dst/OLD"), Ok(b"keep destination".to_vec()));
    assert!(!vfs_exists("/own-dst/TREE"));
}

#[test]
fn fat_preserves_eof_at_record_sector_and_cluster_boundaries() {
    for (offset, spc) in [(0, 1), (15, 2), (15, 1)] {
        for mkdir in [false, true] {
            let disk = MemDisk::fat32();
            {
                let mut state = disk.0.lock().unwrap();
                state.image[13] = spc;
                if spc == 1 {
                    state.image[520..524].copy_from_slice(&3u32.to_le_bytes());
                    state.image[524..528].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
                }
                for i in 0..offset {
                    let pos = 1024 + i * 32;
                    state.image[pos..pos + 11].copy_from_slice(format!("F{i:02}        ").as_bytes());
                }
                for i in [offset + 1, offset + 2] {
                    let pos = 1024 + i * 32;
                    state.image[pos..pos + 11].copy_from_slice(b"HIDDEN  TXT");
                }
            }
            let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
            let before = disk.snapshot();
            if offset == 15 {
                disk.0.lock().unwrap().fail_write = Some(3);
                if mkdir { assert_eq!(fs.mkdir("/NEW"), Err(FsError::IoError)); }
                else { assert!(matches!(fs.create("/NEW"), Err(FsError::IoError))); }
                // mkdir may have initialized a now-free data cluster. No
                // allocation or visible directory record may have changed.
                assert!(disk.snapshot()[..4 * 512] == before[..4 * 512]);
                disk.0.lock().unwrap().fail_write = None;
            }
            if mkdir { fs.mkdir("/NEW").unwrap(); } else { fs.create("/NEW").unwrap(); }
            let mut fs = Fat32Fs::new(Box::new(disk)).unwrap();
            assert!(fs.stat("/NEW").is_ok());
            assert_eq!(fs.readdir("/").unwrap().len(), offset + 1);
            assert!(matches!(fs.stat("/HIDDEN.TXT"), Err(FsError::NotFound)));
        }
    }
}

#[test]
fn huge_fat_catalog_limits_listing_and_rejects_oversized_lfn_before_mutation() {
    let disk = MemDisk::fat32();
    {
        let mut s = disk.0.lock().unwrap();
        s.image.resize(4096 * 512, 0);
        s.image[32..36].copy_from_slice(&4096u32.to_le_bytes());
        s.image[36..40].copy_from_slice(&32u32.to_le_bytes());
        for cluster in 2..=257usize {
            let next = if cluster == 257 { 0x0fff_ffff } else { cluster as u32 + 1 };
            s.image[512 + cluster*4..516 + cluster*4].copy_from_slice(&next.to_le_bytes());
        }
        for i in 0..4096usize {
            let pos = 33 * 512 + i * 32;
            s.image[pos..pos+11].copy_from_slice(format!("F{i:04}      ").as_bytes());
        }
    }
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    assert!(fs.stat("/F4095").is_ok());
    assert!(matches!(fs.readdir("/"), Err(FsError::ResourceLimit)));
    // A sole damaged, overlong LFN in the middle of a large catalog.
    for i in 3000..3021 { disk.0.lock().unwrap().image[33*512 + i*32 + 11] = 0x0f; }
    let before = disk.snapshot();
    assert!(matches!(fs.create("/NEW"), Err(FsError::IoError)));
    assert_eq!(disk.snapshot(), before);
}

#[test]
fn umount_flushes_reclaim_and_touch_and_retains_mount_on_error() {
    let disk = MemDisk::fat32();
    {
        let mut s = disk.0.lock().unwrap();
        s.image[16] = 2;
        s.image.copy_within(512..1024, 1024);
        s.durable = Some(s.image.clone());
    }
    mount_fat32_rw("/flush-umount", Box::new(disk.clone())).unwrap();
    write_file("/flush-umount/UPDATE", b"old chain").unwrap(); // cluster 3
    write_file("/flush-umount/REMOVE", b"remove chain").unwrap(); // cluster 4
    write_file("/flush-umount/UPDATE", b"new chain").unwrap(); // cluster 5
    vfs_remove("/flush-umount/REMOVE").unwrap();
    // Set a distinct old DOS date, then change it through touch.
    let probe = Fat32Fs::new(Box::new(disk.clone())).unwrap();
    let (_, _, slot) = probe.lookup("/UPDATE").unwrap().unwrap();
    let addr = slot.sector as usize * 512 + slot.offset + 24;
    {
        let mut s = disk.0.lock().unwrap();
        s.image[addr..addr+2].fill(0);
        s.durable.as_mut().unwrap()[addr..addr+2].fill(0);
    }
    assert_eq!(touch_file("/flush-umount/UPDATE"), Ok(false));
    {
        let mut s = disk.0.lock().unwrap();
        assert_ne!(s.durable.as_ref().unwrap(), &s.image);
        s.fail_flush = Some(s.flushes + 1);
    }
    assert_eq!(vfs_unmount("/flush-umount"), Err(FsError::IoError));
    assert!(is_mounted("/flush-umount"));
    assert_eq!(read_file("/flush-umount/UPDATE"), Ok(b"new chain".to_vec()));
    vfs_unmount("/flush-umount").unwrap();
    let final_image = disk.snapshot();
    {
        let mut s = disk.0.lock().unwrap();
        s.image = s.durable.take().unwrap();
    }
    assert_eq!(disk.snapshot(), final_image);
    assert_eq!(&final_image[512..1024], &final_image[1024..1536]);
    assert_eq!(&final_image[524..532], &[0; 8]);
    assert_ne!(&final_image[addr..addr+2], &[0; 2]);
    mount_fat32("/flush-umount", Box::new(disk)).unwrap();
    assert_eq!(read_file("/flush-umount/UPDATE"), Ok(b"new chain".to_vec()));
    assert_eq!(read_file("/flush-umount/REMOVE"), Err(FsError::NotFound));
}

#[test]
fn umount_force_warns_and_only_detaches_unavailable_usb() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/dead-usb", Box::new(disk::CountingDisk::new(Box::new(disk.clone())))).unwrap();
    {
        let mut state = disk.0.lock().unwrap();
        state.fail_flush = Some(state.flushes + 1);
    }
    assert_eq!(vfs_unmount_force("/dead-usb"), Err(FsError::IoError));
    assert!(is_mounted("/dead-usb"));
    disk.0.lock().unwrap().unavailable_usb = true;
    let mut console = crate::framebuffer::Console::default();
    crate::umount::run(&["/dead-usb"], &mut console);
    assert!(console.0.contains("I/O error"));
    assert!(!console.0.contains("Unmounted"));
    assert!(is_mounted("/dead-usb"));
    console.0.clear();
    crate::umount::run(&["-f", "/dead-usb"], &mut console);
    assert!(console.0.contains("detached without sync (I/O error); data may be lost"));
    assert!(console.0.contains("Unmounted /dead-usb"));
    assert!(!is_mounted("/dead-usb"));
    assert_eq!(vfs_unmount_force("/./"), Err(FsError::PermissionDenied));
}

#[test]
fn ext_flags_select_active_fat_and_leave_inactive_bytes_untouched() {
    let disk = MemDisk::fat32();
    {
        let mut state = disk.0.lock().unwrap();
        state.image[16] = 2;
        state.image[40] = 0x81;
        state.image.copy_within(512..1024, 1024);
        state.image[512..1024].fill(0x5a);
    }
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    fs.create("/A").unwrap().write(b"active").unwrap();
    let mut data = [0; 6];
    assert_eq!(fs.open("/A").unwrap().read(&mut data), Ok(6));
    assert_eq!(&data, b"active");
    assert_eq!(fs.remove("/A"), Ok(()));
    assert_eq!(&disk.snapshot()[512..1024], &[0x5a; 512]);
    disk.0.lock().unwrap().image[40] = 0x82;
    assert!(matches!(Fat32Fs::new(Box::new(disk)), Err(FsError::InvalidPath)));
}

#[test]
fn ambiguous_mirrored_fat_write_keeps_staged_chain_allocated() {
    let disk = MemDisk::fat32();
    {
        let mut state = disk.0.lock().unwrap();
        state.image[16] = 2;
        state.image.copy_within(512..1024, 1024);
    }
    let fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    let mut writer = fs.stage("/NEW", false).unwrap();
    writer.write(&[42; 512]).unwrap();
    disk.0.lock().unwrap().fail_after_write = Some(2);
    assert_eq!(writer.write(b"second"), Err(FsError::IoError));
    let before = disk.snapshot();
    assert_eq!(writer.abort(), Err(FsError::StagedCleanupFailed));
    assert_eq!(disk.snapshot(), before);
    assert!(fs.lookup("/NEW").unwrap().is_none());
    assert!(matches!(fs.stage("/RETRY", false), Err(FsError::IoError)));
}

#[test]
fn divergent_mirrors_after_reopen_refuse_reclaim() {
    let disk = MemDisk::fat32();
    {
        let mut state = disk.0.lock().unwrap();
        state.image[16] = 2;
        state.image.copy_within(512..1024, 1024);
    }
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    fs.create("/A").unwrap().write(&[42; 512]).unwrap();
    fs.create("/B").unwrap().write(&[13; 512]).unwrap();
    drop(fs);
    // The secondary FAT claims that B's chain carries on into A.
    disk.0.lock().unwrap().image[1040..1044].copy_from_slice(&3u32.to_le_bytes());
    let before = disk.snapshot();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    assert_eq!(fs.remove("/A"), Err(FsError::IoError));
    assert_eq!(disk.snapshot(), before);
}

#[test]
fn failed_barrier_around_publication_never_frees_old_chain() {
    for (mount, after) in [("/barrier-before", false), ("/barrier-after", true)] {
        let disk = MemDisk::fat32();
        mount_fat32_rw(mount, Box::new(disk.clone())).unwrap();
        let path = format!("{mount}/DATA");
        write_file(&path, b"old").unwrap();
        {
            let mut state = disk.0.lock().unwrap();
            state.fail_flush = Some(state.flushes + if after { 2 } else { 1 });
        }
        assert_eq!(write_file(&path, b"new"), Err(FsError::IoError));
        assert_eq!(&disk.snapshot()[524..528], &0x0fff_ffffu32.to_le_bytes());
        let new_fat = if after { 0x0fff_ffffu32 } else { 0 };
        assert_eq!(&disk.snapshot()[528..532], &new_fat.to_le_bytes());
        vfs_unmount(mount).unwrap();
        mount_fat32(mount, Box::new(disk)).unwrap();
        assert_eq!(read_file(&path).unwrap(), if after { b"new" } else { b"old" });
    }
}

#[test]
fn mkdir_and_directory_growth_discard_before_publication() {
    for full in [false, true] {
        for fault in ["barrier", "cancel", "link read", "publication"] {
            if !full && fault == "link read" { continue; }
            let disk = MemDisk::fat32();
            if full {
                let mut state = disk.0.lock().unwrap();
                for i in 0..16 {
                    let pos = 1024 + i * 32;
                    state.image[pos..pos + 11].copy_from_slice(format!("F{i:02}        ").as_bytes());
                }
            }
            let before = disk.snapshot();
            let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
            {
                let mut state = disk.0.lock().unwrap();
                state.durable = Some(before.clone());
                let next = state.flushes + 1;
                match fault {
                    "cancel" => state.on_flush = Some((next, |_| CANCEL_AFTER.set(Some(0)))),
                    "link read" => state.on_flush = Some((next, |s| s.fail_read_once = Some(1))),
                    "publication" if full => state.on_flush = Some((next, |s| s.fail_after_write = Some(1))),
                    "publication" => state.on_flush = Some((next, |s| s.fail_after_write = Some(2))),
                    _ => state.fail_flush = Some(next),
                }
            }
            let expected = if fault == "cancel" { FsError::Cancelled } else { FsError::IoError };
            assert_eq!(fs.mkdir("/NEW"), Err(expected), "full={full} fault={fault}");
            let mut reopened = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
            if fault == "publication" {
                // The write reached the image before the error. Both the
                // directory sector and every cluster it reaches must survive.
                assert!(reopened.readdir("/NEW").is_ok());
                assert_eq!(&disk.snapshot()[524..528], &0x0fff_ffffu32.to_le_bytes());
                if full {
                    let link = u32::from_le_bytes(disk.snapshot()[520..524].try_into().unwrap());
                    assert_eq!(link & 0x0fff_ffff, 4);
                }
                continue;
            }
            {
                let state = disk.0.lock().unwrap();
                assert_eq!(&state.image[512..1536], &before[512..1536]);
                assert_eq!(&state.durable.as_ref().unwrap()[512..1536], &before[512..1536]);
            }
            assert!(matches!(reopened.stat("/NEW"), Err(FsError::NotFound)));
            reopened.mkdir("/NEW").unwrap();
            assert!(reopened.readdir("/NEW").is_ok());
        }
    }
}

#[test]
fn transfer_reports_initial_barrier_and_separate_staged_cleanup_failure() {
    let disk = MemDisk::fat32();
    mount_fs("/cleanup-src", ramfs(), false).unwrap();
    mount_fat32_rw("/cleanup-dst", Box::new(disk.clone())).unwrap();
    write_file("/cleanup-src/A", b"new").unwrap();
    write_file("/cleanup-dst/A", b"old").unwrap();
    {
        let mut s = disk.0.lock().unwrap();
        let n = s.flushes + 1;
        s.fail_flush = Some(n);
        s.on_flush = Some((n, |s| s.fail_write = Some(1)));
    }
    let mut console = Console::default();
    mv::run(&["/cleanup-src/A", "/cleanup-dst/A"], &mut console);
    assert!(console.0.contains("I/O error (flushing staged destination data)"));
    assert!(console.0.contains("Staged data cleanup failed: Could not reclaim unpublished clusters"));
    assert!(!console.0.contains("Directory updated"));
    assert_eq!(read_file("/cleanup-src/A"), Ok(b"new".to_vec()));
    let reopened = Fat32Fs::new(Box::new(disk.clone())).unwrap();
    let mut data = [0; 3];
    assert_eq!(reopened.open("/A").unwrap().read(&mut data), Ok(3));
    assert_eq!(&data, b"old");
    assert_eq!(&disk.snapshot()[524..532], &[255, 255, 255, 15, 255, 255, 255, 15]);
}

#[test]
fn literal_dot_components_require_real_directories() {
    mount_fs("/dot-path", ramfs(), false).unwrap();
    write_file("/dot-path/input", b"input").unwrap();
    write_file("/dot-path/target", b"target").unwrap();
    create_dir("/dot-path/dir").unwrap();
    let mut console = Console::default();
    cp::run(&["/dot-path/missing/../input", "/dot-path/target"], &mut console);
    assert!(console.0.contains("not found"));
    for (source, dest) in [
        ("/dot-path/input/../input", "/dot-path/target"),
        ("/dot-path/input/.", "/dot-path/target"),
        ("/dot-path/input", "/dot-path/input/../target"),
        ("/dot-path/input/../inp*", "/dot-path/target"),
    ] {
        console.0.clear();
        mv::run(&[source, dest], &mut console);
        assert!(console.0.contains("Not a directory"), "{}", console.0);
        assert_eq!(read_file("/dot-path/target").unwrap(), b"target");
        assert_eq!(read_file("/dot-path/input").unwrap(), b"input");
    }
    cp::run(&["/dot-path/dir/../input", "/dot-path/dir/./output"], &mut console);
    assert_eq!(read_file("/dot-path/dir/output").unwrap(), b"input");
}

#[test]
fn recursive_merge_detects_lfn_and_sfn_resolving_to_one_slot() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/lfn-merge-dst", Box::new(disk.clone())).unwrap();
    create_dir("/lfn-merge-dst/TREE").unwrap();
    write_file("/lfn-merge-dst/TREE/LONGNA~1", b"canary").unwrap();
    let long = "Long Name";
    {
        let mut state = disk.0.lock().unwrap();
        let offset = 3 * 512 + 64;
        state.image.copy_within(offset..offset + 32, offset + 32);
        let checksum = b"LONGNA~1   ".iter().fold(0u8, |v, n| v.rotate_right(1).wrapping_add(*n));
        let lfn = &mut state.image[offset..offset + 32];
        lfn.fill(0);
        lfn[0] = 0x41;
        lfn[11] = 0x0f;
        lfn[13] = checksum;
        for (i, ch) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
            .into_iter().zip(long.encode_utf16().chain([0]).chain(std::iter::repeat(0xffff))) {
            lfn[i..i + 2].copy_from_slice(&ch.to_le_bytes());
        }
    }
    mount_fs("/lfn-merge-src", ramfs(), false).unwrap();
    create_dir("/lfn-merge-src/TREE").unwrap();
    write_file("/lfn-merge-src/TREE/LONGNA~1", b"first").unwrap();
    write_file("/lfn-merge-src/TREE/Long Name", b"second").unwrap();
    let before = disk.snapshot();
    let mut console = Console::default();
    cp::run(&["-r", "/lfn-merge-src/TREE", "/lfn-merge-dst"], &mut console);
    assert!(console.0.contains("checking destination directory entry names"));
    assert_eq!(disk.snapshot(), before);
    assert_eq!(read_file("/lfn-merge-dst/TREE/Long Name").unwrap(), b"canary");
}

#[test]
fn copy_glob_and_move_into_directory_on_fat() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/globfat", Box::new(disk.clone())).unwrap();
    for dir in ["SRC", "SRC/SUB", "DST", "MOVED"] {
        create_dir(&format!("/globfat/{dir}")).unwrap();
    }
    write_file("/globfat/SRC/A.TXT", b"a").unwrap();
    write_file("/globfat/SRC/SUB/B.TXT", b"b").unwrap();
    let mut console = Console::default();
    cp::run(&["-r", "/globfat/SRC/*", "/globfat/DST/"], &mut console);
    assert_eq!(read_file("/globfat/DST/A.TXT"), Ok(b"a".to_vec()), "{}", console.0);
    assert_eq!(read_file("/globfat/DST/SUB/B.TXT"), Ok(b"b".to_vec()));
    mv::run(&["/globfat/DST/A.TXT", "/globfat/MOVED"], &mut console);
    assert_eq!(read_file("/globfat/MOVED/A.TXT"), Ok(b"a".to_vec()));
    assert_eq!(read_file("/globfat/DST/A.TXT"), Err(FsError::NotFound));
}

#[test]
fn glob_matches_components_without_dotfiles_and_snapshots_sources() {
    mount_fs("/glob-ram", ramfs(), false).unwrap();
    for path in ["/glob-ram/a", "/glob-ram/b", "/glob-ram/out"] {
        create_dir(path).unwrap();
    }
    for (path, data) in [("a/é.txt", b"a"), ("a/.secret", b"s"), ("b/l.txt", b"b"), ("b/l.bin", b"c")] {
        write_file(&format!("/glob-ram/{path}"), data).unwrap();
    }
    let mut console = Console::default();
    cp::run(&["/glob-ram/*/?.txt", "/glob-ram/out/"], &mut console);
    assert_eq!(read_file("/glob-ram/out/é.txt"), Ok(b"a".to_vec()));
    assert_eq!(read_file("/glob-ram/out/l.txt"), Ok(b"b".to_vec()));
    mv::run(&["/glob-ram/a/*", "/glob-ram/b/missing*", "/glob-ram/out"], &mut console);
    assert_eq!(read_file("/glob-ram/a/é.txt"), Ok(b"a".to_vec()));
    assert_eq!(read_file("/glob-ram/out/.secret"), Err(FsError::NotFound));
    assert!(console.0.contains("expanding source"));

    write_file("/glob-ram/a/l.txt", b"first").unwrap();
    mv::run(&["/glob-ram/a/l.txt", "/glob-ram/b/l.txt", "/glob-ram/out"], &mut console);
    assert_eq!(read_file("/glob-ram/out/l.txt"), Ok(b"first".to_vec()));
    assert_eq!(read_file("/glob-ram/b/l.txt"), Ok(b"b".to_vec()));
    assert!(console.0.contains("destination already used"));
}

#[test]
fn directory_copy_rejects_alias_descendants_and_mount_boundaries() {
    let disk = MemDisk::fat32();
    // This test isolates VFS alias detection. Production overlapping RW
    // opens are covered by the leased-adapter tests.
    #[derive(Clone)]
    struct Alias(MemDisk);
    impl DiskIo for Alias {
        fn volume_id(&self) -> Option<(usize, u64)> { Some((std::sync::Arc::as_ptr(&self.0.0) as usize, 0)) }
        fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> { self.0.read(sector, buf) }
        fn write(&mut self, sector: u64, buf: &[u8]) -> Result<(), FsError> { self.0.write(sector, buf) }
        fn flush(&mut self) -> Result<(), FsError> { self.0.flush() }
    }
    for path in ["/tree-main", "/tree-alias"] {
        mount_fat32_rw(path, Box::new(Alias(disk.clone()))).unwrap();
    }
    create_dir("/tree-main/SRC").unwrap();
    create_dir("/tree-main/SRC/SUB").unwrap();
    write_file("/tree-main/SRC/A.TXT", b"original").unwrap();
    let before = disk.snapshot();
    let mut console = Console::default();
    cp::run(&["-r", "/tree-main/SRC", "/tree-alias/src/sub/"], &mut console);
    assert!(console.0.contains("same file"));
    mv::run(&["/tree-main/SRC", "/tree-main"], &mut console);
    assert_eq!(disk.snapshot(), before);
    mount_fs("/tree-main/SRC/SUB", ramfs(), false).unwrap();
    write_file("/tree-main/SRC/SUB/hidden", b"mounted").unwrap();
    cp::run(&["-r", "/tree-main/SRC", "/tree-main/COPY"], &mut console);
    assert!(console.0.contains("Resource busy"));
    console.0.clear();
    mv::run(&["/tree-alias/src", "/tree-main/COPY"], &mut console);
    assert!(console.0.contains("Resource busy"));
    assert_eq!(disk.snapshot(), before);
    vfs_unmount("/tree-main/SRC/SUB").unwrap();
    cp::run(&["-r", "/tree-main/SRC", "/tree-main/SRC2"], &mut console);
    assert_eq!(read_file("/tree-main/SRC2/A.TXT"), Ok(b"original".to_vec()));
}

#[test]
fn recursive_move_retains_whole_source_if_second_file_fails() {
    let disk = MemDisk::fat32();
    mount_fs("/move-tree-source", ramfs(), false).unwrap();
    mount_fat32_rw("/move-tree-dest", Box::new(disk.clone())).unwrap();
    create_dir("/move-tree-source/TREE").unwrap();
    write_file("/move-tree-source/TREE/A", b"first").unwrap();
    write_file("/move-tree-source/TREE/B", b"second").unwrap();
    disk.0.lock().unwrap().fail_write = Some(5); // data for the second file
    let mut console = Console::default();
    mv::run(&["/move-tree-source/TREE", "/move-tree-dest/"], &mut console);
    assert!(console.0.contains("I/O error (writing destination data)"), "{}", console.0);
    assert_eq!(read_file("/move-tree-dest/TREE/A"), Ok(b"first".to_vec()));
    assert_eq!(read_file("/move-tree-dest/TREE/B"), Err(FsError::NotFound));
    assert_eq!(read_file("/move-tree-source/TREE/A"), Ok(b"first".to_vec()));
    assert_eq!(read_file("/move-tree-source/TREE/B"), Ok(b"second".to_vec()));
}

#[test]
fn tree_move_refuses_two_names_that_alias_on_fat() {
    let disk = MemDisk::fat32();
    mount_fs("/case-tree-src", ramfs(), false).unwrap();
    mount_fat32_rw("/case-tree-dst", Box::new(disk.clone())).unwrap();
    create_dir("/case-tree-src/TREE").unwrap();
    write_file("/case-tree-src/TREE/A", b"first").unwrap();
    write_file("/case-tree-src/TREE/a", b"second").unwrap();
    let before = disk.snapshot();
    let mut console = Console::default();
    mv::run(&["/case-tree-src/TREE", "/case-tree-dst"], &mut console);
    assert!(console.0.contains("checking destination directory entry names"));
    assert_eq!(disk.snapshot(), before);
    assert_eq!(read_file("/case-tree-src/TREE/A"), Ok(b"first".to_vec()));
    assert_eq!(read_file("/case-tree-src/TREE/a"), Ok(b"second".to_vec()));
}

#[test]
fn cancelled_move_before_publish_keeps_old_destination_and_source() {
    let disk = MemDisk::fat32();
    mount_fs("/late-cancel-src", ramfs(), false).unwrap();
    mount_fat32_rw("/late-cancel-dst", Box::new(disk.clone())).unwrap();
    write_file("/late-cancel-src/A", b"new").unwrap();
    write_file("/late-cancel-dst/A", b"old").unwrap();
    CANCEL_AFTER.set(Some(6)); // during the commit's full ownership walk
    assert_eq!(move_file("/late-cancel-src/A", "/late-cancel-dst/A"), Err(FsError::Cancelled));
    assert_eq!(read_file("/late-cancel-src/A"), Ok(b"new".to_vec()));
    assert_eq!(read_file("/late-cancel-dst/A"), Ok(b"old".to_vec()));

    {
        let mut state = disk.0.lock().unwrap();
        state.on_flush = Some((state.flushes + 2, |_| CANCEL_AFTER.set(Some(0))));
    }
    assert_eq!(move_file("/late-cancel-src/A", "/late-cancel-dst/A"), Err(FsError::Cancelled));
    assert_eq!(read_file("/late-cancel-src/A"), Ok(b"new".to_vec()));
    assert_eq!(read_file("/late-cancel-dst/A"), Ok(b"new".to_vec()));
}

#[test]
fn failed_source_unlink_keeps_both_copies() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/unlink-src", Box::new(disk.clone())).unwrap();
    mount_fs("/unlink-dst", ramfs(), false).unwrap();
    write_file("/unlink-src/A", b"new").unwrap();
    write_file("/unlink-dst/A", b"old").unwrap();
    disk.0.lock().unwrap().fail_write = Some(2);
    let mut console = Console::default();
    mv::run(&["/unlink-src/A", "/unlink-dst/A"], &mut console);
    assert!(console.0.contains("I/O error (removing source)"));
    assert_eq!(read_file("/unlink-src/A"), Ok(b"new".to_vec()));
    assert_eq!(read_file("/unlink-dst/A"), Ok(b"new".to_vec()));
}

#[test]
fn partial_source_read_failure_keeps_old_target() {
    let source = MemDisk::fat32();
    let dest = MemDisk::fat32();
    mount_fat32_rw("/read-fault-source", Box::new(source.clone())).unwrap();
    mount_fat32_rw("/read-fault-dest", Box::new(dest.clone())).unwrap();
    let data = vec![42; 32 * 1024];
    write_file("/read-fault-source/A", &data).unwrap();
    write_file("/read-fault-dest/A", b"old").unwrap();
    let before = dest.snapshot();
    source.0.lock().unwrap().fail_read = Some(36); // fail after one 16 KiB chunk
    let mut console = Console::default();
    cp::run(&["/read-fault-source/A", "/read-fault-dest/A"], &mut console);
    assert!(console.0.contains("I/O error (reading source data)"));
    assert_eq!(read_file("/read-fault-dest/A"), Ok(b"old".to_vec()));
    assert_eq!(dest.snapshot()[512..1536], before[512..1536]);
    source.0.lock().unwrap().fail_read = None;
    assert_eq!(read_file("/read-fault-source/A"), Ok(data));
}

#[test]
fn ambiguous_publication_keeps_live_new_chain_and_move_source() {
    let disk = MemDisk::fat32();
    mount_fs("/ambig-src", ramfs(), false).unwrap();
    mount_fat32_rw("/ambig-dst", Box::new(disk.clone())).unwrap();
    write_file("/ambig-src/file", &[42; 1200]).unwrap();
    write_file("/ambig-dst/file", b"old").unwrap();
    disk.0.lock().unwrap().fail_after_write = Some(2);
    let mut console = Console::default();
    mv::run(&["/ambig-src/file", "/ambig-dst/file"], &mut console);
    assert!(console.0.contains("I/O error (publishing destination; outcome uncertain)"));
    assert_eq!(read_file("/ambig-src/file"), Ok(vec![42; 1200]));
    vfs_unmount("/ambig-dst").unwrap();
    disk.0.lock().unwrap().fail_after_write = None;
    mount_fat32("/ambig-dst", Box::new(disk)).unwrap();
    assert_eq!(read_file("/ambig-dst/file"), Ok(vec![42; 1200]));
}

#[test]
fn directory_growth_failure_does_not_link_uninitialized_cluster() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/growth", Box::new(disk.clone())).unwrap();
    // Fill the root with one full sector of entries.
    for i in 0..16 {
        write_file(&format!("/growth/F{i:02}"), b"").unwrap();
    }
    {
        let mut state = disk.0.lock().unwrap();
        state.image[3 * 512..4 * 512].copy_within(0..32, 32);
        state.image[3 * 512..3 * 512 + 11].copy_from_slice(b"STALE   TXT");
        state.fail_write = Some(3);
    }
    let before = disk.snapshot();
    assert_eq!(write_file("/growth/NEW", b""), Err(FsError::IoError));
    assert_eq!(disk.snapshot(), before);
    assert_eq!(read_file("/growth/STALE.TXT"), Err(FsError::NotFound));
    assert_eq!(vfs_readdir("/growth").unwrap().len(), 16);
    disk.0.lock().unwrap().fail_write = None;
    write_file("/growth/NEW", b"new").unwrap();
    assert_eq!(read_file("/growth/NEW"), Ok(b"new".to_vec()));
    assert_eq!(vfs_readdir("/growth").unwrap().len(), 17);
}

#[test]
fn persistent_log_validates_slot_before_touching_data_and_reports_publish_failure() {
    let disk = MemDisk::fat32();
    disk.0.lock().unwrap().image[71..82].copy_from_slice(&fat32::LOG_VOLUME_LABEL);
    assert!(matches!(mount_fat32_rw("/log-rw", Box::new(disk.clone())), Err(FsError::ReservedLogVolume)));
    let mut fs = fat32::Fat32Fs::new_log_writer(Box::new(disk.clone())).unwrap();
    for path in ["VIBRA.LOG", "SHELL.LOG"] {
        fs.create(path).unwrap().write(b"attribute canary").unwrap();
        let (_, _, slot) = fs.lookup(path).unwrap().unwrap();
        let attr = slot.sector as usize * 512 + slot.offset + 11;
        disk.0.lock().unwrap().image[attr] |= 1;
        let before = disk.snapshot();
        assert_eq!(fs.write_log_at(&slot, 0, b"unsafe", &mut None), Err(FsError::ReadOnly));
        let (_, _, ro_slot) = fs.lookup(path).unwrap().unwrap();
        assert_eq!(fs.write_log_at(&ro_slot, 0, b"unsafe", &mut None), Err(FsError::ReadOnly));
        assert_eq!(disk.snapshot(), before);
        disk.0.lock().unwrap().image[attr] &= !1;
        // Same name, different metadata (e.g. a recycled directory slot).
        disk.0.lock().unwrap().image[attr + 1] ^= 0x10;
        let before = disk.snapshot();
        assert_eq!(fs.write_log_at(&slot, 0, b"unsafe", &mut None), Err(FsError::Busy));
        assert_eq!(disk.snapshot(), before);
    }
    let (start, size, slot) = fs.lookup("VIBRA.LOG").unwrap().unwrap();
    disk.0.lock().unwrap().fail_write = Some(slot.sector);
    let mut publication = None;
    assert_eq!(fs.write_log_at(&slot, size as u64, b"not published", &mut publication), Err(FsError::IoError));
    assert!(publication.is_some());
    let got = fs.lookup("VIBRA.LOG").unwrap().unwrap();
    assert_eq!((got.0, got.1), (start, size));
}

#[test]
fn persistent_log_reconciles_ambiguous_publication_without_replaying_prefix() {
    use crate::log_append::Progress;
    for file in ["VIBRA.LOG", "SHELL.LOG"] {
        for fault in ["before write", "after write", "after flush", "unrecoverable"] {
            let disk = MemDisk::fat32();
            let before = b"prior boot\n";
            let prefix = b"current prefix\n";
            let tail = b"next chunk\n";
            disk.0.lock().unwrap().image[71..82].copy_from_slice(&fat32::LOG_VOLUME_LABEL);
            let open = || Fat32Fs::new_log_writer(Box::new(disk.clone())).unwrap();
            let mut fs = open();
            fs.create(file).unwrap().write(before).unwrap();
            let (_, size, slot) = fs.lookup(file).unwrap().unwrap();
            let mut progress = Progress::new(slot, size, 0);
            {
                let mut state = disk.0.lock().unwrap();
                state.durable = Some(state.image.clone());
                match fault {
                    "before write" => state.fail_write = Some(slot.sector),
                    "after write" => state.fail_after_write = Some(slot.sector),
                    _ => state.fail_flush = Some(state.flushes + 2),
                }
            }
            assert_eq!(progress.append(&mut fs, prefix, prefix.len(), 1024), Err(FsError::IoError));
            assert!(progress.needs_reconcile());
            assert_eq!(progress.cursor(), 0);
            {
                let mut state = disk.0.lock().unwrap();
                state.fail_write = None;
                state.fail_after_write = None;
                if fault == "unrecoverable" {
                    // After hotplug, someone changed the record without
                    // changing the file's name, size or location.
                    state.image[slot.sector as usize * 512 + slot.offset + 12] ^= 1;
                }
            }
            let mut fs = open(); // Same medium; drop/recreate the sink's FS view.
            if fault == "unrecoverable" {
                let before = disk.snapshot();
                for _ in 0..2 {
                    assert_eq!(progress.reconcile(&mut fs, file), Err(FsError::IoError));
                    assert_eq!(progress.append(&mut fs, prefix, prefix.len(), 1024), Err(FsError::IoError));
                }
                assert_eq!(disk.snapshot(), before);
                continue;
            }
            progress.reconcile(&mut fs, file).unwrap();
            if fault == "before write" {
                assert_eq!(progress.cursor(), 0);
                progress.append(&mut fs, prefix, prefix.len(), 1024).unwrap();
            }
            assert_eq!(progress.cursor(), prefix.len());
            progress.append(&mut fs, tail, prefix.len() + tail.len(), 1024).unwrap();
            let mut file = open().open(file).unwrap();
            let mut contents = vec![0; file.size()];
            assert_eq!(file.read(&mut contents).unwrap(), contents.len());
            assert_eq!(contents, [&before[..], &prefix[..], &tail[..]].concat());
        }
    }
}

fn ramfs() -> Box<RamFs> {
    let mut fs = RamFs::new();
    fs.mount().unwrap();
    Box::new(fs)
}

#[test]
fn longest_mount_on_component_boundary() {
    let mut table = mount::MountTable::new();
    for path in ["/mnt/subdir", "/", "/mnt"] {
        table.mount_rw(path, ramfs()).unwrap();
    }
    for (path, idx, local) in [
        ("/", 1, "/"),
        ("/tmp", 1, "/tmp"),
        ("/tmp/a", 1, "/tmp/a"),
        ("/mnt", 2, "/"),
        ("/mnt/file", 2, "/file"),
        ("/mnt2/file", 1, "/mnt2/file"),
        ("/mnt/subdir/file", 0, "/file"),
        ("/mnt/../tmp//./a", 1, "/tmp/a"),
    ] {
        assert_eq!(table.find_fs(path), Some((idx, local.into())), "{path}");
    }
}

// Все тесты с глобальной таблицей используют собственные точки монтирования.
#[test]
fn copy_to_relative_alias_keeps_contents() {
    mount_fs("/copy", ramfs(), false).unwrap();
    set_current_dir("/copy");
    write_file("note", b"vibra").unwrap();
    let result = copy_file("note", "/copy/./note");
    set_current_dir("/");
    assert_eq!(read_file("/copy/note").unwrap(), b"vibra");
    assert!(result.is_err());
}

#[test]
fn repeated_move_does_not_delete_target() {
    mount_fs("/move", ramfs(), false).unwrap();
    write_file("/move/old", b"vibra").unwrap();
    let args = ["/move/old", "/move/new"];
    let mut console = Console::default();
    mv::run(&args, &mut console);
    assert_eq!(read_file(args[0]), Err(FsError::NotFound));
    mv::run(&args, &mut console);
    assert_eq!(read_file(args[1]).unwrap(), b"vibra");
    assert!(console.0.contains("not found"));
}

#[test]
fn touch_preserves_fat_file() {
    mount_fat32_rw("/touch", Box::new(MemDisk::fat32())).unwrap();
    write_file("/touch/abc.txt", b"vibra").unwrap();
    let mut console = Console::default();
    touch::run(&["/touch/ABC.TXT"], &mut console);
    assert_eq!(read_file("/touch/abc.txt").unwrap(), b"vibra");
    assert!(!console.0.contains("Error"));
}

#[test]
fn fat_alias_is_not_a_copy_destination() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/case", Box::new(disk.clone())).unwrap();
    write_file("/case/a.txt", b"vibra").unwrap();
    let before = disk.snapshot();
    assert!(copy_file("/case/a.txt", "/case/A.TXT").is_err());
    assert!(disk.snapshot() == before);
}

#[test]
fn cancelled_copy_preserves_existing_target() {
    mount_fs("/cancel", ramfs(), false).unwrap();
    mount_fat32_rw("/fat", Box::new(MemDisk::fat32())).unwrap();
    write_file("/cancel/src", &[42; 32768]).unwrap();
    write_file("/fat/dst", b"original").unwrap();
    CANCEL_AFTER.set(Some(1));
    assert!(copy_file("/cancel/src", "/fat/dst").is_err());
    assert!(read_file("/fat/dst").unwrap() == b"original");
}

#[test]
fn failed_save_preserves_old_chain() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/save", Box::new(disk.clone())).unwrap();
    write_file("/save/note", b"old").unwrap();
    disk.0.lock().unwrap().fail_write = Some(4);
    assert!(write_file("/save/note", &[42; 1024]).is_err());
    assert_eq!(read_file("/save/note").unwrap(), b"old");
}

#[test]
fn full_volume_keeps_destination_and_reclaims_pending_clusters() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/full", Box::new(disk.clone())).unwrap();
    write_file("/full/file", b"original").unwrap();
    let before = disk.snapshot();
    assert_eq!(
        write_file("/full/file", &[1; 65536]),
        Err(FsError::DiskFull)
    );
    assert_eq!(read_file("/full/file").unwrap(), b"original");
    assert!(disk.snapshot()[512..1536] == before[512..1536]);
}

#[test]
fn failed_directory_write_keeps_both_files() {
    let disk = MemDisk::fat32();
    mount_fs("/src", ramfs(), false).unwrap();
    mount_fat32_rw("/dst", Box::new(disk.clone())).unwrap();
    write_file("/src/file", b"new").unwrap();
    write_file("/dst/file", b"old").unwrap();
    disk.0.lock().unwrap().fail_write = Some(2);
    assert_eq!(move_file("/src/file", "/dst/file"), Err(FsError::IoError));
    assert_eq!(read_file("/src/file").unwrap(), b"new");
    assert_eq!(read_file("/dst/file").unwrap(), b"old");
    disk.0.lock().unwrap().fail_write = None;
    // The driver cannot distinguish failure before a sector write from
    // failure after it. Retry only after reopening and checking the image.
    let before_retry = disk.snapshot();
    assert_eq!(move_file("/src/file", "/dst/file"), Err(FsError::IoError));
    assert_eq!(disk.snapshot(), before_retry);
    vfs_unmount("/dst").unwrap();
    mount_fat32_rw("/dst", Box::new(disk.clone())).unwrap();
    assert_eq!(read_file("/dst/file").unwrap(), b"old");
    move_file("/src/file", "/dst/file").unwrap();
    assert_eq!(read_file("/src/file"), Err(FsError::NotFound));
    assert_eq!(read_file("/dst/file").unwrap(), b"new");
}

#[test]
fn mounted_not_found_does_not_fall_back() {
    let mut root = ramfs();
    root.mkdir("/covered").unwrap();
    root.create("/covered/private")
        .unwrap()
        .write(b"hidden")
        .unwrap();
    mount_fs("/", root, false).unwrap();
    mount_fs("/covered", ramfs(), false).unwrap();
    assert_eq!(read_file("/covered/private"), Err(FsError::NotFound));
    assert_eq!(remove_entry("/covered/private"), Err(FsError::NotFound));
    vfs_unmount("/covered").unwrap();
    assert_eq!(read_file("/covered/private").unwrap(), b"hidden");
    assert!(!dir_exists("/covered/private"));
    assert_eq!(vfs_unmount("/covered/.."), Err(FsError::PermissionDenied));
}

#[test]
fn fat_lfn_aliases_unicode_limits_and_invalid_records() {
    let disk = MemDisk::fat32();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    fs.create("/LONGFI~1.TXT").unwrap();
    fs.create("/Long file name.txt").unwrap();
    assert!(fs.same_file("/LONGFI~2.TXT", "/Long file name.txt").unwrap());
    fs.mkdir("/Документы 2026").unwrap();
    let path = format!("/документы 2026/{}😀{}", "a".repeat(12), "b".repeat(241));
    fs.create(&path).unwrap();
    assert!(fs.exists(&path));
    assert!(matches!(fs.create(&path.to_uppercase()), Err(FsError::AlreadyExists)));
    let before = disk.snapshot();
    for invalid in ["/bad?name", "/tail.", "/tail ", "/bad|name", &format!("{path}x")] {
        assert!(matches!(fs.create(invalid), Err(FsError::InvalidPath)));
    }
    assert_eq!(disk.snapshot(), before);
    for byte in [0, 12, 13, 26] {
        disk.0.lock().unwrap().image[2 * 512 + 32 + byte] ^= 1;
        assert!(matches!(fs.open("/LONGFI~2.TXT"), Err(FsError::IoError)));
        disk.0.lock().unwrap().image[2 * 512 + 32 + byte] ^= 1;
    }
}

#[test]
fn fat_rename_changes_only_one_sector_and_preserves_the_chain() {
    let disk = MemDisk::fat32();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    fs.create("/REPORT~1.TXT").unwrap().write(b"neighbor").unwrap();
    let mut old = fs.create("/A.TXT").unwrap();
    old.write(&[42; 1150]).unwrap();
    let (cluster, size, slot) = fs.lookup("/A.TXT").unwrap().unwrap();
    let mut src = "/A.TXT";
    for dst in ["/Report with spaces.txt", "/Отчёт за год 😀.txt", "/B.TXT"] {
        let before = disk.snapshot();
        let writes = disk.0.lock().unwrap().writes;
        fs.rename(src, dst).unwrap();
        assert_eq!(disk.0.lock().unwrap().writes, writes + 1);
        let after = disk.snapshot();
        let base = slot.sector as usize * 512;
        assert_eq!(before[..base + 32], after[..base + 32]);
        assert_eq!(before[base + 512..], after[base + 512..]);
        assert_eq!(old.write(b"!"), Err(FsError::Busy));
        let ro = Fat32Fs::new(Box::new(disk.clone())).unwrap();
        assert!(!ro.exists(src));
        let (head, bytes, _) = ro.lookup(dst).unwrap().unwrap();
        assert_eq!((head, bytes), (cluster, size));
        if dst.starts_with("/Report") { assert!(ro.same_file(dst, "/REPORT~2.TXT").unwrap()); }
        src = dst;
    }
    let before = disk.snapshot();
    assert_eq!(fs.rename(src, "/REPORT~1.TXT"), Err(FsError::NotSupported));
    assert_eq!(fs.rename(src, "/bad?name"), Err(FsError::InvalidPath));
    assert_eq!(fs.rename(src, &format!("/{}", "a".repeat(255))), Err(FsError::NotSupported));
    assert_eq!(before, disk.snapshot());
}

#[test]
fn fat_uncertain_directory_write_retires_mutations() {
    for op in ["rename", "remove", "truncate"] {
        for flush in [false, true] {
            let disk = MemDisk::fat32();
            let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
            fs.create("/A").unwrap().write(b"file").unwrap();
            {
                let mut state = disk.0.lock().unwrap();
                if flush { state.fail_flush = Some(state.flushes + 1); }
                else { state.fail_after_write = Some(2); }
            }
            let result = match op {
                "rename" => fs.rename("/A", "/new long name"),
                "remove" => fs.remove("/A"),
                _ => fs.truncate("/A"),
            };
            assert_eq!(result, Err(FsError::IoError));
            let writes = disk.0.lock().unwrap().writes;
            assert_eq!(fs.mkdir("/NEW"), Err(FsError::IoError));
            assert_eq!(disk.0.lock().unwrap().writes, writes);
        }
    }
}

#[test]
fn fat_lfn_staged_suffix_is_hidden_if_publication_fails() {
    let disk = MemDisk::fat32();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    let path = format!("/{}", "x".repeat(255));
    disk.0.lock().unwrap().fail_write = Some(2);
    assert!(fs.create(&path).is_err());
    disk.0.lock().unwrap().fail_write = None;
    let mut reopened = Fat32Fs::new_rw(Box::new(disk)).unwrap();
    assert!(reopened.readdir("/").unwrap().is_empty());
    reopened.create(&path).unwrap();
    assert!(reopened.exists(&path));
}

#[test]
#[ignore = "requires mkfs.fat, mtype and fsck.fat"]
fn fat_lfn_external_image() {
    use std::{fs::File, os::unix::fs::FileExt, process::Command};
    struct Image(File);
    impl DiskIo for Image {
        fn read(&mut self, sector: u64, data: &mut [u8]) -> Result<(), FsError> {
            self.0.read_exact_at(data, sector * 512).map_err(|_| FsError::IoError)
        }
        fn write(&mut self, sector: u64, data: &[u8]) -> Result<(), FsError> {
            self.0.write_all_at(data, sector * 512).map_err(|_| FsError::IoError)
        }
        fn flush(&mut self) -> Result<(), FsError> {
            self.0.sync_data().map_err(|_| FsError::IoError)
        }
    }
    let tmp = std::env::temp_dir().join(format!("vibra-lfn-{}", std::process::id()));
    std::fs::create_dir(&tmp).unwrap();
    let path = tmp.join("volume.img");
    let file = File::create_new(&path).unwrap();
    file.set_len(64 << 20).unwrap();
    assert!(Command::new("mkfs.fat").args(["-F", "32"]).arg(&path).status().unwrap().success());
    let mut fs = Fat32Fs::new_rw(Box::new(Image(file))).unwrap();
    fs.mkdir("/Test directory").unwrap();
    fs.create("/Test directory/Long file name.txt").unwrap().write(b"vibra").unwrap();
    fs.rename("/Test directory/Long file name.txt", "/Test directory/Renamed file with spaces.txt").unwrap();
    fs.create(&format!("/{}", "x".repeat(255))).unwrap();
    fs.sync("/").unwrap();
    let out = Command::new("mtype").arg("-i").arg(&path).arg("::/Test directory/Renamed file with spaces.txt").output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"vibra");
    assert!(Command::new("fsck.fat").arg("-n").arg(&path).status().unwrap().success());
    fs.remove("/Test directory/Renamed file with spaces.txt").unwrap();
    fs.rmdir("/Test directory").unwrap();
    fs.remove(&format!("/{}", "x".repeat(255))).unwrap();
    fs.unmount().unwrap();
    drop(fs);
    let open = || Box::new(Image(File::options().read(true).write(true).open(&path).unwrap()));
    let name = "/Repeated replacement.bin";
    for cycle in 0..100u8 {
        let mut fs = Fat32Fs::new_rw(open()).unwrap();
        fs.mount().unwrap();
        let mut pending = fs.stage(name, true).unwrap();
        let content = [cycle; 1025];
        assert_eq!(pending.write(&content).unwrap(), content.len());
        pending.commit().unwrap();
        fs.sync("/").unwrap();
        fs.unmount().unwrap();
        drop(fs);
        let check = Command::new("fsck.fat").arg("-n").arg(&path).output().unwrap();
        assert!(check.status.success(), "cycle {cycle}: {check:?}");
        let out = Command::new("mtype").arg("-i").arg(&path).arg(format!("::{name}")).output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, content, "cycle {cycle}");
    }

    std::fs::remove_file(path).unwrap();
    std::fs::remove_dir(tmp).unwrap();
}

#[test]
fn fat_lfn_delete_across_three_sectors_preserves_neighbors() {
    let disk = MemDisk::fat32();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    for n in 0..15 { fs.create(&format!("/F{n}")).unwrap(); }
    let name = format!("/{}", "x".repeat(255));
    fs.mkdir(&name).unwrap();
    let child = format!("{name}/long child name");
    fs.create(&child).unwrap().write(b"content").unwrap();
    fs.create("/after").unwrap();
    assert_eq!(fs.rmdir(&name), Err(FsError::NotEmpty));
    fs.remove(&child).unwrap();
    fs.rmdir(&name).unwrap();
    fs.sync("/").unwrap();
    let mut reopened = Fat32Fs::new(Box::new(disk)).unwrap();
    assert_eq!(reopened.readdir("/").unwrap().len(), 16);
    assert!(reopened.exists("/F14") && reopened.exists("/after"));
    assert!(!reopened.exists(&name));
}

#[test]
fn fat_fsinfo_requires_all_signatures_and_preserves_unknown_counts() {
    for (valid, count, expected) in [(false, 50u32, 50u32), (true, 50, 49),
        (true, u32::MAX, u32::MAX), (true, 500, u32::MAX), (true, 0, u32::MAX)] {
        let disk = MemDisk::fat32();
        {
            let mut state = disk.0.lock().unwrap();
            let image = &mut state.image;
            image.copy_within(512..1024, 1024);
            image[14] = 2;
            image[48] = 1;
            let info = &mut image[512..1024];
            info.fill(0);
            info[..4].copy_from_slice(&0x41615252u32.to_le_bytes());
            info[484..488].copy_from_slice(&0x61417272u32.to_le_bytes());
            info[488..492].copy_from_slice(&count.to_le_bytes());
            if valid { info[510..512].copy_from_slice(&[0x55, 0xaa]); }
        }
        let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
        fs.mkdir("/test").unwrap();
        let read = |offset| u32::from_le_bytes(disk.snapshot()[offset..offset+4].try_into().unwrap());
        let report = fs.allocation_report(true).unwrap();
        assert_eq!(report.free_hint, (valid && expected != u32::MAX).then_some(expected));
        assert_eq!(report.free, 123);
        assert_eq!(report.orphans, Some(0));
        assert_eq!(read(1000usize), expected);
        assert_eq!(read(1004), if valid { 4 } else { 0 });
        fs.rmdir("/test").unwrap();
        assert_eq!(read(1000), if expected == u32::MAX { u32::MAX } else { count });
    }
}

#[test]
fn unmount_waits_for_open_files_even_with_force() {
    let disk = MemDisk::fat32();
    let root = "/pin-fat32";
    let path = "/pin-fat32/FILE.TXT";
    mount_fat32_rw(root, Box::new(disk.clone())).unwrap();
    let mut writer = vfs_create(path).unwrap();
    assert_eq!(vfs_unmount(root), Err(FsError::Busy));
    writer.write(b"ok").unwrap();
    writer.close().unwrap();
    vfs_unmount(root).unwrap();
    mount_fat32(root, Box::new(disk)).unwrap();
    let mut reader = vfs_open(path).unwrap();
    assert_eq!(vfs_unmount_force(root), Err(FsError::Busy));
    let mut buf = [0; 2];
    assert_eq!(reader.read(&mut buf), Ok(2));
    assert_eq!(&buf, b"ok");
    assert_eq!(reader.write(b"no"), Err(FsError::ReadOnly));
    drop(reader);
    vfs_unmount(root).unwrap();
}

#[test]
fn staged_append_does_not_rescan_the_chain_for_every_chunk() {
    let disk = MemDisk::fat32();
    let fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    let mut pending = fs.stage("/STREAM", false).unwrap();
    let mut expected = Vec::new();
    for n in 0..80 {
        let data = vec![n; if n % 2 == 0 { 511 } else { 513 }];
        pending.write(&data).unwrap();
        pending.write(&[]).unwrap();
        expected.extend_from_slice(&data);
    }
    let reads = disk.0.lock().unwrap().reads;
    assert!(reads < 80 * 12, "{reads} reads for 80 clusters");
    pending.commit().unwrap();
    let mut buf = vec![0; expected.len()];
    let mut reopened = Fat32Fs::new(Box::new(disk)).unwrap().open("/STREAM").unwrap();
    assert_eq!(reopened.read(&mut buf), Ok(expected.len()));
    assert_eq!(buf, expected);
}

#[test]
fn fat32_stale_reader_never_reads_a_recycled_chain() {
    let disk = MemDisk::fat32();
    mount_fat32_rw("/recycled", Box::new(disk)).unwrap();
    write_file("/recycled/F", b"one").unwrap();
    let mut reader = vfs_open("/recycled/F").unwrap();
    write_file("/recycled/F", b"two").unwrap();
    write_file("/recycled/G", b"new").unwrap();
    let mut buf = [0; 3];
    assert_eq!(reader.read(&mut buf), Err(FsError::Busy));
    assert_eq!(buf, [0; 3]);
    drop(reader);
    vfs_unmount("/recycled").unwrap();
}

#[test]
fn fat32_failed_directory_publication_blocks_new_and_inflight_writes() {
    let disk = MemDisk::fat32();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    let mut pending = fs.stage("/PENDING", false).unwrap();
    let mut file = fs.create("/FILE").unwrap();
    let mut writer = fs.stage("/NEW", false).unwrap();
    writer.write(b"new").unwrap();
    disk.0.lock().unwrap().fail_after_write = Some(2);
    assert_eq!(writer.commit(), Err(FsError::IoError));
    disk.0.lock().unwrap().fail_after_write = None;
    let before = disk.snapshot();
    assert_eq!(pending.write(b"pending"), Err(FsError::IoError));
    assert_eq!(file.write(b"bad"), Err(FsError::IoError));
    assert_eq!(fs.remove("/NEW"), Err(FsError::IoError));
    assert!(matches!(fs.stage("/MORE", false), Err(FsError::IoError)));
    assert_eq!(disk.snapshot(), before);
}

#[test]
fn recycled_identical_directory_record_invalidates_old_writer_and_replacement() {
    let disk = MemDisk::fat32();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    let mut stale = fs.create("/A").unwrap();
    stale.write(b"old").unwrap();
    let mut pending = fs.stage("/A", true).unwrap();
    pending.write(b"pending").unwrap();
    let old_record = disk.snapshot()[1024..1056].to_vec();
    fs.remove("/A").unwrap();
    fs.create("/A").unwrap().write(b"new").unwrap();
    assert_eq!(disk.snapshot()[1024..1056], old_record);
    assert_eq!(stale.write(b"x"), Err(FsError::Busy));
    assert_eq!(pending.commit(), Err(FsError::Busy));
    let mut data = [0; 3];
    fs.open("/A").unwrap().read(&mut data).unwrap();
    assert_eq!(&data, b"new");
}

#[test]
fn fat_allocation_report_counts_orphans_bad_clusters_and_crosslinks_without_changes() {
    let disk = MemDisk::fat32();
    let mut fs = Fat32Fs::new_rw(Box::new(disk.clone())).unwrap();
    fs.create("/A").unwrap().write(&[1; 700]).unwrap();
    fs.create("/B").unwrap().write(&[2; 512]).unwrap();
    let (_, _, b) = fs.lookup("/B").unwrap().unwrap();
    drop(fs);
    {
        let mut state = disk.0.lock().unwrap();
        state.image[536..540].copy_from_slice(&7u32.to_le_bytes());
        state.image[540..544].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
        state.image[544..548].copy_from_slice(&0x0fff_fff7u32.to_le_bytes());
        state.read_only = true;
        state.writes = 0;
    }
    let root = "/fsck-report";
    mount_fat32(root, Box::new(disk.clone())).unwrap();
    let before = disk.snapshot();
    let expected = AllocationReport { total: 126, free: 119, bad: 1, unit_bytes: 512,
        orphans: Some(2), free_hint: None };
    assert_eq!(allocation_report(root, true).unwrap(), expected);
    assert_eq!(allocation_report(root, false).unwrap(), AllocationReport { orphans: None, ..expected });
    assert_eq!(allocation_report("/fsck-report/A", true), Err(FsError::NotFound));
    for check in [false, true] {
        CANCEL_AFTER.set(Some(0));
        assert_eq!(allocation_report(root, check), Err(FsError::Cancelled));
    }
    assert_eq!(disk.snapshot(), before);
    let offset = b.sector as usize * 512 + b.offset + 26;
    disk.0.lock().unwrap().image[offset..offset+2].copy_from_slice(&4u16.to_le_bytes());
    assert_eq!(allocation_report(root, true), Err(FsError::CrossLink(4)));
    disk.0.lock().unwrap().image[528..532].copy_from_slice(&3u32.to_le_bytes());
    assert!(allocation_report(root, true).is_err());
    assert_eq!(disk.0.lock().unwrap().writes, 0);
    vfs_unmount(root).unwrap();
}
