// Приёмник логов на FAT32: boot-лог (VIBRA.LOG) и журнал shell (SHELL.LOG).
//
// Только по явному разрешению Limine `log=vibralog` или
// `log=vibralog:XXXX-XXXX` (FAT Volume ID). Сначала проверяем ВСЕ окна
// только для чтения. Открываем rw только однозначно выбранный VIBRALOG.
//
// Проверяются USB mass storage, NVMe, AHCI (SATA). IDE и ATAPI (CD)
// доступны только для чтения и показываются при явном `log scan`.
// Для hybrid-образов (`iso-debug`) дополнительно смотрятся MBR-записи, даже
// если GPT о них ничего не знает.
//
// Файлы создаются заранее скриптом сборки либо на месте. Приёмник дописывает
// после опубликованного EOF. Барьеры отделяют данные от публикации размера.

use super::policy::{FatId, Policy, Volume, VOLUME_LABEL};
use super::append::Progress;
use super::{first_cursor, read_chunk, session_first_cursor, session_read_chunk, session_total, total_len};
use crate::fs::disk::{DiskIo, SharedDisk};
use crate::fs::fat32::Fat32Fs;
use crate::fs::partition::read_partitions;
use crate::fs::vfs::{FileSystem, FsError};
use crate::println;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use limine::request::ExecutableCmdlineRequest;
use spin::{Lazy, Mutex};

pub(crate) static CMDLINE: ExecutableCmdlineRequest = ExecutableCmdlineRequest::new();
// Запоминаем только значение политики, без ссылки на память загрузчика.
static POLICY: Lazy<Policy> = Lazy::new(|| {
    CMDLINE
        .response()
        .map_or(Policy::Ram, |r| Policy::parse(r.cmdline()))
});

pub(crate) fn policy() -> Policy {
    *POLICY
}

/// Имя файла boot-лога (8.3).
pub const LOG_FILE: &str = "VIBRA.LOG";
/// Имя файла журнала shell (8.3).
pub const SHELL_FILE: &str = "SHELL.LOG";

/// Предел boot-лога на носителе.
const MAX_BOOT_BYTES: u64 = 4 * 1024 * 1024;
/// Предел журнала shell на носителе.
const MAX_SHELL_BYTES: u64 = 2 * 1024 * 1024;
/// Размер порции записи.
const CHUNK: usize = 4096;

struct Sink {
    fs: Fat32Fs,
    progress: Progress,
    /// Максимальный размер файла.
    capacity: u64,
    /// true — журнал shell, false — boot-лог.
    shell: bool,
    /// Сколько раз подряд запись не удалась.
    ///
    /// Носитель может принимать команды, но отвергать запись (например,
    /// флешка в режиме только чтения или с повреждённой ФС). Тогда каждый
    /// `checkpoint()` упирается в таймаут записи и тормозит ввод. После
    /// нескольких подряд неудач приёмник отключается совсем.
    write_failures: u32,
}

/// Сколько подряд неудачных записей терпим, прежде чем отключить приёмник.
const MAX_WRITE_FAILURES: u32 = 3;

/// Оба журнала всегда относятся к одному и тому же выбранному окну.
struct Attached {
    id: FatId,
    window: SharedDisk,
    offset: u64,
    boot: Sink,
    shell: Option<Sink>,
    usb_disks: Vec<SharedDisk>,
    usb_connections: Vec<u64>,
    buffer: Box<[u8; CHUNK]>,
}

static ATTACHED: Mutex<Option<Attached>> = Mutex::new(None);
// Keep acknowledged and in-flight positions until the same registration
// passes policy selection and restores both logs. A new registration may
// be the very same flash drive or a clone, with some of this boot's bytes.
#[derive(Clone)]
struct DetachedProgress {
    disk: SharedDisk,
    offset: u64,
    id: FatId,
    boot: (Progress, u32),
    shell: Option<(Progress, u32)>,
}

static DETACHED: Mutex<Option<DetachedProgress>> = Mutex::new(None);
static LAST_ERROR: Mutex<Option<&'static str>> = Mutex::new(None);

