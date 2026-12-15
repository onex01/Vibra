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
// Файлы создаются заранее скриптом сборки либо на месте. Порядок записи:
// сначала данные, затем размер в записи каталога — при обрыве питания файл
// остаётся с валидным префиксом лога, а не с «дырой».

use super::policy::{FatId, Policy, Volume, VOLUME_LABEL};
use super::{first_cursor, read_chunk, session_first_cursor, session_read_chunk};
use crate::fs::disk::{DiskIo, SharedDisk};
use crate::fs::fat32::{DirSlot, Fat32Fs};
use crate::fs::partition::{read_partitions, PartitionDisk};
use crate::fs::vfs::{FileSystem, FsError};
use crate::println;
use alloc::boxed::Box;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use limine::request::ExecutableCmdlineRequest;
use spin::{Lazy, Mutex};

static CMDLINE: ExecutableCmdlineRequest = ExecutableCmdlineRequest::new();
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
/// Порция записи: фиксированный буфер, без аллокаций (путь паники).
const CHUNK: usize = 4096;

struct Sink {
    fs: Fat32Fs,
    slot: DirSlot,
    start_cluster: u32,
    /// Сколько байт можно записать в файл (размер предвыделенной цепочки).
    capacity: u64,
    /// Сколько байт уже записано.
    written: u64,
    /// Позиция в кольцевом буфере, до которой лог записан на диск.
    cursor: usize,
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
    boot: Sink,
    shell: Option<Sink>,
    usb_disks: Vec<SharedDisk>,
    buffer: Box<[u8; CHUNK]>,
}

static ATTACHED: Mutex<Option<Attached>> = Mutex::new(None);
static LAST_ERROR: Mutex<Option<&'static str>> = Mutex::new(None);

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
    fn open(&self) -> Box<dyn DiskIo> {
        Box::new(PartitionDisk::new(
            self.shared.clone(),
            self.offset,
            self.sectors,
        ))
    }

    fn volume(&self, fs: &Fat32Fs) -> Result<Option<Volume>, FsError> {
        let mut bpb = [0; 512];
        self.open().read(0, &mut bpb)?;
        let volume = Volume::from_bpb(&bpb, fs.device_is_read_only());
        if volume.is_some_and(|v| v.label != fs.label()) {
            return Err(FsError::IoError);
        }
        Ok(volume)
    }

    fn probe(&self) -> Result<Option<Volume>, &'static str> {
        match Fat32Fs::new(self.open()) {
            Ok(fs) => self.volume(&fs).map_err(|_| "cannot read FAT32 volume ID"),
            Err(FsError::InvalidPath) => Ok(None), // другая ФС
            Err(_) => Err("cannot check all log volumes"),
        }
    }

    fn open_selected(&self, id: FatId) -> Result<Fat32Fs, &'static str> {
        let fs = Fat32Fs::new_rw(self.open()).map_err(|_| "cannot open VIBRALOG read-write")?;
        // Перепроверяем метку, идентификатор и доступ перед созданием файлов.
        let expected = Volume {
            label: VOLUME_LABEL,
            id,
            read_only: false,
        };
        if self.volume(&fs) != Ok(Some(expected)) || fs.is_read_only() {
            return Err("selected VIBRALOG changed or is read-only");
        }
        Ok(fs)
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
fn windows_of(mut disk: Box<dyn DiskIo>, sectors: u64) -> Result<Vec<Window>, &'static str> {
    let parts = read_partitions(disk.as_mut());
    let mbr = mbr_entries(disk.as_mut()).map_err(|_| "cannot read partition table")?;
    let shared = SharedDisk::new(disk);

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

