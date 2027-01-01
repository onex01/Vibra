//! Streaming inspection of Intel TLV containers. No firmware execution.
use core::fmt;
const HEADER: usize = 88;
const MAX_FILE: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Io,
    Cancelled,
    Size,
    Header,
    Truncated,
    Length,
    Sections,
    RecordLimit,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub version: u32,
    pub build: u32,
    pub bytes: usize,
    pub records: u32,
    pub runtime_sections: u32,
    pub init_sections: u32,
    pub section_bytes: usize,
}
impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "TLV structure OK version={:08x} API={} build={} bytes={} records={} runtime={} init={} section_bytes={}",
            self.version, (self.version >> 8) & 255, self.build, self.bytes,
            self.records, self.runtime_sections, self.init_sections, self.section_bytes)
    }
}
fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes(b[..4].try_into().unwrap())
}

pub fn inspect(
    size: usize,
    mut read: impl FnMut(&mut [u8]) -> Result<usize, Error>,
) -> Result<Summary, Error> {
    if !(HEADER..=MAX_FILE).contains(&size) {
        return Err(Error::Size);
    }
    fn exact(
        read: &mut impl FnMut(&mut [u8]) -> Result<usize, Error>,
        mut buf: &mut [u8],
    ) -> Result<(), Error> {
        while !buf.is_empty() {
            let n = read(buf)?;
            if n == 0 || n > buf.len() {
                return Err(Error::Truncated);
            }
            buf = &mut buf[n..];
        }
        Ok(())
    }
    let mut header = [0; HEADER];
    exact(&mut read, &mut header)?;
    if le32(&header) != 0 || le32(&header[4..]) != 0x0a4c5749 {
        return Err(Error::Header);
    }
    let mut result = Summary {
        version: le32(&header[72..]),
        build: le32(&header[76..]),
        bytes: size,
        records: 0,
        runtime_sections: 0,
        init_sections: 0,
        section_bytes: 0,
    };
    let mut remaining = size - HEADER;
    let mut scratch = [0; 4096];
    while remaining != 0 {
        if remaining < 8 {
            return Err(Error::Truncated);
        }
        let mut tlv = [0; 8];
        exact(&mut read, &mut tlv)?;
        remaining -= 8;
        let kind = le32(&tlv);
        let len = le32(&tlv[4..]) as usize;
        let padded = len.checked_add(3).ok_or(Error::Length)? & !3;
        if padded > remaining {
            return Err(Error::Truncated);
        }
        result.records += 1;
        if result.records > 8192 {
            return Err(Error::RecordLimit);
        }
        let section = matches!(kind, 19..=21 | 24..=26 | 34);
        if section && len < 4 {
            return Err(Error::Length);
        }
        if kind == 18 && (len == 0 || len % 4 != 0) {
            return Err(Error::Length);
        }
        let mut left = padded;
        if section {
            let mut address = [0; 4];
            exact(&mut read, &mut address)?;
            left -= 4;
            let offset = le32(&address);
            if matches!(offset, 0xffffcccc | 0xaaaabbbb) {
                if len != 4 {
                    return Err(Error::Length);
                }
            } else {
                if len == 4 || offset.checked_add((len - 4) as u32).is_none() {
                    return Err(Error::Length);
                }
                match kind {
                    19 | 24 => result.runtime_sections += 1,
                    20 | 25 => result.init_sections += 1,
                    _ => {}
                }
                result.section_bytes += len - 4;
            }
        }
        while left != 0 {
            let n = left.min(scratch.len());
            exact(&mut read, &mut scratch[..n])?;
            left -= n;
        }
        remaining -= padded;
    }
    let mut extra = [0];
    if read(&mut extra)? != 0 {
        return Err(Error::Length);
    }
    if result.runtime_sections == 0 || result.init_sections == 0 {
        return Err(Error::Sections);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::{vec, vec::Vec};
    fn fixture() -> Vec<u8> {
        let mut v = vec![0; HEADER];
        v[4..8].copy_from_slice(&0x0a4c5749u32.to_le_bytes());
        v[72..76].copy_from_slice(&0x011d0011u32.to_le_bytes());
        for kind in [19u32, 20] {
            v.extend_from_slice(&kind.to_le_bytes());
            v.extend_from_slice(&5u32.to_le_bytes());
            v.extend_from_slice(&0x800000u32.to_le_bytes());
            v.extend_from_slice(&[42, 0, 0, 0]);
        }
        v
    }
    fn check(v: &[u8], size: usize, chunk: usize) -> Result<Summary, Error> {
        let mut pos = 0;
        inspect(size, |out| {
            let n = out.len().min(chunk).min(v.len() - pos);
            out[..n].copy_from_slice(&v[pos..pos + n]);
            pos += n;
            Ok(n)
        })
    }
    #[test]
    fn partial_reads_work_at_all_header_and_payload_boundaries() {
        let v = fixture();
        for chunk in 1..=v.len() {
            let s = check(&v, v.len(), chunk).unwrap();
            assert_eq!(
                (
                    s.runtime_sections,
                    s.init_sections,
                    s.records,
                    s.section_bytes
                ),
                (1, 1, 2, 2)
            );
        }
    }
    #[test]
    fn truncated_firmware_is_rejected_at_every_byte() {
        let v = fixture();
        for i in 0..v.len() {
            assert!(check(&v[..i], v.len(), 7).is_err());
        }
        assert_eq!(check(&v, v.len() - 1, 7), Err(Error::Truncated));
    }
    #[test]
    fn malformed_lengths_magic_missing_images_and_extra_bytes_are_rejected() {
        let original = fixture();
        let mut v = original.clone();
        v[4] ^= 1;
        assert_eq!(check(&v, v.len(), 3), Err(Error::Header));
        let mut v = original.clone();
        v[92..96].copy_from_slice(&u32::MAX.to_le_bytes());
        assert_eq!(check(&v, v.len(), 3), Err(Error::Truncated));
        let mut v = original.clone();
        v[96..100].copy_from_slice(&0xfffffffeu32.to_le_bytes());
        assert!(check(&v, v.len(), 3).is_ok());
        v[96..100].copy_from_slice(&0xffffffffu32.to_le_bytes());
        assert_eq!(check(&v, v.len(), 3), Err(Error::Length));
        let v = &original[..104];
        assert_eq!(check(v, v.len(), 3), Err(Error::Sections));
        let mut v = original.clone();
        v.push(0);
        assert_eq!(check(&v, original.len(), 3), Err(Error::Length));
        assert_eq!(inspect(MAX_FILE + 1, |_| panic!()), Err(Error::Size));
    }
    #[test]
    fn cancelled_and_failed_reads_are_preserved() {
        assert_eq!(
            inspect(HEADER, |_| Err(Error::Cancelled)),
            Err(Error::Cancelled)
        );
        assert_eq!(inspect(HEADER, |_| Err(Error::Io)), Err(Error::Io));
        assert_eq!(inspect(HEADER, |b| Ok(b.len() + 1)), Err(Error::Truncated));
    }
    #[test]
    fn unknown_records_are_skipped_but_record_count_is_bounded() {
        let mut v = fixture();
        v.extend_from_slice(&[0xef, 0xbe, 0xad, 0xde, 3, 0, 0, 0, 1, 2, 3, 0]);
        assert_eq!(check(&v, v.len(), 1).unwrap().records, 3);
        for _ in 0..8192 {
            v.extend_from_slice(&[0xef, 0xbe, 0xad, 0xde, 0, 0, 0, 0]);
        }
        assert_eq!(check(&v, v.len(), 13), Err(Error::RecordLimit));
    }
    #[test]
    fn separators_are_not_counted_as_payload_sections() {
        let mut v = fixture();
        v.extend_from_slice(&[19, 0, 0, 0, 4, 0, 0, 0]);
        v.extend_from_slice(&0xffffccccu32.to_le_bytes());
        assert_eq!(check(&v, v.len(), 1).unwrap().runtime_sections, 1);
        v.extend_from_slice(&[18, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(check(&v, v.len(), 1), Err(Error::Length));
    }
}