// Nonblocking single writer, including the interval when flush takes the
// sink out of ATTACHED. No spin guard is held across disk I/O.
static SINK_BUSY: AtomicBool = AtomicBool::new(false);
struct SinkPermit;
impl SinkPermit {
    fn take() -> Option<Self> {
        SINK_BUSY.compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .ok().map(|_| Self)
    }
}
impl Drop for SinkPermit {
    fn drop(&mut self) { SINK_BUSY.store(false, Ordering::Release); }
}

/// Время последней попытки (мс с загрузки) — троттлинг после boot.
static LAST_ATTACH_MS: AtomicUsize = AtomicUsize::new(0);
/// Интервал между попытками после загрузки. Приёмник больше не «сдаётся»:
/// флешку можно воткнуть позже, и лог продолжит писаться.
const IDLE_RETRY_MS: usize = 10_000;

/// Окно в диск: общий носитель + диапазон в 512-байтных секторах.
///
/// Хранится как описание, а не как готовый `DiskIo`: для двух файлов
/// (boot + shell) нужно два независимых окна на один и тот же том.
struct Window {
    shared: SharedDisk,
    offset: u64,
    sectors: u64,
}

impl Window {
    fn open(&self) -> Result<Box<dyn DiskIo>, FsError> {
        Ok(Box::new(self.shared.open_ro(self.offset, self.sectors)?))
    }

    fn volume(&self, disk: &mut dyn DiskIo) -> Result<Option<Volume>, FsError> {
        let mut bpb = [0; 512];
        disk.read(0, &mut bpb)?;
        Ok(Volume::from_bpb(&bpb, self.shared.is_read_only()))
    }

    fn probe(&self) -> Result<Option<Volume>, &'static str> {
        let mut disk = self.open().map_err(|_| "cannot check all log volumes")?;
        let volume = self.volume(disk.as_mut()).map_err(|_| "cannot read FAT32 volume ID")?;
        match Fat32Fs::new(disk) {
            Ok(fs) if volume.is_some_and(|v| v.label != fs.label()) => Err("FAT32 volume label changed"),
            Ok(_) => Ok(volume),
            Err(FsError::InvalidPath) => Ok(None),
            Err(_) => Err("cannot check all log volumes"),
        }
    }

    fn open_selected(&self, id: FatId) -> Result<Fat32Fs, &'static str> {
        let mut disk = self.shared.open_rw(self.offset, self.sectors)
            .map_err(|_| "cannot open VIBRALOG read-write")?;
        let expected = Volume { label: VOLUME_LABEL, id, read_only: false };
        if self.volume(&mut disk) != Ok(Some(expected)) {
            return Err("selected VIBRALOG changed or is read-only");
        }
        Fat32Fs::new_log_writer(Box::new(disk)).map_err(|_| "cannot open VIBRALOG read-write")
    }
}

/// Записи hybrid MBR в тех же 512-байтных единицах, что и `read_partitions`.
fn mbr_entries(disk: &mut dyn DiskIo) -> Result<Vec<(u64, u64, u8)>, FsError> {
    let mut sector = [0u8; 512];
    disk.read(0, &mut sector)?;
    if sector[510] != 0x55 || sector[511] != 0xAA {
        return Ok(Vec::new());
    }

    let ratio = (disk.sector_size() / 512) as u64;
    let mut result = Vec::new();
    for index in 0..4usize {
        let base = 446 + index * 16;
        let kind = sector[base + 4];
        let start = u32::from_le_bytes([
            sector[base + 8],
            sector[base + 9],
            sector[base + 10],
            sector[base + 11],
        ]) as u64;
        let count = u32::from_le_bytes([
            sector[base + 12],
            sector[base + 13],
            sector[base + 14],
            sector[base + 15],
        ]) as u64;
        if count != 0 && start != 0 {
            result.push((start * ratio, count * ratio, kind));
        }
    }
    Ok(result)
}