/// До init_filesystem реестра DiskManager ещё нет. Получаем размеры из
/// драйверов и переводим логические блоки в 512-байтные единицы ровно раз.
fn candidate_windows(scan: bool, cancel: bool) -> Result<Vec<Window>, &'static str> {
    use crate::drivers::{ahci, ide, nvme, usb::storage};

    let mut disks: Vec<(Box<dyn DiskIo>, u64)> = Vec::new();
    for (index, info) in storage::disks().iter().enumerate() {
        let disk = storage::open(index).ok_or("USB disk disappeared")?;
        disks.push((disk, info.sectors));
    }
    if let Some((blocks, size)) = nvme::disk_info() {
        let disk = nvme::create_disk().ok_or("NVMe disk disappeared")?;
        disks.push((disk, blocks.saturating_mul(size as u64 / 512)));
    }
    for port in ahci::active_ports() {
        let info = ahci::cached_disk_info(port).ok_or("unknown SATA disk geometry")?;
        let disk = ahci::AhciDisk::with_sector_size(port, info.sector_size);
        let sectors = info
            .total_sectors
            .saturating_mul(info.sector_size as u64 / 512);
        disks.push((Box::new(disk), sectors));
    }
    // Обе реализации всегда только для чтения, нужны лишь для `log scan`.
    if scan {
        for port in ahci::atapi_ports() {
            if let Some(disk) = ahci::AtapiDisk::new(port) {
                let sectors = disk.sectors_512();
                disks.push((Box::new(disk), sectors));
            }
        }
        for (index, info) in ide::disks().iter().enumerate() {
            if let Some(disk) = ide::open(index) {
                disks.push((disk, info.sectors));
            }
        }
    }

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
fn prepare(mut fs: Fat32Fs, file: &str, shell: bool) -> Option<Sink> {
    let mut entry = match fs.lookup(file) {
        Ok(value) => value,
        Err(_) => return None,
    };
    if entry.is_none() {
        // Файла нет (например, раздел отформатирован вручную) — создаём.
        FileSystem::create(&mut fs, file).ok()?;
        entry = fs.lookup(file).ok().flatten();
    }
    let (start, _size, slot) = entry?;

    let limit = if shell {
        MAX_SHELL_BYTES
    } else {
        MAX_BOOT_BYTES
    };
    let clusters = fs.clusters(start).ok()?;
    let capacity = if clusters.is_empty() {
        // Цепочка пустая — кластеры будут выделяться по мере записи.
        limit
    } else {
        (clusters.len() as u64 * fs.cluster_size() as u64).min(limit)
    };

    Some(Sink {
        fs,
        slot,
        start_cluster: start,
        capacity,
        written: 0,
        cursor: if shell {
            session_first_cursor()
        } else {
            first_cursor()
        },
        shell,
        write_failures: 0,
    })
}

/// При hotplug реестр заменяет Arc всех USB-дисков. Снимок позволяет
/// обнаружить и замену диска с тем же номером, без I/O под локом реестра.
fn usb_snapshot() -> Vec<SharedDisk> {
    crate::fs::get_disk_manager()
        .lock()
        .entries()
        .iter()
        .filter(|e| e.driver == "usb" && e.kind == "disk")
        .map(|e| e.disk.clone())
        .collect()
}

pub(super) fn block_devices_registered() {
    if is_attached() {
        let disks = usb_snapshot();
        if let Some(active) = ATTACHED.lock().as_mut() {
            active.usb_disks = disks;
        }
    }
}

