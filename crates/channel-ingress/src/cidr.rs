//! Optional Telegram IP allow-list (`INGRESS_TRUSTED_CIDRS`). Empty means off: the ingress is normally reached
//! through Cloudflare, where the socket peer is the tunnel/proxy and not Telegram, so the list is only enforced when
//! an operator configures it deliberately (for example on a direct path with no proxy in front).
//!
//! The parser takes comma- or whitespace-separated CIDRs (`203.0.113.0/24`, `2001:db8::/32`); a bare address is a
//! single-host range (`/32` or `/128`). No external dependency: prefix masking is a few lines.
use std::net::IpAddr;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedCidrs {
    nets: Vec<Cidr>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Cidr {
    net: IpAddr,
    prefix: u8,
}

impl TrustedCidrs {
    /// Parse a comma/whitespace-separated CIDR list. An empty string is the disabled list (allows everything when
    /// checked through [`TrustedCidrs::allows`]).
    pub fn parse(input: &str) -> Result<Self, String> {
        let mut nets = Vec::new();
        for tok in input
            .split(|c: char| c == ',' || c.is_whitespace())
            .filter(|t| !t.is_empty())
        {
            nets.push(Cidr::parse(tok)?);
        }
        Ok(Self { nets })
    }

    /// True when no CIDR is configured (the allow-list is off).
    pub fn is_empty(&self) -> bool {
        self.nets.is_empty()
    }

    /// True when the list is empty (off) or `ip` falls in one of its ranges.
    pub fn allows(&self, ip: IpAddr) -> bool {
        self.nets.is_empty() || self.nets.iter().any(|n| n.contains(ip))
    }
}

impl Cidr {
    fn parse(tok: &str) -> Result<Self, String> {
        let (addr, prefix) = match tok.split_once('/') {
            Some((a, p)) => (a, Some(p)),
            None => (tok, None),
        };
        let net: IpAddr = addr
            .parse()
            .map_err(|_| format!("invalid IP address in CIDR '{tok}'"))?;
        let max = match net {
            IpAddr::V4(_) => 32,
            IpAddr::V6(_) => 128,
        };
        let prefix = match prefix {
            Some(p) => p
                .parse::<u8>()
                .map_err(|_| format!("invalid prefix length in CIDR '{tok}'"))?,
            None => max,
        };
        if prefix > max {
            return Err(format!(
                "prefix length /{prefix} is out of range for CIDR '{tok}'"
            ));
        }
        Ok(Self { net, prefix })
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (self.net, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = mask32(self.prefix);
                (u32::from(net) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = mask128(self.prefix);
                (u128::from(net) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    }
}

fn mask32(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

fn mask128(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else {
        u128::MAX << (128 - u32::from(prefix))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    fn v4(s: &str) -> IpAddr {
        IpAddr::V4(s.parse::<Ipv4Addr>().unwrap())
    }

    fn v6(s: &str) -> IpAddr {
        IpAddr::V6(s.parse::<Ipv6Addr>().unwrap())
    }

    #[test]
    fn empty_list_is_off_and_allows_everything() {
        let t = TrustedCidrs::parse("").unwrap();
        assert!(t.is_empty());
        assert!(t.allows(v4("198.51.100.1")));
        assert!(t.allows(v6("2001:db8::1")));
    }

    #[test]
    fn ipv4_ranges_match_on_prefix_boundaries() {
        let t = TrustedCidrs::parse("203.0.113.0/24").unwrap();
        assert!(!t.is_empty());
        assert!(t.allows(v4("203.0.113.0")));
        assert!(t.allows(v4("203.0.113.255")));
        assert!(!t.allows(v4("203.0.114.1")));
        assert!(!t.allows(v6("2001:db8::1")));
        let zero = TrustedCidrs::parse("0.0.0.0/0").unwrap();
        assert!(zero.allows(v4("198.51.100.1")));
    }

    #[test]
    fn ipv6_ranges_and_bare_addresses_are_supported() {
        let t = TrustedCidrs::parse("2001:db8::/32, 198.51.100.7").unwrap();
        assert!(t.allows(v6("2001:db8:ffff::1")));
        assert!(!t.allows(v6("2001:db9::1")));
        assert!(t.allows(v4("198.51.100.7")));
        assert!(!t.allows(v4("198.51.100.8")));
        let all6 = TrustedCidrs::parse("::/0").unwrap();
        assert!(all6.allows(v6("2001:db8::1")));
        assert!(!all6.allows(v4("203.0.113.1")));
    }

    #[test]
    fn malformed_cidrs_are_refused_by_name() {
        for bad in [
            "nope",
            "203.0.113.0/33",
            "2001:db8::/129",
            "203.0.113.0/x",
            "1.2.3.4/",
        ] {
            assert!(TrustedCidrs::parse(bad).is_err(), "{bad}");
        }
        let err = TrustedCidrs::parse("203.0.113.0/33").unwrap_err();
        assert!(err.contains("203.0.113.0/33"), "{err}");
    }
}
