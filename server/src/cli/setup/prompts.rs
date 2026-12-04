//! Interactive configuration for `lapas setup`.

use std::{fs, net::Ipv4Addr, str::FromStr};

use anyhow::{Result, bail};
use bytesize::ByteSize;
use inquire::{Confirm, Password, PasswordDisplayMode, Select, Text, validator::Validation};
use ipnet::Ipv4Net;

use crate::config::{Config, MIN_GUEST_DISK_SIZE, UpstreamNetConfig};

// ###############################################################
// # CONSTANTS

const NO_UPSTREAM: &str = "(none - no internet forwarding)";

// ###############################################################

/// The configuration and guest settings collected by [`ask`].
pub struct Answers {
	pub config: Config,
	pub keymap: String,
	/// X11 keyboard layout (desktop and login screen), e.g. `de`.
	pub x11_layout: String,
	pub locale: String,
	pub timezone: String,
}

/// Interactively ask for the initial configuration and the guest's console and locale settings.
pub fn ask() -> Result<Answers> {
	let mut config = Config::default();
	let nics = network_interfaces()?;
	if nics.is_empty() {
		bail!("no network interfaces found");
	}

	let net = &mut config.network.internal;
	net.nic = Select::new("Internal network interface (where the guests are connected):", nics.clone()).prompt()?;
	let upstream: Vec<String> = [NO_UPSTREAM.to_owned()]
		.into_iter()
		.chain(nics.into_iter().filter(|n| *n != net.nic))
		.collect();
	let upstream = Select::new("Upstream network interface (internet access):", upstream).prompt()?;
	config.network.upstream = (upstream != NO_UPSTREAM).then_some(UpstreamNetConfig { nic: upstream });
	net.ipv4 = parsed(
		Text::new("Server address and subnet on the internal network:")
			.with_help_message("The address has to be assigned to the interface by you. Old games may not cope with 10.0.0.0/8.")
			.with_default(&net.ipv4.to_string()),
		|n: &Ipv4Net| n.addr() != n.network() && n.addr() != n.broadcast(),
	)?;

	let (first, last) = default_dhcp_range(&net.ipv4);
	let ipv4 = net.ipv4;
	let in_subnet = move |a: &Ipv4Addr| ipv4.contains(a) && *a != ipv4.addr() && *a != ipv4.network() && *a != ipv4.broadcast();
	config.dhcp.dynamic_start = parsed(Text::new("First DHCP address:").with_default(&first.to_string()), in_subnet)?;
	let start = config.dhcp.dynamic_start;
	config.dhcp.dynamic_end = parsed(
		Text::new("Last DHCP address:").with_default(&last.to_string()),
		move |a: &Ipv4Addr| in_subnet(a) && *a >= start && !(start..=*a).contains(&ipv4.addr()),
	)?;

	let password = Password::new("Password of the guests' root and lapas users and of the web interface (empty: \"lapas\"):")
		.with_display_mode(PasswordDisplayMode::Masked)
		.prompt()?;
	if !password.is_empty() {
		config.guest.root_password = password;
	}
	config.web.password = config.guest.root_password.clone();

	let size = |s: u64| ByteSize::b(s).display().iec().to_string();
	config.guest.disk_size = parsed::<ByteSize>(
		Text::new(&format!("Guest disk size (sparse, at least {}):", size(MIN_GUEST_DISK_SIZE)))
			.with_default(&size(config.guest.disk_size)),
		|s: &ByteSize| s.as_u64() >= MIN_GUEST_DISK_SIZE,
	)?
	.as_u64();
	config.guest.home_disk_size = parsed::<ByteSize>(
		Text::new("Home disk size per player (sparse):").with_default(&size(config.guest.home_disk_size)),
		|_| true,
	)?
	.as_u64();

	let keymap = Text::new("Guest console keymap:")
		.with_default(&host_setting("/etc/vconsole.conf", "KEYMAP").unwrap_or("us".into()))
		.prompt()?;
	// separate from the console keymap: Xorg (e.g. the login screen) knows nothing about the latter
	let x11_layout = Text::new("Guest X11 keyboard layout (desktop and login screen):")
		.with_default(&host_x11_layout().unwrap_or("us".into()))
		.prompt()?;
	let locale = Text::new("Guest locale:")
		.with_default(
			&host_setting("/etc/locale.conf", "LANG")
				.or(std::env::var("LANG").ok())
				.unwrap_or("en_US.UTF-8".into()),
		)
		.prompt()?;
	let timezone = Text::new("Guest timezone:")
		.with_default(&host_timezone().unwrap_or("UTC".into()))
		.prompt()?;

	config.validate()?;
	println!(
		"\n{}",
		toml::to_string_pretty(&Config {
			web: Default::default(),
			..config.clone()
		})?
	);
	println!("guest keymap: {keymap}, X11 keyboard layout: {x11_layout}, locale: {locale}, timezone: {timezone}\n");
	if !confirm("Create the data folder with this configuration?")? {
		bail!("aborted");
	}
	Ok(Answers {
		config,
		keymap,
		x11_layout,
		locale,
		timezone,
	})
}

