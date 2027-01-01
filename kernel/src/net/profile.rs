// Validated network settings shared by the installer, shell and DHCP client.
use core::{fmt, net::Ipv4Addr};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Profile {
    #[default]
    Default,
    Dhcp,
    Static(StaticIp),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StaticIp {
    address: Ipv4Addr,
    prefix: u8,
    router: Ipv4Addr,
}

pub fn unicast(ip: [u8; 4]) -> bool {
    !matches!(ip[0], 0 | 127 | 224..=255)
}

pub fn valid_route(ip: [u8; 4], mask: [u8; 4], router: [u8; 4]) -> bool {
    let m = u32::from_be_bytes(mask);
    let a = u32::from_be_bytes(ip);
    let b = u32::from_be_bytes(router);
    (1..=30).contains(&m.leading_ones())
        && m.leading_ones() + m.trailing_zeros() == 32
        && unicast(ip)
        && unicast(router)
        && a != b
        && (a ^ b) & m == 0
        && [a, b].iter().all(|v| v & !m != 0 && v & !m != !m)
}

impl StaticIp {
    pub fn parts(self) -> ([u8; 4], [u8; 4], [u8; 4]) {
        let mask = (u32::MAX << (32 - self.prefix)).to_be_bytes();
        (self.address.octets(), mask, self.router.octets())
    }
}

impl Profile {
    pub fn parse(words: &[&str]) -> Option<Self> {
        match words {
            ["default"] => Some(Self::Default),
            ["dhcp"] => Some(Self::Dhcp),
            ["static", cidr, gateway] => {
                let (addr, bits) = cidr.split_once('/')?;
                let prefix = bits.parse::<u8>().ok()?;
                if !(1..=30).contains(&prefix) {
                    return None;
                }
                let ip = StaticIp {
                    address: addr.parse().ok()?,
                    prefix,
                    router: gateway.parse().ok()?,
                };
                let (addr, mask, router) = ip.parts();
                valid_route(addr, mask, router).then_some(Self::Static(ip))
            }
            _ => None,
        }
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Default => f.write_str("default"),
            Self::Dhcp => f.write_str("dhcp"),
            Self::Static(ip) => write!(f, "static {}/{} {}", ip.address, ip.prefix, ip.router),
        }
    }
}