fn is_fat_type(kind: u8) -> bool {
    matches!(kind, 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E)
}

fn overlaps(a_start: u64, a_len: u64, b_start: u64, b_len: u64) -> bool {
    a_start < b_start.saturating_add(b_len) && b_start < a_start.saturating_add(a_len)
}

/// Окна-кандидаты на одном диске: разделы GPT/MBR + hybrid-MBR либо весь диск.
/// Partition discovery reads only the requested sectors. A whole-disk RO
/// lease would conflict with unrelated mounted RW windows. Never bypass the
/// registry: an overlapping request still fails closed.
struct PartitionProbe {
    disk: SharedDisk,
    sectors: u64,
}

impl DiskIo for PartitionProbe {
    fn sector_size(&self) -> usize { self.disk.sector_size() }
    fn is_read_only(&self) -> bool { true }
    fn read(&mut self, sector: u64, buf: &mut [u8]) -> Result<(), FsError> {
        if buf.is_empty() { return Ok(()); }
        let count = (buf.len() as u64).div_ceil(512);
        if sector.checked_add(count).is_none_or(|end| end > self.sectors) {
            return Err(FsError::InvalidPath);
        }
        // Partition readers operate in 512-byte units. Round up to the
        // device block boundary for 4Kn, then copy only the requested bytes.
        let ratio = (self.sector_size() / 512) as u64;
        let start = sector / ratio * ratio;
        let end = (sector + count).div_ceil(ratio).checked_mul(ratio).ok_or(FsError::InvalidPath)?;
        if end > self.sectors { return Err(FsError::InvalidPath); }
        let mut view = self.disk.open_ro(start, end - start)?;
        let len = usize::try_from((end - start).checked_mul(512).ok_or(FsError::InvalidPath)?)
            .map_err(|_| FsError::InvalidPath)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| FsError::ResourceLimit)?;
        data.resize(len, 0);
        view.read(0, &mut data)?;
        let offset = ((sector - start) * 512) as usize;
        buf.copy_from_slice(&data[offset..offset + buf.len()]);
        Ok(())
    }
    fn read_lba(&mut self, lba: u64, buf: &mut [u8]) -> Result<(), FsError> {
        let sector = lba.checked_mul((self.sector_size() / 512) as u64).ok_or(FsError::InvalidPath)?;
        self.read(sector, buf)
    }
}

fn windows_of(shared: SharedDisk, sectors: u64) -> Result<Vec<Window>, &'static str> {
    let mut view = PartitionProbe { disk: shared.clone(), sectors };
    let parts = read_partitions(&mut view, sectors).map_err(|_| "invalid or unreadable partition table")?;
    let mbr = mbr_entries(&mut view).map_err(|_| "cannot read partition table")?;

    let mut windows: Vec<Window> = Vec::new();
    for part in &parts {
        windows.push(Window {
            shared: shared.clone(),
            offset: part.start_lba,
            sectors: part.sectors,
        });
    }
    for (start, count, kind) in mbr {
        if !is_fat_type(kind) {
            continue;
        }
        if parts
            .iter()
            .any(|p| overlaps(p.start_lba, p.sectors, start, count))
        {
            continue;
        }
        windows.push(Window {
            shared: shared.clone(),
            offset: start,
            sectors: count,
        });
    }

    if windows.is_empty() {
        // Superfloppy: FAT32 без таблицы разделов (hdd.img в QEMU).
        windows.push(Window {
            shared,
            offset: 0,
            sectors,
        });
    } else {
        // Не допускаем выход за диск и пересечение с чужим разделом.
        for (i, w) in windows.iter().enumerate() {
            if w.offset == 0
                || w.sectors == 0
                || w.sectors > sectors.saturating_sub(w.offset)
                || windows[..i]
                    .iter()
                    .any(|p| overlaps(p.offset, p.sectors, w.offset, w.sectors))
            {
                return Err("invalid or overlapping disk partitions");
            }
        }
    }
    Ok(windows)
}

