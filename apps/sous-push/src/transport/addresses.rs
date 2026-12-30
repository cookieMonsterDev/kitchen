//! Which hosts a device may name. Without this check, anybody who can register a device could make the
//! server send requests into its private network.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use reqwest::Url;

use crate::message::Origin;

const MAX_ENDPOINT_BYTES: usize = 1000;

/// An address and the length of the prefix.
type Network = (IpAddr, u8);

/// The networks that are not on the internet, from the registries of IANA.
const RESERVED: [Network; 20] = [
    v4([0, 0, 0, 0], 8),
    v4([10, 0, 0, 0], 8),
    v4([100, 64, 0, 0], 10),
    v4([127, 0, 0, 0], 8),
    v4([169, 254, 0, 0], 16),
    v4([172, 16, 0, 0], 12),
    v4([192, 0, 0, 0], 24),
    v4([192, 0, 2, 0], 24),
    v4([192, 88, 99, 0], 24),
    v4([192, 168, 0, 0], 16),
    v4([198, 18, 0, 0], 15),
    v4([198, 51, 100, 0], 24),
    v4([203, 0, 113, 0], 24),
    v4([224, 0, 0, 0], 4),
    v4([240, 0, 0, 0], 4),
    // A public address that Azure uses for the platform of its virtual machines.
    v4([168, 63, 129, 16], 32),
    v6([0x2001, 0], 23),
    v6([0x2001, 0xdb8], 32),
    // 6to4, which has an IPv4 address inside.
    v6([0x2002, 0], 16),
    v6([0x3fff, 0], 20),
];

/// Nothing outside of it is on the internet with IPv6.
const GLOBAL_V6: Network = v6([0x2000, 0], 3);

const fn v4([a, b, c, d]: [u8; 4], length: u8) -> Network {
    (IpAddr::V4(Ipv4Addr::new(a, b, c, d)), length)
}

const fn v6([a, b]: [u16; 2], length: u8) -> Network {
    (IpAddr::V6(Ipv6Addr::new(a, b, 0, 0, 0, 0, 0, 0)), length)
}

/// The private networks and hosts that are allowed. By default none is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AddressPolicy {
    networks: Vec<Network>,
    hosts: Vec<Box<str>>,
}

/// An address that is not allowed. It must not be shown to who registered the device.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
#[error("the host has a private or reserved address")]
pub struct Blocked;

/// Why an endpoint cannot be registered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BadEndpoint {
    /// It is not a plain address with `https`, or it is too long.
    Malformed,
    Private,
}

impl AddressPolicy {
    /// Reads networks such as `192.168.1.0/24`, addresses and names of hosts, with spaces in between.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut policy = Self::default();
        for entry in text.split_whitespace() {
            let (address, length) = entry
                .split_once('/')
                .map_or((entry, None), |(address, length)| (address, Some(length)));
            match (address.parse::<IpAddr>(), length) {
                (Ok(address), length) => {
                    let bits = if address.is_ipv4() { 32 } else { 128 };
                    let length = length.map_or(Ok(bits), str::parse);
                    let length = length.ok().filter(|length| *length <= bits);
                    let length = length.ok_or("has a network with an invalid length")?;
                    policy.networks.push((address, length));
                }
                (Err(_), None) if is_host(entry) => {
                    policy.hosts.push(entry.to_ascii_lowercase().into());
                }
                _ => {
                    return Err(
                        "must list networks such as 192.168.1.0/24 and names of hosts, separated \
                         by spaces"
                            .to_owned(),
                    );
                }
            }
        }
        Ok(policy)
    }

    /// Whether this host is named, so that it may have any address.
    pub fn names(&self, host: &str) -> bool {
        self.hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(host))
    }

    /// Checks an address that DNS gave for a host. The connection must then use exactly this address.
    pub fn check(&self, host: &str, address: IpAddr) -> Result<(), Blocked> {
        let reached = without_translation(address);
        let is_named = |network| contains(network, address) || contains(network, reached);
        let is_allowed =
            is_on_internet(reached) || self.names(host) || self.networks.iter().any(is_named);
        is_allowed.then_some(()).ok_or(Blocked)
    }

    /// Checks the endpoint of a registration, without DNS.
    pub fn check_url(&self, endpoint: &str) -> Result<Origin, BadEndpoint> {
        const MALFORMED: BadEndpoint = BadEndpoint::Malformed;
        // A parser of URLs drops spaces and line breaks, so what it checks would not be what is stored.
        let is_text = endpoint.bytes().all(|byte| byte.is_ascii_graphic());
        if endpoint.len() > MAX_ENDPOINT_BYTES || !is_text {
            return Err(MALFORMED);
        }
        let url = Url::parse(endpoint).map_err(|_| MALFORMED)?;
        let is_plain = url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none();
        let host = url.host_str().filter(|_| is_plain).ok_or(MALFORMED)?;
        if let Some(address) = literal_address(host) {
            self.check(host, address)
                .map_err(|Blocked| BadEndpoint::Private)?;
        }
        Origin::of(endpoint)
            .filter(|origin| origin.authority().is_some())
            .ok_or(MALFORMED)
    }
}

