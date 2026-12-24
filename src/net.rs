//! LAN address selection and join-URL formatting.
//! Pure helpers are separated from the socket trick so they can be
//! unit-tested without any network.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};

/// Pick the most "shareable on a LAN" address from candidates.
/// Preference: private IPv4 > public IPv4 > global IPv6 > link-local.
/// Loopback/unspecified are ignored.
pub fn pick_lan_ip(candidates: &[IpAddr]) -> Option<IpAddr> {
    fn score(ip: &IpAddr) -> Option<u8> {
        match ip {
            IpAddr::V4(v4) => {
                if v4.is_loopback() || v4.is_unspecified() {
                    return None;
                }
                let o = v4.octets();
                let private = o[0] == 10
                    || (o[0] == 172 && (16..=31).contains(&o[1]))
                    || (o[0] == 192 && o[1] == 168);
                Some(if private {
                    0
                } else if v4.is_link_local() {
                    3
                } else {
                    1
                })
            }
            IpAddr::V6(v6) => {
                if v6.is_loopback() || v6.is_unspecified() {
                    return None;
                }
                Some(if v6.is_unicast_link_local() { 3 } else { 2 })
            }
        }
    }
    candidates
        .iter()
        .filter_map(|ip| score(ip).map(|s| (s, *ip)))
        .min_by_key(|(s, _)| *s)
        .map(|(_, ip)| ip)
}

/// Format `http://<ip>:<port>` (brackets around IPv6 literals).
pub fn join_url(ip: IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    }
}

/// Best-effort LAN IP via a UDP "connect" (sends no traffic).
/// Falls back to loopback when there is no usable route.
pub fn detect_lan_ip() -> IpAddr {
    for target in ["8.8.8.8:80", "1.1.1.1:80"] {
        if let Ok(sock) = UdpSocket::bind("0.0.0.0:0") {
            if sock.connect(target).is_ok() {
                if let Ok(local) = sock.local_addr() {
                    let ip = local.ip();
                    if pick_lan_ip(&[ip]).is_some() {
                        return ip;
                    }
                }
            }
        }
    }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

pub fn socket_addr(ip: IpAddr, port: u16) -> SocketAddr {
    SocketAddr::new(ip, port)
}

#[allow(dead_code)] // kept for tests/docs clarity
fn _v6_example() -> IpAddr {
    IpAddr::V6(Ipv6Addr::LOCALHOST)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v4(a: u8, b: u8, c: u8, d: u8) -> IpAddr {
        IpAddr::V4(Ipv4Addr::new(a, b, c, d))
    }

    #[test]
    fn prefers_private_v4_over_public_and_v6() {
        let got = pick_lan_ip(&[
            "2001:db8::1".parse().unwrap(),
            v4(203, 0, 113, 7),
            v4(192, 168, 1, 20),
        ])
        .unwrap();
        assert_eq!(got, v4(192, 168, 1, 20));
    }

    #[test]
    fn ignores_loopback_and_unspecified() {
        assert_eq!(pick_lan_ip(&[v4(127, 0, 0, 1), v4(0, 0, 0, 0)]), None);
        assert_eq!(pick_lan_ip(&[]), None);
    }

    #[test]
    fn link_local_only_as_last_resort() {
        let got = pick_lan_ip(&[v4(169, 254, 1, 2)]).unwrap();
        assert_eq!(got, v4(169, 254, 1, 2));
        let better = pick_lan_ip(&[
            v4(169, 254, 1, 2),
            "fe80::1".parse().unwrap(),
            v4(10, 0, 0, 5),
        ])
        .unwrap();
        assert_eq!(better, v4(10, 0, 0, 5));
    }

    #[test]
    fn cgnat_and_172_private_ranges() {
        // 172.16/12 is private; 172.32 is public.
        assert_eq!(
            pick_lan_ip(&[v4(172, 32, 0, 1), v4(172, 20, 0, 1)]).unwrap(),
            v4(172, 20, 0, 1)
        );
    }

    #[test]
    fn join_url_v4_and_v6() {
        assert_eq!(
            join_url(v4(192, 168, 0, 9), 8080),
            "http://192.168.0.9:8080"
        );
        assert_eq!(
            join_url("2001:db8::1".parse().unwrap(), 9000),
            "http://[2001:db8::1]:9000"
        );
    }

    #[test]
    fn detect_never_panics_and_is_not_unspecified() {
        let ip = detect_lan_ip();
        assert!(!ip.is_unspecified());
    }
}