/// Clone disk registrations under the registry lock; probe them only after
/// releasing it. Keep the hybrid-MBR checks in addition to the VFS partitions.
fn candidate_windows(scan: bool, cancel: bool) -> Result<Vec<Window>, &'static str> {
    use crate::drivers::{ahci, nvme, usb::storage};
    let expected = (!scan).then(|| [storage::disks().len(), ahci::active_ports().len(),
        usize::from(nvme::disk_info().is_some())]);
    let disks = {
        let manager = crate::fs::get_disk_manager().lock();
        let entries = manager.entries();
        let count = |driver| entries.iter().filter(|e| e.kind == "disk" && e.driver == driver).count();
        // A failed registration (e.g. unreadable partition table) is not
        // evidence that the writable disk contains no competing VIBRALOG.
        if expected.is_some_and(|counts| counts != [count("usb"), count("ahci"), count("nvme")]) {
            return Err("cannot check all log volumes (unregistered disk)");
        }
        entries.iter().filter(|e| e.kind == "disk")
            .map(|e| (e.disk.clone(), e.sectors)).collect::<Vec<_>>()
    };

    let mut windows = Vec::new();
    for (disk, sectors) in disks {
        if cancel && crate::poll_cancel() {
            return Err("scan cancelled");
        }
        if !scan && disk.is_read_only() {
            continue;
        }
        if sectors == 0 || !matches!(disk.sector_size(), 512 | 2048 | 4096) {
            return Err("unsupported disk geometry");
        }
        windows.extend(windows_of(disk, sectors)?);
    }
    Ok(windows)
}

/// Готовит приёмник: находит/создаёт файл и читает его цепочку.
fn prepare(mut fs: Fat32Fs, file: &str, shell: bool, saved: Option<(Progress, u32)>) -> Option<Sink> {
    let capacity = if shell { MAX_SHELL_BYTES } else { MAX_BOOT_BYTES };
    if let Some((mut progress, write_failures)) = saved {
        // Never recreate a previously attached file whose entry went missing.
        let recovering = progress.needs_reconcile();
        progress.reconcile(&mut fs, file).ok()?;
        return Some(Sink { fs, progress, capacity, shell, write_failures: if recovering { 0 } else { write_failures } });
    }
    let mut entry = match fs.lookup(file) {
        Ok(value) => value,
        Err(_) => return None,
    };
    if entry.is_none() {
        // Файла нет (например, раздел отформатирован вручную) — создаём.
        FileSystem::create(&mut fs, file).ok()?;
        entry = fs.lookup(file).ok().flatten();
    }
    let (_, size, slot) = entry?;
    fs.check_log_name(&slot, file).ok()?;

    fs.validate_log_chain(&slot).ok()?;

    Some(Sink {
        fs,
        capacity,
        progress: Progress::new(slot, size, if shell {
            session_first_cursor()
        } else {
            first_cursor()
        }),
        shell,
        write_failures: 0,
    })
}

/// Compare registrations, not drive letters. Also track live connections,
/// including disks whose partition tables prevent them from registering.
fn usb_snapshot() -> Vec<SharedDisk> {
    crate::fs::get_disk_manager()
        .lock()
        .entries()
        .iter()
        .filter(|e| e.driver == "usb" && e.kind == "disk")
        .map(|e| e.disk.clone())
        .collect()
}

fn usb_connections() -> Vec<u64> {
    crate::drivers::usb::storage::disks().into_iter().map(|info| info.connection).collect()
}

fn topology_changed(active: &Attached) -> bool {
    if active.usb_connections != usb_connections() { return true; }
    let Some(manager) = crate::fs::get_disk_manager().try_lock() else {
        return true;
    };
    let mut disks = manager
        .entries()
        .iter()
        .filter(|e| e.driver == "usb" && e.kind == "disk");
    active
        .usb_disks
        .iter()
        .any(|old| !disks.next().is_some_and(|e| old.same_device(&e.disk)))
        || disks.next().is_some()
}