/// The address of a host that is one, such as `10.0.0.1` or `[::1]`.
pub(super) fn literal_address(host: &str) -> Option<IpAddr> {
    let inside = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'));
    inside.unwrap_or(host).parse().ok()
}

fn is_on_internet(address: IpAddr) -> bool {
    let is_global = address.is_ipv4() || contains(&GLOBAL_V6, address);
    is_global && !RESERVED.iter().any(|network| contains(network, address))
}

fn contains(network: &Network, address: IpAddr) -> bool {
    let (bits, difference) = match (network.0, address) {
        (IpAddr::V4(network), IpAddr::V4(address)) => {
            (32, u128::from(network.to_bits() ^ address.to_bits()))
        }
        (IpAddr::V6(network), IpAddr::V6(address)) => (128, network.to_bits() ^ address.to_bits()),
        _ => return false,
    };
    let after_prefix = bits - u32::from(network.1);
    difference.checked_shr(after_prefix).unwrap_or(0) == 0
}

/// The IPv4 address that a connection to this one reaches: a mapped one, or one behind the common
/// prefix of NAT64, `64:ff9b::/96`.
fn without_translation(address: IpAddr) -> IpAddr {
    const NAT64: Network = v6([0x64, 0xff9b], 96);
    let IpAddr::V6(v6) = address else {
        return address;
    };
    let mapped = v6.to_ipv4_mapped();
    let translated = contains(&NAT64, address).then(|| {
        let [.., a, b, c, d] = v6.octets();
        Ipv4Addr::new(a, b, c, d)
    });
    mapped.or(translated).map_or(address, IpAddr::V4)
}

