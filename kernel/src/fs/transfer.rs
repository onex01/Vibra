//! Path expansion and directory traversal for cp/mv. File publication is in operations.
use super::*;
use alloc::{collections::BTreeSet, format, sync::Arc, vec};

const MAX_MATCHES: usize = 4096;
const MAX_DEPTH: usize = 64;

pub struct TransferOptions {
    pub moving: bool,
    pub recursive: bool,
}

fn check_cancel() -> Result<(), FsError> {
    if crate::poll_cancel() { Err(FsError::Cancelled) } else { Ok(()) }
}

fn child(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}

fn parent(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some((dir, _)) if !dir.is_empty() => dir,
        _ => "/",
    }
}

fn require_dir(path: &str) -> Result<(), FsError> {
    if vfs_stat(path)?.file_type != FileType::Directory { return Err(FsError::NotADirectory); }
    Ok(())
}

/// Validate traversed components before applying `.` or `..`. Lexical
/// normalization alone can turn `missing/../file` into an existing operand.
fn literal_path(cwd: &str, path: &str) -> Result<String, FsError> {
    if path.is_empty() || path.contains('\0') { return Err(FsError::InvalidPath); }
    let mut base = String::from(if path.starts_with('/') { "/" } else { cwd });
    let mut parts = path.split('/').filter(|part| !part.is_empty()).peekable();
    while let Some(part) = parts.next() {
        check_cancel()?;
        if matches!(part, "." | "..") {
            // '/' also serves as the initial base when no path was walked.
            if base != "/" { require_dir(&base)?; }
            if part == ".." { base.truncate(parent(&base).len()); }
        } else {
            base = child(&base, part);
            if parts.peek().is_some() { require_dir(&base)?; }
        }
    }
    Ok(base)
}

fn valid_component(name: &str) -> bool {
    !name.is_empty() && !matches!(name, "." | "..") && !name.contains(['/', '\0'])
}

fn wildcard(pattern: &str) -> bool {
    pattern.contains(['*', '?'])
}

fn matches_component(mut pattern: &str, mut name: &str, ignore_ascii_case: bool) -> bool {
    if name.starts_with('.') && !pattern.starts_with('.') {
        return false;
    }
    // Retry only the most recent star, with one more Unicode character.
    let mut star = None;
    while let Some(ch) = name.chars().next() {
        match pattern.chars().next() {
            Some('*') => {
                pattern = &pattern[1..];
                star = Some((pattern, name));
            }
            Some(p) if p == '?' || p == ch || (ignore_ascii_case && p.eq_ignore_ascii_case(&ch)) => {
                pattern = &pattern[p.len_utf8()..];
                name = &name[ch.len_utf8()..];
            }
            _ => {
                let Some((rest, matched)) = star else { return false };
                let Some(first) = matched.chars().next() else { return false };
                name = &matched[first.len_utf8()..];
                pattern = rest;
                star = Some((rest, name));
            }
        }
    }
    pattern.bytes().all(|b| b == b'*')
}

