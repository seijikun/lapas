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
	let socket = Socket::new(Domain::for_address(addr), Type::DGRAM, Some(Protocol::UDP))?;
	socket.set_reuse_address(true)?;
	socket.set_broadcast(true)?;
	socket.bind_device(Some(nic.as_bytes()))?;
	socket.set_nonblocking(true)?;
	socket.bind(&addr.into())?;
	UdpSocket::from_std(socket.into())
}

/// TCP listener on `addr` that only accepts connections arriving on `nic` (SO_BINDTODEVICE).
pub fn tcp_listener(addr: SocketAddr, nic: &str) -> io::Result<TcpListener> {
	let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
	socket.set_reuse_address(true)?;
	socket.bind_device(Some(nic.as_bytes()))?;
	socket.set_nonblocking(true)?;
	socket.bind(&addr.into())?;
	socket.listen(1024)?;
	TcpListener::from_std(socket.into())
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