fn detach(active: &Attached) {
    *DETACHED.lock() = Some(DetachedProgress {
        disk: active.window.clone(), offset: active.offset, id: active.id,
        boot: (active.boot.progress, active.boot.write_failures),
        shell: active.shell.as_ref().map(|s| (s.progress, s.write_failures)),
    });
}

/// Первый вызов — шаг 8.5, после перечисления USB, до инициализации VFS.
pub fn attach() -> bool {
    println!("[LOG] policy: {}", policy());
    try_attach(false)
}

pub fn force_attach() -> bool {
    try_attach(true)
}

fn try_attach(cancel: bool) -> bool {
    if !policy().enabled() {
        return false;
    }
    if is_attached() {
        flush();
        return is_attached();
    }
    let Some(permit) = SinkPermit::take() else { return false };
    if is_attached() { return true; }
    LAST_ATTACH_MS.store(crate::timer::uptime_ms() as usize, Ordering::Relaxed);
    match select_volume(cancel) {
        Ok(active) => {
            println!(
                "[LOG] writing logs to VIBRALOG ({}): /{} ({} KiB slot), /{}: {}",
                active.id,
                LOG_FILE,
                active.boot.capacity / 1024,
                SHELL_FILE,
                if active.shell.is_some() {
                    "on"
                } else {
                    "unavailable"
                }
            );
            *LAST_ERROR.lock() = None;
            *ATTACHED.lock() = Some(active);
            drop(permit);
            flush();
            is_attached()
        }
        Err(error) => {
            report_missing(error);
            false
        }
    }
}

fn select_volume(cancel: bool) -> Result<Attached, &'static str> {
    let windows = candidate_windows(false, cancel)?;
    let (index, id) = policy().select(windows.iter().map(|window| {
        if cancel && crate::poll_cancel() {
            return Err("scan cancelled");
        }
        window.probe()
    }))?;
    let window = &windows[index];
    let saved = DETACHED.lock().clone();
    if let Some(saved) = &saved {
        if !saved.disk.same_device(&window.shared) || saved.offset != window.offset || saved.id != id {
            return Err("cannot restore log position on a new VIBRALOG registration");
        }
    }
    let boot_fs = window.open_selected(id)?;
    boot_fs.validate_log_volume().map_err(|error| match error {
        FsError::ResourceLimit => "cannot validate VIBRALOG cluster ownership (memory limit)",
        FsError::Busy => "cannot validate VIBRALOG cluster ownership (device busy)",
        _ => "cannot validate VIBRALOG cluster ownership (I/O or inconsistent FAT)",
    })?;
    boot_fs.check_write_barrier().map_err(|error| match error {
        FsError::UsbCacheRejected(0x20) => "VIBRALOG write barrier rejected by USB (SYNCHRONIZE CACHE, 05/20/00)",
        FsError::UsbCacheRejected(0x24) => "VIBRALOG write barrier rejected by USB (SYNCHRONIZE CACHE, 05/24/00)",
        _ => "VIBRALOG write barrier failed",
    })?;
    let shell_fs = boot_fs.clone();
    let boot = prepare(boot_fs, LOG_FILE, false, saved.as_ref().map(|s| s.boot))
        .ok_or(if saved.is_some() { "cannot restore /VIBRA.LOG position" } else { "cannot prepare /VIBRA.LOG" })?;
    let saved_shell = saved.as_ref().and_then(|s| s.shell);
    let shell = prepare(shell_fs, SHELL_FILE, true, saved_shell);
    if saved_shell.is_some() && shell.is_none() { return Err("cannot restore /SHELL.LOG position"); }
    *DETACHED.lock() = None;
    Ok(Attached {
        id,
        window: window.shared.clone(),
        offset: window.offset,
        boot,
        shell,
        usb_disks: usb_snapshot(),
        usb_connections: usb_connections(),
        buffer: Box::new([0; CHUNK]),
    })
}

fn report_missing(error: &'static str) {
    if LAST_ERROR.lock().replace(error) != Some(error) {
        println!("[LOG] RAM only: {}", error);
    }
}