fn expand(cwd: &str, operand: &str) -> Result<Vec<String>, FsError> {
    if !wildcard(operand) {
        return Ok(vec![literal_path(cwd, operand)?]);
    }
    if operand.contains('\0') { return Err(FsError::InvalidPath); }
    let mut paths = vec![String::from(if operand.starts_with('/') { "/" } else { cwd })];
    let mut expanded = false;
    for part in operand.split('/').filter(|part| !part.is_empty()) {
        let mut next = Vec::new();
        for base in paths {
            check_cancel()?;
            if wildcard(part) {
                let listing = resolve_fs(&base).and_then(|(handle, local, _)| {
                    handle.with(|fs| Ok((fs.name() == "fat32", fs.readdir(&local)?)))
                });
                let (ignore_ascii_case, entries) = match listing {
                    Ok(listing) => listing,
                    Err(FsError::NotFound | FsError::NotADirectory) if expanded => continue,
                    Err(error) => return Err(error),
                };
                for entry in entries {
                    check_cancel()?;
                    if valid_component(&entry.name) && matches_component(part, &entry.name, ignore_ascii_case) {
                        if next.len() == MAX_MATCHES { return Err(FsError::NotSupported); }
                        next.push(child(&base, &entry.name));
                    }
                }
            } else {
                match require_dir(&base) {
                    Ok(()) => {}
                    // An absolute path at the root may address a mount directly.
                    Err(FsError::NotFound) if !expanded && base == "/" => {}
                    Err(FsError::NotFound | FsError::NotADirectory) if expanded => continue,
                    Err(error) => return Err(error),
                }
                next.push(resolve_path(&base, part));
            }
        }
        expanded |= wildcard(part);
        paths = next;
    }
    // A literal component after a wildcard may not exist on every branch.
    let mut matches = Vec::new();
    for path in paths {
        check_cancel()?;
        match vfs_stat(&path) {
            Ok(meta) if !operand.ends_with('/') || meta.file_type == FileType::Directory => {
                matches.push(path);
            }
            Ok(_) | Err(FsError::NotFound | FsError::NotADirectory) => {}
            Err(error) => return Err(error),
        }
    }
    matches.sort_unstable();
    matches.dedup();
    if matches.is_empty() { return Err(FsError::NotFound); }
    Ok(matches)
}

fn strict_child(path: &str, dir: &str) -> bool {
    path != dir && path.strip_prefix(dir.trim_end_matches('/')).is_some_and(|rest| rest.starts_with('/'))
}

fn check_tree_mounts(path: &str, allow_root: bool) -> Result<(), FsError> {
    let (volume, local, _) = resolve_fs(path)?;
    for (mount, _, _) in mount_entries() {
        check_cancel()?;
        if (!allow_root && mount == path) || strict_child(&mount, path) {
            return Err(FsError::Busy);
        }
        if mount == "/" || mount == path { continue; }
        // Resolve the parent to see the underlying mountpoint, including
        // FAT case/8.3 aliases and separate mounts of the same volume.
        let Ok((under, mut ancestor, _)) = resolve_fs(parent(&mount)) else { continue };
        if !same_volume(&volume, &under)? { continue; }
        let basename = mount.rsplit('/').next().ok_or(FsError::InvalidPath)?;
        if !allow_root && volume.with(|fs| fs.same_file(&local, &child(&ancestor, basename)))? {
            return Err(FsError::Busy);
        }
        loop {
            check_cancel()?;
            if volume.with(|fs| fs.same_file(&local, &ancestor))? {
                return Err(FsError::Busy);
            }
            if ancestor == "/" { break; }
            ancestor.truncate(parent(&ancestor).len());
        }
    }
    Ok(())
}

fn overlaps(source: &str, dest: &str, recursive: bool) -> Result<bool, FsError> {
    let (from, src, _) = resolve_fs(source)?;
    let (to, dst, _) = resolve_fs(dest)?;
    if !same_volume(&from, &to)? {
        return Ok(false);
    }
    from.with(|fs| {
        if fs.same_file(&src, &dst)? { return Ok(true); }
        if recursive {
            for (dir, mut path) in [(src.as_str(), dst.as_str()), (dst.as_str(), src.as_str())] {
                while path != "/" {
                    check_cancel()?;
                    path = parent(path);
                    if fs.same_file(dir, path)? { return Ok(true); }
                }
            }
        }
        Ok(false)
    })
}

fn stat_optional(path: &str) -> Result<Option<FileMetadata>, FsError> {
    match vfs_stat(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(FsError::NotFound) => Ok(None),
        Err(error) => Err(error),
    }
}

