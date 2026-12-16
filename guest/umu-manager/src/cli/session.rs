//! `lapasUmuManager session …` (hidden): the commands that only work inside a running session,
//! never typed by hand.

use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Subcommand, ValueEnum};
use wineregistry::Value;

use super::exit_code;
use crate::{
	hooks::{self, RegSetCondition},
	repo::Repo,
	session::Session,
};

// ###############################################################

/// The commands of the session group, run by lapasUmuManager itself.
#[derive(Subcommand)]
#[command(rename_all = "camelCase")]
pub enum SessionCmd {
	/// (PID 1 of the session's namespaces, started by start) Mount the prefix and run the application
	Run {
		bottle: String,
		shortcut: String,
		#[arg(long)]
		persist: bool,
	},
	/// (in a hook: lapas_reg_set) Set a value in the session's registry
	RegSet {
		/// Only set the value when it does not exist
		#[arg(long = "if-missing", group = "condition")]
		if_missing: bool,
		/// Only set the value when it is as in the bottle's prefix (missing there too counts)
		#[arg(long = "if-unchanged", group = "condition")]
		if_unchanged: bool,
		/// Key in Windows notation, e.g. HKCU\Software\App (created when missing)
		key: String,
		/// Value name ("" or "@": the key's default value)
		#[arg(allow_hyphen_values = true)]
		name: String,
		/// Value type
		#[arg(value_enum)]
		kind: ValueKind,
		/// The data: one string or number, several strings for multi_sz, hex bytes for binary
		#[arg(trailing_var_arg = true, allow_hyphen_values = true)]
		values: Vec<String>,
	},
}

/// The value types lapas_reg_set takes.
#[derive(Clone, Copy, ValueEnum)]
#[value(rename_all = "snake_case")]
pub enum ValueKind {
	Sz,
	ExpandSz,
	MultiSz,
	Dword,
	Qword,
	Binary,
}

impl ValueKind {
	/// The value of this type from the command line's data arguments.
	fn value(self, values: Vec<String>) -> Result<Value> {
		if !matches!(self, ValueKind::MultiSz | ValueKind::Binary) && values.len() != 1 {
			bail!("Exactly one value expected, got {}", values.len());
		}
		let single = || values[0].clone();
		Ok(match self {
			ValueKind::Sz => Value::Sz(single()),
			ValueKind::ExpandSz => Value::ExpandSz(single()),
			ValueKind::MultiSz => Value::MultiSz(values),
			ValueKind::Dword => Value::Dword(parse_number(&single())?),
			ValueKind::Qword => Value::Qword(parse_number(&single())?),
			ValueKind::Binary => Value::Binary(parse_bytes(&values)?),
		})
	}
}

/// A number in decimal or with 0x in hex, failing when it does not fit the type.
fn parse_number<T: TryFrom<u64>>(text: &str) -> Result<T> {
	let number = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
		Some(hex) => u64::from_str_radix(hex, 16),
		None => text.parse(),
	};
	let number = number.with_context(|| format!("Not a number: {text:?}"))?;
	T::try_from(number).map_err(|_| anyhow::anyhow!("Out of range for the type: {text}"))
}

/// Hex bytes, separated by commas or spaces (also across arguments): e.g. `01,02,ff`.
fn parse_bytes(values: &[String]) -> Result<Vec<u8>> {
	values
		.iter()
		.flat_map(|value| value.split([',', ' ']))
		.filter(|byte| !byte.is_empty())
		.map(|byte| u8::from_str_radix(byte, 16).with_context(|| format!("Not a hex byte: {byte:?}")))
		.collect()
}

impl SessionCmd {
	/// Runs the session command and returns its exit code.
	pub fn run(self, repo: &Repo) -> Result<ExitCode> {
		match self {
			SessionCmd::Run { bottle, shortcut, persist } => Ok(exit_code(Session::setup(repo, &bottle, &shortcut, persist)?.run()?)),
			SessionCmd::RegSet {
				if_missing,
				if_unchanged,
				key,
				name,
				kind,
				values,
			} => {
				let condition = match (if_missing, if_unchanged) {
					(true, _) => RegSetCondition::IfMissing,
					(_, true) => RegSetCondition::IfUnchanged,
					_ => RegSetCondition::Always,
				};
				hooks::reg_set(&key, &name, kind.value(values)?, condition)?;
				Ok(ExitCode::SUCCESS)
			},
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn values_from_arguments() {
		let args = |values: &[&str]| values.iter().map(|value| value.to_string()).collect::<Vec<_>>();
		assert_eq!(ValueKind::Dword.value(args(&["1504"])).unwrap(), Value::Dword(0x5e0));
		assert_eq!(ValueKind::Dword.value(args(&["0x5E0"])).unwrap(), Value::Dword(1504));
		assert!(ValueKind::Dword.value(args(&["4294967296"])).is_err());
		assert!(ValueKind::Dword.value(args(&["-1"])).is_err());
		assert!(ValueKind::Sz.value(args(&["a", "b"])).is_err());
		assert_eq!(
			ValueKind::Binary.value(args(&["01,02", "ff"])).unwrap(),
			Value::Binary(vec![1, 2, 255])
		);
		assert_eq!(ValueKind::MultiSz.value(args(&[])).unwrap(), Value::MultiSz(vec![]));
	}
}
