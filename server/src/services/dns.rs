//! DNS server: `lapas.lan` resolves to the server, everything else is forwarded to the host's
//! resolvers while internet forwarding is enabled and refused otherwise.

use std::{
	net::{Ipv4Addr, SocketAddr},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

use anyhow::Result;
use hickory_resolver::TokioResolver;
use hickory_server::{
	Server,
	proto::{
		op::{Metadata, ResponseCode},
		rr::{LowerName, Name, RData, Record, RecordType, rdata::A},
	},
	server::{Request, RequestHandler, ResponseHandler, ResponseInfo},
	zone_handler::MessageResponseBuilder,
};

use super::net;
use crate::config::Config;

// ###############################################################
// # CONSTANTS

pub const SERVER_NAME: &str = "lapas.lan.";
const TTL: u32 = 300;

// ###############################################################

/// Answers DNS queries from the guests.
struct Handler {
	name: LowerName,
	server: Ipv4Addr,
	/// Whether internet forwarding is on: only then are other names resolved upstream.
	forwarding_enabled: Arc<AtomicBool>,
	resolver: TokioResolver,
}

/// Serve DNS on the internal network: the server's own name, plus forwarding upstream while enabled.
pub async fn run(config: &Config, forwarding_enabled: Arc<AtomicBool>) -> Result<()> {
	let server = config.network.internal.ipv4.addr();
	let addr = SocketAddr::from((server, 53));
	let handler = Handler {
		name: LowerName::from(Name::from_ascii(SERVER_NAME)?),
		server,
		forwarding_enabled,
		resolver: TokioResolver::builder_tokio()?.build()?,
	};
	let mut dns = Server::new(handler);
	dns.register_socket(net::udp_socket(addr, &config.network.internal.nic)?);
	tracing::info!(%addr, nic = %config.network.internal.nic, "dns server listening");
	Ok(dns.block_until_done().await?)
}

#[async_trait::async_trait]
impl RequestHandler for Handler {
	async fn handle_request<R: ResponseHandler, T: hickory_server::net::runtime::Time>(
		&self, request: &Request, mut response: R,
	) -> ResponseInfo {
		let builder = MessageResponseBuilder::from_message_request(request);
		let mut metadata = Metadata::response_from_request(&request.metadata);
		let Ok(info) = request.request_info() else {
			return send(&mut response, builder.error_msg(&request.metadata, ResponseCode::FormErr)).await;
		};
		let (name, qtype) = (info.query.name(), info.query.original().query_type());

		if *name == self.name {
			metadata.authoritative = true;
			let answers: Vec<_> = (qtype == RecordType::A)
				.then(|| Record::from_rdata(name.into(), TTL, RData::A(A(self.server))))
				.into_iter()
				.collect();
			return send(&mut response, builder.build(metadata, &answers, [], [], [])).await;
		}
		if !self.forwarding_enabled.load(Ordering::Relaxed) {
			return send(&mut response, builder.error_msg(&request.metadata, ResponseCode::Refused)).await;
		}
		match self.resolver.lookup(Name::from(name), qtype).await {
			Ok(lookup) => send(&mut response, builder.build(metadata, lookup.answers(), [], [], [])).await,
			Err(e) => {
				let code = match e.is_nx_domain() {
					true => ResponseCode::NXDomain,
					false if e.is_no_records_found() => ResponseCode::NoError,
					false => ResponseCode::ServFail,
				};
				send(&mut response, builder.error_msg(&request.metadata, code)).await
			},
		}
	}
}

/// Send `message`; if that fails, log it and report SERVFAIL as response info.
async fn send<'a, R: ResponseHandler>(
	response: &mut R,
	message: hickory_server::zone_handler::MessageResponse<
		'_,
		'a,
		impl Iterator<Item = &'a Record> + Send + 'a,
		impl Iterator<Item = &'a Record> + Send + 'a,
		impl Iterator<Item = &'a Record> + Send + 'a,
		impl Iterator<Item = &'a Record> + Send + 'a,
	>,
) -> ResponseInfo {
	match response.send_response(message).await {
		Ok(info) => info,
		Err(e) => {
			tracing::debug!(error = %e, "sending dns response failed");
			let mut metadata = Metadata::new(
				0,
				hickory_server::proto::op::MessageType::Response,
				hickory_server::proto::op::OpCode::Query,
			);
			metadata.response_code = ResponseCode::ServFail;
			hickory_server::proto::op::Header {
				metadata,
				counts: Default::default(),
			}
			.into()
		},
	}
}
