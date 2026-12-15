//! Политика записи журналов. Не зависит от Limine, драйверов и VFS.

use core::fmt;

pub const VOLUME_LABEL: [u8; 11] = *b"VIBRALOG   ";

/// FAT32 Volume ID из расширенного BPB, в формате UUID утилиты blkid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FatId(u32);

impl FatId {
    fn parse(text: &str) -> Option<Self> {
        let (hi, lo) = text.split_once('-')?;
        if hi.len() != 4
            || lo.len() != 4
            || !hi.bytes().chain(lo.bytes()).all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let hi = u32::from_str_radix(hi, 16).ok()?;
        let lo = u32::from_str_radix(lo, 16).ok()?;
        Some(Self((hi << 16) | lo))
    }
}

impl fmt::Display for FatId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04X}-{:04X}", self.0 >> 16, self.0 & 0xffff)
    }
}

/// Описание тома после проверки геометрии драйвером FAT32.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Volume {
    pub label: [u8; 11],
    pub id: FatId,
    pub read_only: bool,
}

impl Volume {
    pub fn from_bpb(bpb: &[u8; 512], read_only: bool) -> Option<Self> {
        // Только при сигнатуре 0x29 расширенный BPB содержит и ID, и метку.
        if bpb[510..] != [0x55, 0xaa] || bpb[66] != 0x29 {
            return None;
        }
        Some(Self {
            label: bpb[71..82].try_into().ok()?,
            id: FatId(u32::from_le_bytes(bpb[67..71].try_into().ok()?)),
            read_only,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Policy {
    Ram,
    Invalid,
    VibraLog(Option<FatId>),
}

impl Policy {
    /// Разрешение и необязательный идентификатор задаются одним токеном.
    /// Ошибка в ID или повтор `log` никогда не расширяют разрешение.
    pub fn parse(cmdline: &str) -> Self {
        let mut args = cmdline
            .split_ascii_whitespace()
            .filter(|s| *s == "log" || s.starts_with("log="));
        let arg = args.next();
        if args.next().is_some() {
            return Self::Invalid;
        }
        match arg {
            None | Some("log=ram") => Self::Ram,
            Some("log=vibralog") => Self::VibraLog(None),
            Some(arg) => match arg.strip_prefix("log=vibralog:").and_then(FatId::parse) {
                Some(id) => Self::VibraLog(Some(id)),
                None => Self::Invalid,
            },
        }
    }

    pub fn enabled(self) -> bool {
        matches!(self, Self::VibraLog(_))
    }

    /// Выбор без записи. Вход — результаты RO-проб всех окон, `None` для
    /// других ФС. Ошибка чтения не позволяет доказать уникальность тома.
    pub fn select(
        self,
        probes: impl IntoIterator<Item = Result<Option<Volume>, &'static str>>,
    ) -> Result<(usize, FatId), &'static str> {
        let Self::VibraLog(id) = self else {
            return Err("disk logging disabled");
        };
        let mut selected = None;
        let mut missing = "no matching FAT32 VIBRALOG volume";
        for (index, probe) in probes.into_iter().enumerate() {
            let Some(volume) = probe? else { continue };
            if volume.label != VOLUME_LABEL || id.is_some_and(|id| id != volume.id) {
                continue;
            }
            if volume.read_only {
                missing = "VIBRALOG is read-only";
                continue;
            }
            if selected.is_some() {
                return Err("ambiguous VIBRALOG volumes");
            }
            selected = Some((index, volume.id));
        }
        selected.ok_or(missing)
    }
}

impl fmt::Display for Policy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ram => f.write_str("log=ram"),
            Self::Invalid => f.write_str("log=ram (invalid or repeated log option)"),
            Self::VibraLog(None) => f.write_str("log=vibralog"),
            Self::VibraLog(Some(id)) => write!(f, "log=vibralog:{id}"),
        }
    }
}
