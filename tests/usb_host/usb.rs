#[path = "../../kernel/src/drivers/usb/controllers.rs"]
mod controllers;
#[path = "../../kernel/src/drivers/usb/ehci.rs"]
pub mod ehci;
#[path = "../../kernel/src/drivers/usb/storage.rs"]
pub mod storage;
#[path = "../../kernel/src/drivers/usb/xhci.rs"]
pub mod xhci;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbHost { Xhci, Ehci }

pub(super) fn next_connection() -> u64 { unreachable!() }
pub fn storage_devices() -> Option<Vec<xhci::StorageInfo>> { unreachable!() }
pub fn bulk(_: UsbHost, _: usize, _: u8, _: u64, dir_in: bool, data: &mut [u8], wait: storage::BulkWait) -> Result<usize, xhci::UsbError> {
    BOT.with(|state| {
        let mut state = state.borrow_mut();
        let model = state.as_mut().unwrap();
        let cache_status = matches!(model.pending, Some((0x35 | 0x91, _, _, false, _)));
        assert_eq!(wait == storage::BulkWait::CacheStatus, cache_status);
        model.transfer(dir_in, data)
    })
}
pub fn resolve_stall(_: UsbHost, _: usize, _: u8, _: u64) -> Result<(), xhci::UsbError> {
    BOT.with(|state| {
        let mut state = state.borrow_mut();
        let model = state.as_mut().unwrap();
        assert!(model.timeout_awaiting_reset);
        model.timeout_awaiting_reset = false;
        model.pending = None;
        model.resets += 1;
        if model.fail_reset { Err(xhci::UsbError::Timeout) } else { Ok(()) }
    })
}

pub mod hid {
    pub fn handle_boot_report(_: &[u8]) {}
}

thread_local! { pub static BOT: std::cell::RefCell<Option<BotModel>> = const { std::cell::RefCell::new(None) }; }

#[derive(Default)]
pub struct BotModel {
    pub last_lba: u32,
    pub capacity16: Option<(u64, u32)>,
    pub wide_io: Vec<(u8, u64, u32)>,
    pub attention_on: Option<u8>,
    pub sense: Option<[u8; 3]>,
    pub deferred_sense: bool,
    pub sense_reply: Option<Vec<u8>>,
    pub commands: Vec<u8>,
    pub cache_commands: Vec<[u8; 10]>,
    pub reject_cache_10: bool,
    pub reject_ranged_cache: bool,
    pub reject_cache_16: bool,
    pub cache_16_sense: Option<[u8; 3]>,
    pub no_memory_stage: Option<usize>, // CBW=0, data=1, CSW=2
    pub timeout_on_csw: Option<u8>,
    pub fail_reset: bool,
    pub resets: usize,
    timeout_awaiting_reset: bool,
    pending: Option<(u8, [u8; 4], usize, bool, bool)>,
}

impl BotModel {
    fn transfer(&mut self, dir_in: bool, data: &mut [u8]) -> Result<usize, xhci::UsbError> {
        let stage = self.pending.map_or(0, |(_, _, _, data_pending, _)| if data_pending { 1 } else { 2 });
        if self.no_memory_stage == Some(stage) {
            self.no_memory_stage = None;
            return Err(xhci::UsbError::NoMemory);
        }
        if let Some((op, tag, len, data_pending, fail)) = self.pending {
            if data_pending {
                assert_eq!(len, data.len());
                let mut transferred = len;
                if dir_in {
                    data.fill(0);
                    match op {
                        0x03 => {
                            if let Some(reply) = &self.sense_reply {
                                transferred = reply.len();
                                data[..transferred].copy_from_slice(reply);
                            } else {
                                data[0] = if self.deferred_sense { 0x73 } else { 0x72 };
                                data[1..4].copy_from_slice(&self.sense.unwrap_or([6, 0x28, 0]));
                            }
                        }
                        0x9e => {
                            let (last, size) = self.capacity16.unwrap_or_default();
                            data[..8].copy_from_slice(&last.to_be_bytes());
                            data[8..12].copy_from_slice(&size.to_be_bytes());
                        }
                        0x25 => {
                            data[..4].copy_from_slice(&self.last_lba.to_be_bytes());
                            data[4..8].copy_from_slice(&512u32.to_be_bytes());
                        }
                        _ => {}
                    }
                }
                self.pending = Some((op, tag, len - transferred, false, fail));
                return Ok(transferred);
            } else {
                assert!(dir_in);
                assert_eq!(data.len(), 13);
                if self.timeout_on_csw == Some(op) {
                    self.timeout_on_csw = None;
                    self.timeout_awaiting_reset = true;
                    return Err(xhci::UsbError::Timeout);
                }
                data.fill(0);
                data[..4].copy_from_slice(b"USBS");
                data[4..8].copy_from_slice(&tag);
                data[8..12].copy_from_slice(&(len as u32).to_le_bytes());
                if fail {
                    data[12] = 1;
                }
                self.pending = None;
            }
        } else {
            assert!(!dir_in);
            assert_eq!(data.len(), 31);
            assert_eq!(&data[..4], b"USBC");
            let op = data[15];
            let len = u32::from_le_bytes(data[8..12].try_into().unwrap()) as usize;
            let injected_check = self.attention_on == Some(op);
            if injected_check { self.attention_on = None; }
            let mut fail = injected_check;
            self.commands.push(op);
            if op == 0x9e {
                assert_eq!(data[14], 16);
                assert_eq!(data[16], 0x10);
                assert_eq!(&data[25..29], &32u32.to_be_bytes());
                assert_eq!(len, 32);
            }
            if matches!(op, 0x88 | 0x8a) {
                assert_eq!(data[14], 16);
                let lba = u64::from_be_bytes(data[17..25].try_into().unwrap());
                let count = u32::from_be_bytes(data[25..29].try_into().unwrap());
                assert_eq!(len, count as usize * 512);
                assert_eq!(data[12], if op == 0x88 { 0x80 } else { 0 });
                self.wide_io.push((op, lba, count));
            }
            if op == 0x35 {
                self.cache_commands.push(data[15..25].try_into().unwrap());
                if self.reject_cache_10
                    || (self.reject_ranged_cache && (data[17..21] != [0; 4] || data[22..24] != [0; 2]))
                {
                    self.sense = Some([5, 0x24, 0]); // INVALID FIELD IN CDB
                    fail = true;
                }
            }
            if op == 0x91 {
                assert_eq!(data[14], 16); // bCBWCBLength
                assert_eq!(data[16..31], [0; 15]); // whole LUN, no IMMED or range
                assert_eq!(len, 0);
                fail |= self.reject_cache_16;
                if self.reject_cache_16 { self.sense = Some(self.cache_16_sense.unwrap_or([5, 0x20, 0])); }
            }
            self.pending = Some((op, data[4..8].try_into().unwrap(), len, len != 0, fail));
        }
        Ok(data.len())
    }
}