/// Detect sibling names that a case-insensitive destination cannot keep distinct.
fn check_child_names(dest: &str, entries: &[DirEntry]) -> Result<(), FsError> {
    let (handle, local, _) = resolve_fs(dest)?;
    let fat = handle.with(|fs| Ok(fs.name() == "fat32"))?;
    let mut names = BTreeSet::new();
    for entry in entries {
        check_cancel()?;
        if entry.name == "." || entry.name == ".." { continue; }
        if !valid_component(&entry.name) { return Err(FsError::InvalidPath); }
        let key = if fat { entry.name.to_ascii_uppercase() } else { entry.name.clone() };
        if !names.insert(key) { return Err(FsError::AlreadyExists); }
    }
    handle.with(|fs| fs.check_merge_names(&local, entries))
}

fn ensure_dir(path: &str, moving_root: bool) -> Result<(), FsError> {
    let (_, _, ro) = resolve_fs(path)?;
    if ro { return Err(FsError::ReadOnly); }
    match stat_optional(path)? {
        None => vfs_mkdir(path),
        Some(meta) if meta.file_type != FileType::Directory => Err(FsError::NotADirectory),
        Some(_) if moving_root && !vfs_readdir(path)?.is_empty() => Err(FsError::NotEmpty),
        Some(_) => Ok(()),
    }
}

enum Visit {
    Entry(String, String, FileType),
    Children(String, String, alloc::vec::IntoIter<DirEntry>),
}

fn transfer_tree(source: &str, dest: &str, moving: bool) -> Result<u64, TransferError> {
    check_tree_mounts(source, !moving)?;
    check_tree_mounts(dest, !moving)?;
    let (from, _, src_ro) = resolve_fs(source)?;
    let (to, _, dst_ro) = resolve_fs(dest)?;
    if dst_ro || (moving && src_ro) {
        return Err(FsError::ReadOnly.into());
    }
    if moving {
        from.with(|fs| fs.check_move_volume())
            .map_err(TransferError::at("checking move source ownership"))?;
        let cwd = get_current_dir();
        // The shell keeps cwd by path. Do not invalidate it via an alias either.
        if same_or_descendant(source, &cwd)? {
            return Err(FsError::Busy.into());
        }
    }
    let mut todo = vec![Visit::Entry(source.into(), dest.into(), FileType::Directory)];
    let mut remove = Vec::new();
    let mut total = 0;
    while let Some(visit) = todo.pop() {
        check_cancel()?;
        match visit {
            Visit::Entry(src, dst, kind) => {
                let (src_handle, src_local, _) = resolve_fs(&src)?;
                let (dst_handle, _, _) = resolve_fs(&dst)?;
                if !Arc::ptr_eq(&from, &src_handle) || !Arc::ptr_eq(&to, &dst_handle) {
                    return Err(FsError::Busy.into());
                }
                if moving {
                    from.with(|fs| fs.check_move_source(&src_local))
                        .map_err(TransferError::at("checking move source"))?;
                    // Defer all source removals until the entire tree is copied and synced.
                    if remove.len() == MAX_MATCHES { return Err(FsError::NotSupported.into()); }
                    remove.push((src.clone(), kind));
                }
                match kind {
                    FileType::Directory => {
                        if todo.len() == MAX_DEPTH { return Err(FsError::NotSupported.into()); }
                        let entries = vfs_readdir(&src).map_err(TransferError::at("reading source directory"))?;
                        check_child_names(&dst, &entries)
                            .map_err(TransferError::at("checking destination directory entry names"))?;
                        ensure_dir(&dst, moving && src == source)
                            .map_err(TransferError::at("preparing destination directory"))?;
                        todo.push(Visit::Children(src, dst, entries.into_iter()));
                    }
                    FileType::File => match transfer_file(&src, &dst, false) {
                        Ok(bytes) => total += bytes,
                        Err(mut error) => {
                            error.entry = Some((src, dst));
                            return Err(error);
                        }
                    },
                    _ => return Err(FsError::NotSupported.into()),
                }
            }
            Visit::Children(src, dst, mut entries) => {
                if let Some(entry) = entries.next() {
                    if entry.name == "." || entry.name == ".." {
                        todo.push(Visit::Children(src, dst, entries));
                        continue;
                    }
                    let next = Visit::Entry(child(&src, &entry.name), child(&dst, &entry.name), entry.file_type);
                    todo.push(Visit::Children(src, dst, entries));
                    todo.push(next);
                }
            }
        }
    }
    if moving {
        vfs_sync(dest).map_err(TransferError::at("syncing destination tree"))?;
        for (path, kind) in remove.into_iter().rev() {
            check_cancel().map_err(TransferError::at("destination tree published, removing sources"))?;
            let result = if kind == FileType::Directory { vfs_rmdir(&path) } else { vfs_remove(&path) };
            result.map_err(TransferError::at("destination tree published, removing sources"))?;
        }
    }
    Ok(total)
}

