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