pub(crate) fn reason() -> &'static str {
    if !policy().enabled() {
        return "disk logging disabled";
    }
    LAST_ERROR.lock().unwrap_or("not attached")
}

/// `log scan` никогда не создаёт файлы, даже при log=vibralog.
pub fn scan() -> Vec<String> {
    let mut lines = alloc::vec![format!("policy: {}", policy())];
    let windows = match candidate_windows(true, true) {
        Ok(windows) => windows,
        Err(error) => {
            lines.push(String::from(error));
            return lines;
        }
    };
    lines.push(format!("candidates: {}", windows.len()));
    for (index, window) in windows.iter().enumerate() {
        if crate::poll_cancel() {
            lines.push(String::from("scan cancelled"));
            break;
        }
        let mut disk = match window.open() {
            Ok(disk) => disk,
            Err(error) => {
                lines.push(format!("  [{index}] cannot open volume ({error:?})"));
                continue;
            }
        };
        let id = match window.volume(disk.as_mut()) {
            Ok(Some(volume)) => volume.id.to_string(),
            _ => String::from("unavailable"),
        };
        let fs = match Fat32Fs::new(disk) {
            Ok(fs) => fs,
            Err(error) => {
                lines.push(format!("  [{index}] not FAT32 ({error:?})"));
                continue;
            }
        };
        let label = String::from_utf8_lossy(&fs.label()).trim().to_string();
        let size = |name| match fs.lookup(name) {
            Ok(Some((_, size, _))) => format!("{} B", size),
            Ok(None) => String::from("-"),
            Err(_) => String::from("error"),
        };
        lines.push(format!(
            "  [{}] label=\"{}\" {} id={} VIBRA.LOG={} SHELL.LOG={}",
            index,
            label,
            if window.shared.is_read_only() { "ro" } else { "rw" },
            id,
            size(LOG_FILE),
            size(SHELL_FILE),
        ));
    }
    lines.push(String::from(
        "Limine: log=vibralog or log=vibralog:XXXX-XXXX (FAT ID)",
    ));
    lines
}

pub fn describe() -> Vec<String> {
    let mut lines = alloc::vec![format!("policy: {}", policy())];
    let guard = ATTACHED.lock();
    if let Some(active) = guard.as_ref() {
        lines.push(format!("volume: VIBRALOG (FAT ID {})", active.id));
        lines.push(format!(
            "boot log: {} written, {} KiB capacity",
            active.boot.progress.written(),
            active.boot.capacity / 1024
        ));
        if let Some(shell) = &active.shell {
            lines.push(format!(
                "shell log: {} written, {} KiB capacity",
                shell.progress.written(),
                shell.capacity / 1024
            ));
        } else {
            lines.push(String::from("shell log: not attached"));
        }
    } else {
        lines.push(format!("volume: not attached ({})", reason()));
    }
    lines
}

/// Одна порция на журнал. Во время I/O приёмником владеет вызывающий.
pub fn flush() {
    let _ = flush_mode(FlushMode::OneChunk);
}

pub(super) fn flush_all() -> Result<(), &'static str> {
    if !policy().enabled() { return Ok(()); }
    if !is_attached() && !try_attach(false) { return Err(reason()); }
    flush_mode(FlushMode::Drain)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FlushMode { OneChunk, Drain }