fn same_or_descendant(dir: &str, path: &str) -> Result<bool, FsError> {
    let mut current = path;
    loop {
        check_cancel()?;
        match overlaps(dir, current, false) {
            Ok(true) => return Ok(true),
            Ok(false) | Err(FsError::NotFound) => {}
            Err(error) => return Err(error),
        }
        if current == "/" { return Ok(false); }
        current = parent(current);
    }
}

/// Expand all operands before changing entries. report() receives the actual source and target.
pub fn transfer_paths(
    operands: &[&str], dest: &str, options: TransferOptions,
    mut report: impl FnMut(&str, &str, Result<u64, TransferError>),
) -> Result<(), TransferError> {
    let cwd = get_current_dir();
    let target = literal_path(&cwd, dest).map_err(TransferError::at("checking destination"))?;
    let mut sources = Vec::new();
    for &operand in operands {
        let expanded = match expand(&cwd, operand) {
            Ok(paths) => paths,
            Err(error) => {
                report(operand, dest, Err(TransferError::at("expanding source")(error)));
                return Ok(());
            }
        };
        if sources.len() + expanded.len() > MAX_MATCHES { return Err(FsError::NotSupported.into()); }
        sources.extend(expanded.into_iter().map(|path| (path, operand.ends_with('/'))));
    }

    let target_stat = stat_optional(&target).map_err(TransferError::at("checking destination"))?;
    let to_dir = target_stat.is_some_and(|meta| meta.file_type == FileType::Directory);
    if !to_dir && (sources.len() > 1 || dest.ends_with('/')) {
        return Err(TransferError::at("checking destination")(FsError::NotADirectory));
    }
    let mut attempted: Vec<String> = Vec::new();
    for (source, trailing_slash) in &sources {
        let mut dst = target.clone();
        let result = (|| {
            check_cancel()?;
            let meta = vfs_stat(source).map_err(TransferError::at("checking source"))?;
            let is_dir = meta.file_type == FileType::Directory;
            if *trailing_slash && !is_dir { return Err(FsError::NotADirectory.into()); }
            if to_dir {
                let name = source.rsplit('/').next().filter(|s| !s.is_empty()).ok_or(FsError::InvalidPath)?;
                dst = child(&target, name);
            }
            if is_dir && !options.recursive && !options.moving {
                return Err(FsError::IsADirectory.into());
            }
            for previous in &attempted {
                check_cancel()?;
                if overlaps(previous, &dst, false)? {
                    return Err(TransferError::at("destination already used by an earlier operand")(FsError::AlreadyExists));
                }
            }
            for (other, _) in &sources {
                check_cancel()?;
                // Prevent a batch from overwriting an input before its turn.
                if overlaps(other, &dst, is_dir || other != source)? {
                    return Err(FsError::SameFile.into());
                }
            }
            attempted.push(dst.clone());
            if is_dir {
                transfer_tree(source, &dst, options.moving)
            } else {
                transfer_file(source, &dst, options.moving)
            }
        })();
        let stop = result.as_ref().is_err_and(|err| err.cleanup.is_some()
            || matches!(err.error, FsError::Cancelled | FsError::IoError | FsError::CleanupFailed
                | FsError::StagedCleanupFailed | FsError::Busy | FsError::UsbCacheRejected(_)));
        report(source, &dst, result);
        if stop { break; }
    }
    Ok(())
}
