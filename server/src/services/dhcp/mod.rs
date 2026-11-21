//! DHCP server pointing network-booting clients at the TFTP server.

mod leases;

use std::net::{Ipv4Addr, SocketAddr};

use anyhow::Result;
use dhcproto::{
	Decodable, Encodable,
	v4::{DhcpOption, HType, Message, MessageType, Opcode, OptionCode},
};
use ipnet::Ipv4Net;

use self::leases::Leases;
use super::net;
use crate::{config::Config, datadir::DataDir};

// ###############################################################
// # CONSTANTS

/// Boot file for BIOS clients (client architecture 0).
pub const BIOS_BOOT_FILE: &str = "grub2/i386-pc/core.0";
/// Boot file for x86_64 UEFI clients (client architectures 7 and 9).
pub const EFI_BOOT_FILE: &str = "shim.efi";

// ###############################################################

/// Serve DHCP with netboot options on the internal network.
pub async fn run(config: &Config, dir: &DataDir) -> Result<()> {
	let net = config.network.internal.ipv4;
	let socket = net::udp_socket(config.dhcp.listen_addr, &config.network.internal.nic)?;
	let mut leases = Leases::load(dir.leases(), config.dhcp.dynamic_start, config.dhcp.dynamic_end)?;
	tracing::info!(addr = %config.dhcp.listen_addr, nic = %config.network.internal.nic, "dhcp server listening");
	let mut buf = vec![0; 1500];
	loop {
		let (len, _) = socket.recv_from(&mut buf).await?;
		let Ok(request) = Message::from_bytes(&buf[..len]) else { continue };
		match reply(&request, net, &mut leases) {
			Ok(Some((reply, dst))) => {
				if let Err(e) = socket.send_to(&reply.to_vec()?, dst).await {
					tracing::warn!(error = %e, %dst, "sending dhcp reply failed");
				}
			},
			Ok(None) => {},
			Err(e) => tracing::warn!(error = %e, "handling dhcp request failed"),
		}
	}
}

/// The reply to `request` and where to send it; `None` for requests that aren't ours to answer.
fn reply(request: &Message, net: Ipv4Net, leases: &mut Leases) -> Result<Option<(Message, SocketAddr)>> {
	// relayed requests are not supported: clients have to be on the internal network
	if request.opcode() != Opcode::BootRequest || request.htype() != HType::Eth || !request.giaddr().is_unspecified() {
		return Ok(None);
	}
	let opts = request.opts();
	let server = net.addr();
	let reply_type = match opts.msg_type() {
		Some(MessageType::Discover) => MessageType::Offer,
		Some(MessageType::Request) => match opts.get(OptionCode::ServerIdentifier) {
			// the client accepted the offer of another server
			Some(DhcpOption::ServerIdentifier(id)) if *id != server => return Ok(None),
			_ => MessageType::Ack,
		},
		_ => return Ok(None),
	};
	let mac = net::format_mac(&request.chaddr()[..6]);
	let requested = match opts.get(OptionCode::RequestedIpAddress) {
		Some(DhcpOption::RequestedIpAddress(requested)) => *requested,
		_ => request.ciaddr(),
	};
	tracing::debug!(mac, request_type = ?opts.msg_type(), %requested, "dhcp request");
	let Some(ip) = leases.get_or_allocate(&mac)? else {
		tracing::warn!(mac, "dhcp address range exhausted");
		return Ok(None);
	};
	let reply_type = match reply_type == MessageType::Ack && !requested.is_unspecified() && requested != ip {
		true => MessageType::Nak,
		false => reply_type,
	};

	let mut reply = Message::new_with_id(
		request.xid(),
		Ipv4Addr::UNSPECIFIED,
		Ipv4Addr::UNSPECIFIED,
		server,
		Ipv4Addr::UNSPECIFIED,
		request.chaddr(),
	);
	reply.set_opcode(Opcode::BootReply).set_flags(request.flags());
	let reply_opts = reply.opts_mut();
	reply_opts.insert(DhcpOption::MessageType(reply_type));
	reply_opts.insert(DhcpOption::ServerIdentifier(server));
	if reply_type != MessageType::Nak {
		reply.set_yiaddr(ip);
		let boot_file = match opts.get(OptionCode::ClientSystemArchitecture) {
			Some(DhcpOption::ClientSystemArchitecture(arch)) if arch.0 == 0 => Some(BIOS_BOOT_FILE),
			Some(DhcpOption::ClientSystemArchitecture(arch)) if matches!(arch.0, 7 | 9) => Some(EFI_BOOT_FILE),
			_ => None,
		};
		if let Some(file) = boot_file {
			reply.set_fname_str(file);
		}
		let reply_opts = reply.opts_mut();
		reply_opts.insert(DhcpOption::SubnetMask(net.netmask()));
		reply_opts.insert(DhcpOption::Router(vec![server]));
		reply_opts.insert(DhcpOption::DomainNameServer(vec![server]));
		reply_opts.insert(DhcpOption::AddressLeaseTime(u32::MAX));
		tracing::info!(mac, %ip, ?reply_type, boot_file, "dhcp reply");
	}
	// renewing clients already have their address, everyone else gets a broadcast
	let dst = match request.ciaddr() {
		ciaddr if !ciaddr.is_unspecified() && reply_type != MessageType::Nak => ciaddr,
		_ => Ipv4Addr::BROADCAST,
	};
	Ok(Some((reply, SocketAddr::from((dst, 68)))))
}
