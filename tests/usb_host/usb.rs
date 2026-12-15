#[path = "../../kernel/src/drivers/usb/ehci.rs"]
pub mod ehci;
#[path = "../../kernel/src/drivers/usb/storage.rs"]
pub mod storage;
#[path = "../../kernel/src/drivers/usb/xhci.rs"]
pub mod xhci;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UsbHost { Xhci, Ehci }

pub(super) fn next_connection() -> u64 { unreachable!() }
pub fn storage_devices() -> Vec<xhci::StorageInfo> { unreachable!() }
pub fn bulk(_: UsbHost, _: usize, _: u8, _: u64, dir_in: bool, data: &mut [u8]) -> Result<usize, xhci::UsbError> {
    BOT.with(|state| state.borrow_mut().as_mut().unwrap().transfer(dir_in, data))
}
pub fn resolve_stall(_: UsbHost, _: usize, _: u8, _: u64) -> Result<(), xhci::UsbError> {
    unreachable!()
}

pub mod hid {
    pub fn handle_boot_report(_: &[u8]) {}
}

thread_local! { pub static BOT: std::cell::RefCell<Option<BotModel>> = const { std::cell::RefCell::new(None) }; }

#[derive(Default)]
pub struct BotModel {
    pub last_lba: u32,
    pub attention_on: Option<u8>,
    pub sense: Option<[u8; 3]>,
    pub commands: Vec<u8>,
    pub no_memory_stage: Option<usize>, // CBW=0, data=1, CSW=2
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
                if dir_in {
                    data.fill(0);
                    match op {
                        0x03 => {
                            data[0] = 0x72;
                            data[1..4].copy_from_slice(&self.sense.unwrap_or([6, 0x28, 0]));
                        }
                        0x25 => {
                            data[..4].copy_from_slice(&self.last_lba.to_be_bytes());
                            data[4..8].copy_from_slice(&512u32.to_be_bytes());
                        }
                        _ => {}
                    }
                }
                self.pending = Some((op, tag, len, false, fail));
            } else {
                assert!(dir_in);
                assert_eq!(data.len(), 13);
                data.fill(0);
                data[..4].copy_from_slice(b"USBS");
                data[4..8].copy_from_slice(&tag);
                if fail {
                    data[8..12].copy_from_slice(&(len as u32).to_le_bytes());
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
            let fail = self.attention_on == Some(op);
            if fail { self.attention_on = None; }
            self.pending = Some((op, data[4..8].try_into().unwrap(), len, len != 0, fail));
            self.commands.push(op);
        }
        Ok(data.len())
    }
}
