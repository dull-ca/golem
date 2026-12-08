use axum::http::header::HeaderMap;
use std::net::{IpAddr, Ipv6Addr, SocketAddr};

const FORWARDED_FOR: &str = "x-forwarded-for";
const IPV6_CLIENT_PREFIX_MASK: u128 = !0u128 << 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ClientId(IpAddr);

impl ClientId {
    pub fn of(peer: SocketAddr, headers: &HeaderMap) -> Self {
        let peer = peer.ip().to_canonical();
        let address = if peer.is_loopback() {
            address_the_local_proxy_saw(headers).unwrap_or(peer)
        } else {
            peer
        };
        Self(grouped(address))
    }
}

fn address_the_local_proxy_saw(headers: &HeaderMap) -> Option<IpAddr> {
    let last_header = headers.get_all(FORWARDED_FOR).iter().next_back()?;
    let rightmost_entry = last_header.to_str().ok()?.rsplit(',').next()?;
    rightmost_entry.trim().parse::<IpAddr>().ok()
}

fn grouped(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from(u128::from(v6) & IPV6_CLIENT_PREFIX_MASK)),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::ClientId;
    use axum::http::HeaderMap;
    use std::net::SocketAddr;

    #[test]
    fn a_client_is_the_rightmost_forwarded_for_entry_a_loopback_proxy_saw_grouped_by_slash_64() {
        let loopback = "127.0.0.1:50000";
        for (peer, forwarded_for, client) in [
            (loopback, &["198.51.100.7"][..], "198.51.100.7"),
            (loopback, &["10.0.0.1, 198.51.100.7"], "198.51.100.7"),
            (
                loopback,
                &["192.0.2.1", "10.0.0.9, 198.51.100.7"],
                "198.51.100.7",
            ),
            (loopback, &[], "127.0.0.1"),
            (loopback, &["not-an-address"], "127.0.0.1"),
            (loopback, &["198.51.100.7, "], "127.0.0.1"),
            ("192.0.2.9:40000", &["198.51.100.1"], "192.0.2.9"),
            (
                "[::ffff:127.0.0.1]:50000",
                &["198.51.100.1"],
                "198.51.100.1",
            ),
            (loopback, &["2001:db8:1:2:ffff::9"], "2001:db8:1:2::"),
            (loopback, &["2001:db8:1:3::1"], "2001:db8:1:3::"),
        ] {
            let mut headers = HeaderMap::new();
            for line in forwarded_for {
                headers.append("x-forwarded-for", line.parse().unwrap());
            }

            let id = ClientId::of(peer.parse::<SocketAddr>().unwrap(), &headers);

            assert_eq!(
                id,
                ClientId(client.parse().unwrap()),
                "{peer} {forwarded_for:?}"
            );
        }
    }
}