/// Ask a yes/no question, defaulting to no.
pub fn confirm(question: &str) -> Result<bool> {
	Ok(Confirm::new(question).with_default(false).prompt()?)
}

/// Prompt until the input parses into `T` and passes `valid`.
fn parsed<T: FromStr>(prompt: Text, valid: impl Fn(&T) -> bool + Clone + 'static) -> Result<T> {
	let input = prompt
		.with_validator(move |input: &str| {
			Ok(match input.trim().parse::<T>() {
				Ok(value) if valid(&value) => Validation::Valid,
				_ => Validation::Invalid("invalid value".into()),
			})
		})
		.prompt()?;
	input.trim().parse().map_err(|_| anyhow::anyhow!("invalid value"))
}

/// Names of the host's network interfaces except loopback, sorted.
fn network_interfaces() -> Result<Vec<String>> {
	let mut nics: Vec<String> = fs::read_dir("/sys/class/net")?
		.filter_map(|e| e.ok()?.file_name().into_string().ok())
		.filter(|name| name != "lo")
		.collect();
	nics.sort();
	Ok(nics)
}

/// `.10` up to `.240` of the subnet, clamped to its usable addresses.
fn default_dhcp_range(net: &Ipv4Net) -> (Ipv4Addr, Ipv4Addr) {
	let (base, last_usable) = (u32::from(net.network()), u32::from(net.broadcast()).saturating_sub(1));
	let first = (base + 10).min(last_usable);
	(first.into(), (base + 240).clamp(first, last_usable).into())
}

/// `KEY=value` from a shell-style config file of the host.
fn host_setting(file: &str, key: &str) -> Option<String> {
	fs::read_to_string(file)
		.ok()?
		.lines()
		.find_map(|l| Some(l.strip_prefix(key)?.strip_prefix('=')?.trim_matches('"').to_owned()))
}

/// The host's X11 keyboard layout, as `localectl status` reports it.
fn host_x11_layout() -> Option<String> {
	let status = std::process::Command::new("localectl").arg("status").output().ok()?;
	let status = String::from_utf8(status.stdout).ok()?;
	let layout = status.lines().find_map(|l| l.trim().strip_prefix("X11 Layout:"))?.trim();
	// unset: `(unset)`, or `n/a` in older versions
	(!layout.is_empty() && !layout.starts_with('(') && layout != "n/a").then(|| layout.to_owned())
}

/// The host's timezone (like `Europe/Berlin`), from the `/etc/localtime` symlink.
fn host_timezone() -> Option<String> {
	let target = fs::read_link("/etc/localtime").ok()?;
	Some(target.to_str()?.split_once("zoneinfo/")?.1.to_owned())
}
