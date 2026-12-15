//! Socket and neighbor table helpers.

use std::{
	io,
	net::{IpAddr, SocketAddr},
};

use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::{TcpListener, UdpSocket};

// ###############################################################

/// UDP socket bound to `addr` that only sends and receives on `nic` (SO_BINDTODEVICE).
/// Broadcasts are allowed, so it also works for DHCP.
pub fn udp_socket(addr: SocketAddr, nic: &str) -> io::Result<UdpSocket> {
	UdpSocket::from_std(std_udp_socket(addr, nic)?)
}

/// [`udp_socket`] as a std socket, for code that takes those (non-blocking already).
pub fn std_udp_socket(addr: SocketAddr, nic: &str) -> io::Result<std::net::UdpSocket> {
	let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
	socket.set_reuse_address(true)?;
	socket.set_broadcast(true)?;
	bind_on_nic(&socket, addr, nic)?;
	Ok(socket.into())
}

/// TCP listener on `addr` that only accepts connections arriving on `nic` (SO_BINDTODEVICE).
pub fn tcp_listener(addr: SocketAddr, nic: &str) -> io::Result<TcpListener> {
	let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
	socket.set_reuse_address(true)?;
	bind_on_nic(&socket, addr, nic)?;
	socket.listen(1024)?;
	TcpListener::from_std(socket.into())
}

/// Bind `socket` to `addr` on `nic` (SO_BINDTODEVICE), non-blocking.
///
/// IP_FREEBIND lets the bind succeed while `nic` doesn't have `addr` yet: at boot, lapas can start
/// before the network manager assigned it (`network-online.target` may only cover the upstream nic).
/// The socket then serves once the address appears, instead of the start failing with
/// EADDRNOTAVAIL.
fn bind_on_nic(socket: &Socket, addr: SocketAddr, nic: &str) -> io::Result<()> {
	match addr {
		SocketAddr::V4(_) => socket.set_freebind_v4(true)?,
		SocketAddr::V6(_) => socket.set_freebind_v6(true)?,
	}
	socket.bind_device(Some(nic.as_bytes()))?;
	socket.set_nonblocking(true)?;
	socket.bind(&addr.into())
}

/// Format a hardware address as `aa:bb:cc:dd:ee:ff`.
pub fn format_mac(mac: &[u8]) -> String {
	mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":")
}

/// MAC address of a directly connected host, from the kernel's neighbor (ARP) table.
pub fn neighbor_mac(ip: IpAddr) -> io::Result<Option<String>> {
	let ip = match ip {
		IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
		ip => ip,
	};
	// IP address, HW type, flags, HW address, mask, device; flags 0x0 marks an incomplete entry
	let table = std::fs::read_to_string("/proc/net/arp")?;
	Ok(table.lines().skip(1).find_map(|line| {
		let fields: Vec<_> = line.split_whitespace().collect();
		(fields.len() >= 4 && fields[0].parse() == Ok(ip) && fields[2] != "0x0").then(|| fields[3].to_lowercase())
	}))
}