fn flush_mode(mode: FlushMode) -> Result<(), &'static str> {
    let Some(permit) = SinkPermit::take() else { return Err("log sink busy"); };
    let Some(mut guard) = ATTACHED.try_lock() else {
        return Err("log sink busy");
    };
    let active = guard.take();
    drop(guard);
    let Some(mut active) = active else {
        drop(permit);
        if mode == FlushMode::OneChunk && super::boot_finished() && policy().enabled() {
            let now = crate::timer::uptime_ms() as usize;
            if now.saturating_sub(LAST_ATTACH_MS.load(Ordering::Relaxed)) >= IDLE_RETRY_MS {
                try_attach(false);
            }
        }
        return Err("log sink not attached");
    };
    // Во время boot реестр только заполняется, hotplug запускается в shell.
    if super::boot_finished() && topology_changed(&active) {
        detach(&active);
        report_missing("USB disks changed; rechecking VIBRALOG");
        return Err("USB disks changed");
    }
    let (boot_end, shell_end) = (total_len(), session_total());
    let boot = flush_sink(&mut active.boot, &mut active.buffer[..], boot_end, mode);
    let shell = match active.shell.as_mut() {
        Some(sink) => flush_sink(sink, &mut active.buffer[..], shell_end, mode),
        None if shell_end != 0 => Err("SHELL.LOG unavailable"),
        None => Ok(()),
    };
    let unrecoverable = |s: &Sink| s.progress.needs_reconcile() && s.write_failures >= MAX_WRITE_FAILURES;
    if unrecoverable(&active.boot) || active.shell.as_ref().is_some_and(unrecoverable) {
        // An unreadable or mismatched record must not be replaced by a new
        // cursor, even after a manual attach. Preserve both positions.
        detach(&active);
        let error = "cannot reconcile log position after ambiguous write";
        report_missing(error);
        return Err(error);
    }
    *ATTACHED.lock() = Some(active);
    boot.and(shell)
}

fn flush_sink(sink: &mut Sink, buffer: &mut [u8], end: usize, mode: FlushMode) -> Result<(), &'static str> {
    if sink.fs.device_is_read_only() || sink.write_failures >= MAX_WRITE_FAILURES {
        return Err("log sink disabled after write failure");
    }
    if sink.progress.needs_reconcile() {
        let file = if sink.shell { SHELL_FILE } else { LOG_FILE };
        if sink.progress.reconcile(&mut sink.fs, file).is_err() {
            sink.write_failures += 1;
            return Err("cannot reconcile log position after ambiguous write");
        }
        sink.write_failures = 0;
    }
    if sink.progress.cursor() >= end { return Ok(()); }
    let result = write_pending(sink, buffer, end, mode);
    match result {
        Ok(()) => sink.write_failures = 0,
        Err(FsError::DiskFull) => return Err("log file is full"),
        Err(_) => sink.write_failures += 1,
    }
    result.map_err(|_| "cannot write log file")
}

/// Записывает до снимка курсора или одну порцию для обычного checkpoint.
fn write_pending(sink: &mut Sink, buffer: &mut [u8], end: usize, mode: FlushMode) -> Result<(), FsError> {
    let (first, read): (fn() -> usize, fn(usize, &mut [u8]) -> (usize, usize)) = if sink.shell {
        (session_first_cursor, session_read_chunk)
    } else {
        (first_cursor, read_chunk)
    };

    while sink.progress.cursor() < end {
        let cursor = sink.progress.cursor();
        let first = first().min(end);
        if cursor < first {
            sink.progress.append(&mut sink.fs, b"\n[LOG] bytes dropped: ring buffer overflowed\n", first, sink.capacity)?;
        } else {
            let take = buffer.len().min(end - cursor);
            let (count, next) = read(cursor, &mut buffer[..take]);
            if count == 0 { return Err(FsError::IoError); }
            if next != cursor + count { continue; }
            sink.progress.append(&mut sink.fs, &buffer[..count], next, sink.capacity)?;
        }
        if mode != FlushMode::Drain { break; }
    }
    Ok(())
}

/// Сколько байт boot-лога записано в файл.
pub fn written() -> u64 {
    ATTACHED.lock().as_ref().map_or(0, |a| a.boot.progress.written())
}

/// Сколько байт журнала shell записано в файл.
pub fn shell_written() -> u64 {
    ATTACHED
        .lock()
        .as_ref()
        .and_then(|a| a.shell.as_ref())
        .map_or(0, |s| s.progress.written())
}

/// Подключён ли приёмник.
pub fn is_attached() -> bool {
    ATTACHED.lock().is_some()
}

/// Подключён ли приёмник журнала shell.
pub fn is_shell_attached() -> bool {
    ATTACHED.lock().as_ref().is_some_and(|a| a.shell.is_some())
}