fn is_host(text: &str) -> bool {
    !text.is_empty()
        && Url::parse(&format!("https://{text}/"))
            .is_ok_and(|url| url.host_str() == Some(&text.to_ascii_lowercase()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_networks_and_hosts() {
        let policy = AddressPolicy::parse(" 192.168.1.0/24 fd00::/8\n10.0.0.7 Push.internal ");
        let policy = policy.unwrap();
        let networks = [("192.168.1.0", 24), ("fd00::", 8), ("10.0.0.7", 32)];
        let networks = networks.map(|(address, length)| (address.parse().unwrap(), length));
        assert_eq!(policy.networks, networks);
        assert!(policy.names("push.internal") && policy.names("PUSH.internal"));
        assert!(!policy.names("internal"));
        assert_eq!(AddressPolicy::parse(""), Ok(AddressPolicy::default()));
    }

    #[test]
    fn refuses_other_text_without_quoting_it() {
        for wrong in [
            "10.0.0.0/33",
            "10.0.0.0/x",
            "https://hunter2",
            "hunter2/24",
            "hunter2:80",
        ] {
            let problem = AddressPolicy::parse(wrong).unwrap_err();
            assert!(!problem.contains("hunter2"), "{problem}");
        }
    }

    #[test]
    fn blocks_all_networks_that_are_not_on_the_internet() {
        // The first and the last address of each, and those next to them.
        for (before, first, last, after) in [
            ("", "0.0.0.0", "0.255.255.255", "1.0.0.0"),
            ("9.255.255.255", "10.0.0.0", "10.255.255.255", "11.0.0.0"),
            (
                "100.63.255.255",
                "100.64.0.0",
                "100.127.255.255",
                "100.128.0.0",
            ),
            (
                "126.255.255.255",
                "127.0.0.0",
                "127.255.255.255",
                "128.0.0.0",
            ),
            (
                "169.253.255.255",
                "169.254.0.0",
                "169.254.255.255",
                "169.255.0.0",
            ),
            (
                "172.15.255.255",
                "172.16.0.0",
                "172.31.255.255",
                "172.32.0.0",
            ),
            ("191.255.255.255", "192.0.0.0", "192.0.0.255", "192.0.1.0"),
            ("192.0.1.255", "192.0.2.0", "192.0.2.255", "192.0.3.0"),
            (
                "192.88.98.255",
                "192.88.99.0",
                "192.88.99.255",
                "192.88.100.0",
            ),
            (
                "192.167.255.255",
                "192.168.0.0",
                "192.168.255.255",
                "192.169.0.0",
            ),
            (
                "198.17.255.255",
                "198.18.0.0",
                "198.19.255.255",
                "198.20.0.0",
            ),
            (
                "198.51.99.255",
                "198.51.100.0",
                "198.51.100.255",
                "198.51.101.0",
            ),
            (
                "203.0.112.255",
                "203.0.113.0",
                "203.0.113.255",
                "203.0.114.0",
            ),
            ("223.255.255.255", "224.0.0.0", "255.255.255.255", ""),
            (
                "168.63.129.15",
                "168.63.129.16",
                "168.63.129.16",
                "168.63.129.17",
            ),
            ("", "::", "1fff:ffff::", "2000::"),
            ("2000:ffff::", "2001::", "2001:1ff:ffff::", "2001:200::"),
            (
                "2001:db7:ffff::",
                "2001:db8::",
                "2001:db8:ffff::",
                "2001:db9::",
            ),
            ("2001:ffff::", "2002::", "2002:ffff::", "2003::"),
            ("3ffe:ffff::", "3fff::", "3fff:fff:ffff::", "3fff:1000::"),
            ("3fff:ffff::", "4000::", "ffff:ffff::", ""),
        ] {
            for address in [first, last] {
                assert_eq!(check(address), Err(Blocked), "{address}");
            }
            for address in [before, after].into_iter().filter(|text| !text.is_empty()) {
                assert_eq!(check(address), Ok(()), "{address}");
            }
        }
    }

    #[test]
    fn blocks_the_addresses_that_reach_a_private_one_in_another_way() {
        for address in [
            // Loopback, unspecified, unique local, link local, site local and multicast.
            "::1",
            "::",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            // The metadata of clouds.
            "169.254.169.254",
            "169.254.170.2",
            "fd00:ec2::254",
            "fd20:ce::254",
            "100.100.100.200",
            "192.0.0.192",
            // With an IPv4 address inside: mapped, compatible, translated, 6to4, Teredo and ISATAP.
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "::ffff:0:127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::10.0.0.1",
            "2002:7f00:1::1",
            "2002:808:808::1",
            "2001:0:4136:e378:8000:63bf:3fff:fdd2",
            "fe80::5efe:192.168.0.1",
            // Only for discarding, for benchmarks and for ORCHID.
            "100::1",
            "2001:2::1",
            "2001:20::1",
            "5f00::1",
        ] {
            assert_eq!(check(address), Err(Blocked), "{address}");
        }
    }

    #[test]
    fn allows_the_internet() {
        for address in [
            "8.8.8.8",
            "142.250.74.10",
            "2a00:1450:4016:809::200a",
            "2606:4700::6812:1a78",
            "::ffff:8.8.8.8",
            "64:ff9b::8.8.8.8",
        ] {
            assert_eq!(check(address), Ok(()), "{address}");
        }
    }

    #[test]
    fn allows_the_networks_and_hosts_of_the_configuration() {
        let policy =
            AddressPolicy::parse("10.1.0.0/16 fd00:1::/32 ::1 64:ff9b:1::/48 push.internal");
        let policy = policy.unwrap();
        for (host, address, is_allowed) in [
            ("a.example", "10.1.255.255", true),
            ("a.example", "::ffff:10.1.2.3", true),
            ("a.example", "64:ff9b::10.1.2.3", true),
            ("a.example", "10.2.0.0", false),
            ("a.example", "fd00:1:ffff::1", true),
            ("a.example", "fd00:2::1", false),
            ("a.example", "::1", true),
            ("a.example", "::2", false),
            ("a.example", "64:ff9b:1::1", true),
            ("push.internal", "192.168.0.1", true),
            ("PUSH.internal", "192.168.0.1", true),
            ("a.push.internal", "192.168.0.1", false),
        ] {
            let result = policy.check(host, address.parse().unwrap());
            assert_eq!(result.is_ok(), is_allowed, "{host} {address}");
        }
        let everything = AddressPolicy::parse("0.0.0.0/0").unwrap();
        assert_eq!(everything.check("", "10.0.0.1".parse().unwrap()), Ok(()));
        assert_eq!(everything.check("", "::1".parse().unwrap()), Err(Blocked));
    }

    #[test]
    fn accepts_plain_endpoints() {
        let policy = AddressPolicy::parse("10.0.0.0/8").unwrap();
        for (endpoint, origin) in [
            (
                "https://fcm.googleapis.com/fcm/send/abc:DEF_1-2",
                "https://fcm.googleapis.com",
            ),
            (
                "https://push.example:8443/a?b=c",
                "https://push.example:8443",
            ),
            ("https://8.8.8.8/x", "https://8.8.8.8"),
            ("https://10.0.0.1/x", "https://10.0.0.1"),
            // DNS decides when it is used.
            ("https://localhost/x", "https://localhost"),
        ] {
            let result = policy.check_url(endpoint);
            assert_eq!(result.unwrap(), Origin(origin.into()), "{endpoint}");
        }
    }

    #[test]
    fn refuses_endpoints_with_a_private_address_in_any_form() {
        for endpoint in [
            "https://127.0.0.1/x",
            "https://127.1/x",
            "https://2130706433/x",
            "https://0x7f.0.0.1/x",
            "https://0177.0.0.1/x",
            "https://169.254.169.254/latest/meta-data",
            "https://10.0.0.1:8443/x",
            "https://[::1]/x",
            "https://[::ffff:10.0.0.1]/x",
            "https://[64:ff9b::a9fe:a9fe]/x",
            "https://%31%32%37.0.0.1/x",
        ] {
            let result = AddressPolicy::default().check_url(endpoint);
            assert_eq!(result.unwrap_err(), BadEndpoint::Private, "{endpoint}");
        }
    }

    #[test]
    fn refuses_what_is_not_a_plain_endpoint() {
        let start = "https://push.example/";
        let longest = start.to_owned() + &"x".repeat(MAX_ENDPOINT_BYTES - start.len());
        assert!(AddressPolicy::default().check_url(&longest).is_ok());
        for endpoint in [
            "",
            "push.example/x",
            "/x",
            "http://push.example/x",
            "ftp://push.example/x",
            "file:///etc/passwd",
            "https://user@push.example/x",
            "https://:password@push.example/x",
            "https://push.example/x#part",
            "https:///",
            "https://push.example:99999/x",
            " https://push.example/x",
            "https://push.example/x\n",
            "https://push.example/\tx",
            "https://push.example/\u{e9}",
            "https://[fe80::1%25en0]/x",
            "https://push{1}.example/x",
            "https://push%7B1%7D.example/x",
            "https://push`1.example/x",
            "https://push\"1.example/x",
            &(longest + "x"),
        ] {
            let result = AddressPolicy::default().check_url(endpoint);
            assert_eq!(result.unwrap_err(), BadEndpoint::Malformed, "{endpoint}");
        }
    }

    fn check(address: &str) -> Result<(), Blocked> {
        AddressPolicy::default().check("push.example", address.parse().unwrap())
    }
}