fn topology_changed(active: &Attached) -> bool {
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
        flush(false);
        return is_attached();
    }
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
            flush(false);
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
    let boot_fs = window.open_selected(id)?;
    let shell_fs = window.open_selected(id)?;
    let boot = prepare(boot_fs, LOG_FILE, false).ok_or("cannot prepare /VIBRA.LOG")?;
    let shell = prepare(shell_fs, SHELL_FILE, true);
    Ok(Attached {
        id,
        boot,
        shell,
        usb_disks: usb_snapshot(),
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
        let fs = match Fat32Fs::new(window.open()) {
            Ok(fs) => fs,
            Err(error) => {
                lines.push(format!("  [{}] not FAT32 ({:?})", index, error));
                continue;
            }
        };
        let label = String::from_utf8_lossy(&fs.label()).trim().to_string();
        let id = match window.volume(&fs) {
            Ok(Some(volume)) => volume.id.to_string(),
            _ => String::from("unavailable"),
        };
        let size = |name| match fs.lookup(name) {
            Ok(Some((_, size, _))) => format!("{} B", size),
            Ok(None) => String::from("-"),
            Err(_) => String::from("error"),
        };
        lines.push(format!(
            "  [{}] label=\"{}\" {} id={} VIBRA.LOG={} SHELL.LOG={}",
            index,
            label,
            if fs.device_is_read_only() { "ro" } else { "rw" },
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
            active.boot.written,
            active.boot.capacity / 1024
        ));
        if let Some(shell) = &active.shell {
            lines.push(format!(
                "shell log: {} written, {} KiB capacity",
                shell.written,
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

/// Одна порция на журнал. Пока выполняется I/O, приёмник принадлежит
/// вызывающему, а не спинлоку. При панике не ищем новый том.
pub fn flush(panic: bool) {
    let Some(mut guard) = ATTACHED.try_lock() else {
        return;
    };
    let active = guard.take();
    drop(guard);
    let Some(mut active) = active else {
        if !panic && super::boot_finished() && policy().enabled() {
            let now = crate::timer::uptime_ms() as usize;
            if now.saturating_sub(LAST_ATTACH_MS.load(Ordering::Relaxed)) >= IDLE_RETRY_MS {
                try_attach(false);
            }
        }
        return;
    };
    // Во время boot реестр только заполняется, hotplug запускается в shell.
    if super::boot_finished() && topology_changed(&active) {
        if !panic {
            report_missing("USB disks changed; rechecking VIBRALOG");
        }
        return;
    }
    if !flush_sink(&mut active.boot, &mut active.buffer[..], panic) {
        if !panic {
            report_missing("VIBRA.LOG: disk writes keep failing, log sink disabled");
        }
        return;
    }
    if let Some(shell) = active.shell.as_mut() {
        if !flush_sink(shell, &mut active.buffer[..], panic) {
            active.shell = None;
            if !panic {
                println!("[LOG] SHELL.LOG: disk writes keep failing, log sink disabled");
            }
        }
    }
    *ATTACHED.lock() = Some(active);
}

fn flush_sink(sink: &mut Sink, buffer: &mut [u8], panic: bool) -> bool {
    if sink.fs.device_is_read_only() {
        return false;
    }
    let (ok, _) = write_pending(sink, buffer, panic);
    if ok {
        sink.write_failures = 0;
    } else {
        sink.write_failures += 1;
    }
    sink.write_failures < MAX_WRITE_FAILURES
}

/// Возвращает (успех, возможен остаток). Остаток заберёт следующий checkpoint.
fn write_pending(sink: &mut Sink, buffer: &mut [u8], panic: bool) -> (bool, bool) {
    let (first, read): (usize, fn(usize, &mut [u8]) -> (usize, usize)) = if sink.shell {
        (session_first_cursor(), session_read_chunk)
    } else {
        (first_cursor(), read_chunk)
    };

    // Кольцо успело перезаписать непрочитанное — фиксируем пропуск.
    if sink.cursor < first {
        let marker = format!(
            "\n[LOG] {} byte(s) dropped: ring buffer overflowed\n",
            first - sink.cursor
        );
        let _ = write_bytes(sink, marker.as_bytes());
        sink.cursor = first;
    }

    loop {
        let (count, next) = read(sink.cursor, buffer);
        if count == 0 {
            // Кольцо пусто — работы больше нет.
            return (true, false);
        }
        if !write_bytes(sink, &buffer[..count]) {
            return (false, true);
        }
        sink.cursor = next;
        // При панике пишем максимум одну порцию: время ограничено.
        // В обычном режиме — тоже одну, остальное заберёт следующий вызов.
        if panic || count > 0 {
            return (true, true);
        }
    }
}

/// Записывает порцию лога; `false` — запись прекращена (переполнение/ошибка).
fn write_bytes(sink: &mut Sink, data: &[u8]) -> bool {
    if data.is_empty() {
        return true;
    }

    if sink.written + data.len() as u64 > sink.capacity {
        let marker = b"\n[LOG] log file is full; output truncated\n";
        if sink.written + marker.len() as u64 <= sink.capacity
            && sink
                .fs
                .write_at(&mut sink.start_cluster, sink.written, marker)
                .is_ok()
        {
            sink.written += marker.len() as u64;
            let _ = sink
                .fs
                .publish_size(&sink.slot, sink.start_cluster, sink.written as u32);
        }
        return false;
    }

    match sink
        .fs
        .write_at(&mut sink.start_cluster, sink.written, data)
    {
        Ok(_) => {
            sink.written += data.len() as u64;
            // Размер публикуем ПОСЛЕ данных (см. комментарий в шапке).
            let _ = sink
                .fs
                .publish_size(&sink.slot, sink.start_cluster, sink.written as u32);
            true
        }
        Err(_) => false,
    }
}

/// Сколько байт boot-лога записано в файл.
pub fn written() -> u64 {
    ATTACHED.lock().as_ref().map_or(0, |a| a.boot.written)
}

/// Сколько байт журнала shell записано в файл.
pub fn shell_written() -> u64 {
    ATTACHED
        .lock()
        .as_ref()
        .and_then(|a| a.shell.as_ref())
        .map_or(0, |s| s.written)
}

/// Подключён ли приёмник.
pub fn is_attached() -> bool {
    ATTACHED.lock().is_some()
}

/// Подключён ли приёмник журнала shell.
pub fn is_shell_attached() -> bool {
    ATTACHED.lock().as_ref().is_some_and(|a| a.shell.is_some())
}
