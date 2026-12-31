//! One-screen field report for machines without a serial console.
use crate::{
    drivers::usb,
    framebuffer::Console,
    fs::{self, FileSystem, FsError},
};
use alloc::{format, vec, vec::Vec};

// Deliberately not a multiple of a sector, cluster or command buffer.
const PROBE_SIZE: usize = 256 * 1024 + 3;

enum ProbeError {
    Fs(FsError),
    Size(usize),
    Mismatch { expected: u8, actual: u8 },
}

impl From<FsError> for ProbeError {
    fn from(error: FsError) -> Self {
        Self::Fs(error)
    }
}

impl core::fmt::Display for ProbeError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Fs(e) => write!(f, "{e}"),
            Self::Size(n) => write!(f, "size {n}, expected {PROBE_SIZE}"),
            Self::Mismatch { expected, actual } => {
                write!(f, "mismatch expected={expected:02x} got={actual:02x}")
            }
        }
    }
}

fn verify(entry: &fs::disk_manager::DiskEntry, offset: &mut usize) -> Result<(), ProbeError> {
    // A private read-only window. No VFS mount, RW admission, cache flush or
    // fallback to a disk selected by name after a reconnect.
    let mut volume = fs::Fat32Fs::new(entry.open(false)?)?;
    volume.mount()?;
    let mut file = volume.open("/PROBE.BIN")?;
    if file.size() != PROBE_SIZE {
        return Err(ProbeError::Size(file.size()));
    }
    let mut buffer = vec![0u8; 16384];
    while *offset < PROBE_SIZE {
        if crate::poll_cancel() {
            return Err(FsError::Cancelled.into());
        }
        let count = file.read(&mut buffer)?;
        if count == 0 || count > PROBE_SIZE - *offset {
            return Err(FsError::IoError.into());
        }
        for &b in &buffer[..count] {
            let pos = *offset;
            let expected = ((pos * 29) ^ (pos >> 8) ^ (pos >> 16) ^ 0xa5) as u8;
            if b != expected {
                return Err(ProbeError::Mismatch {
                    expected,
                    actual: b,
                });
            }
            *offset += 1;
        }
    }
    if file.read(&mut buffer)? != 0 {
        return Err(FsError::IoError.into());
    }
    Ok(file.close()?)
}

pub fn run(console: &mut Console) {
    let k = crate::keyboard::status();
    console.print(&format!(
        "Vibra {} {} {}   {} {}ms   {}\n",
        crate::version::KERNEL_VERSION,
        crate::version::GIT_COMMIT,
        crate::version::GIT_STATE,
        crate::timer::current_source().name(),
        crate::timer::uptime_ms(),
        crate::boot_log::usb::policy()
    ));
    console.print(&format!(
        "PS/2 IRQ1={} dropped={}   xHCI={} EHCI={}\n",
        k.irq_count,
        k.dropped,
        usb::xhci::controller_count(),
        usb::ehci::controller_count()
    ));
    for port in usb::xhci::ports().into_iter().filter(|p| p.connected) {
        let dev = match port.device {
            Some((vendor, product, kind)) => format!("{vendor:04x}:{product:04x} {kind}"),
            None => format!("not enumerated PORTSC={:08x}", port.portsc),
        };
        console.print(&format!(
            "xHCI {}.{} {} {dev}\n",
            port.controller,
            port.port,
            usb::xhci::speed_name(port.speed)
        ));
    }
    for (index, fault) in usb::xhci::command_faults() {
        console.print(&format!("xHCI {index} {fault}\n"));
    }
    for d in usb::storage::disks() {
        let name = fs::get_disk_manager()
            .lock()
            .usb_disk_name(d.connection)
            .map(alloc::string::String::from);
        console.print(&format!(
            "USB #{} {} {} MiB CACHE {}\n",
            d.connection,
            name.as_deref().unwrap_or("unregistered"),
            d.size_mb(),
            d.flush_status()
        ));
    }
    let entries: Vec<_> = fs::get_disk_manager()
        .lock()
        .entries()
        .iter()
        .filter(|d| {
            d.kind == "disk"
                || (d.driver == "usb"
                    && d.kind == "partition"
                    && d.fs_type == "fat32"
                    && d.label == "VIBRA-CHECK")
        })
        .cloned()
        .collect();
    for d in entries
        .iter()
        .filter(|d| d.kind == "disk" && d.driver != "usb")
    {
        console.print(&format!(
            "{} {} {} MiB sector={}\n",
            d.driver,
            d.name,
            d.size_mb(),
            d.sector_size
        ));
    }
    super::net::diagnostic(console);
    let mut candidates = entries.iter().filter(|d| d.kind == "partition");
    let before = fs::disk::io_stats().1;
    let report = match (candidates.next(), candidates.next()) {
        (None, _) => format!("SKIP no USB FAT32 VIBRA-CHECK"),
        (_, Some(_)) => format!("SKIP ambiguous USB FAT32 VIBRA-CHECK"),
        (Some(entry), None) => {
            let mut offset = 0;
            match verify(entry, &mut offset) {
                Ok(()) => format!("PASS {} bytes {} FAT32 ro", offset, entry.name),
                Err(e) => format!("FAIL {} offset={} {e}", entry.name, offset),
            }
        }
    };
    let written = fs::disk::io_stats().1.wrapping_sub(before);
    let line = format!("PROBE {report} write_delta={written}");
    console.print(&line);
    console.put_char('\n');
    crate::serial::debugcon_println(format_args!("[FIELD] {line}"));
}
