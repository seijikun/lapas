//! Hooks: the bottle's optional hooks.sh, written by the base user, with bash functions run at
//! fixed points of a session (see [`Stage`]). Each stage runs in a fresh bash that loads the
//! helpers ([`HELPERS`]), sources hooks.sh and calls the stage's function if it is defined.
//! Shell variables do not carry over between stages: state belongs in $LAPAS_SESSION_PATH.
//! A non-zero return of a pre_* function vetoes the run; of a post_* function it is only reported.

use std::{
	ffi::OsString,
	path::Path,
	process::{Command, Stdio},
};

use anyhow::{Result, bail};

// ###############################################################
// # CONSTANTS

/// Helper functions for hooks, defined before hooks.sh is sourced.
const HELPERS: &str = r##"
# The primary monitor's mode (WxH), or the first one's when none is primary.
lapas_screen_mode() {
	xrandr --listactivemonitors 2>/dev/null | awk 'NR > 1 {
		split($3, size, /[\/x+]/); mode = size[1] "x" size[3]
		if (first == "") first = mode
		if ($2 ~ /\*/) { primary = mode; exit }
	} END { if (primary == "") primary = first; if (primary == "") exit 1; print primary }'
}
lapas_screen_width() { local mode; mode=$(lapas_screen_mode) || return; echo "${mode%x*}"; }
lapas_screen_height() { local mode; mode=$(lapas_screen_mode) || return; echo "${mode#*x}"; }

# lapas_fill_template <file> [NAME=value]...: replaces each ${NAME} in the file, in place.
# Fails (leaving the file as it is) when a ${NAME} is left unfilled.
lapas_fill_template() {
	local file=$1 text pair unfilled='\$\{[A-Za-z_][A-Za-z0-9_]*\}'
	shift
	[[ -r $file ]] || { echo "Template not found: $file" >&2; return 1; }
	IFS= read -rd '' text <"$file"
	for pair; do text=${text//"\${${pair%%=*}}"/"${pair#*=}"}; done
	[[ $text =~ $unfilled ]] && { echo "$file: ${BASH_REMATCH[0]} not filled" >&2; return 1; }
	printf '%s' "$text" >"$file"
}

# lapas_random_key <alphabet> <length>: a random key, e.g. lapas_random_key 'A-Z0-9' 25.
lapas_random_key() { LC_ALL=C tr -dc "$1" </dev/urandom | head -c "$2"; echo; }

# lapas_goldberg_config [name]: the account name ($USER by default) of the Goldberg Steam
# emulator and its gbe_fork, in the persist data folder (always rewritten for the base user).
lapas_goldberg_config() {
	local name=${1:-$USER} roaming="$LAPAS_PERSIST_DATA/drive_c/users/steamuser/AppData/Roaming"
	local goldberg="$roaming/Goldberg SteamEmu Saves/settings/account_name.txt"
	local gse="$roaming/GSE Saves/settings/configs.user.ini"
	if [[ ! -f $goldberg || $LAPAS_IS_BASE_USER == 1 ]]; then
		mkdir -p "$(dirname "$goldberg")" && printf '%s' "$name" >"$goldberg" || return
	fi
	if [[ ! -f $gse || $LAPAS_IS_BASE_USER == 1 ]]; then
		mkdir -p "$(dirname "$gse")" || return
		printf '[user::general]\naccount_name=%s\nlanguage=english\nip_country=US\n' "$name" >"$gse"
	fi
}
"##;

/// Sources hooks.sh ($1) and calls the stage's function ($2) if it defines one.
const RUNNER: &str = r#"source "$1" || exit; declare -F "$2" >/dev/null || exit 0; "$2""#;

// ###############################################################

/// The points of a session at which hooks run, in order.
#[derive(Clone, Copy)]
pub enum Stage {
	/// Overlay mounted, persisted files and registry keys not restored yet.
	PreRestore,
	/// Prefix complete, application not started yet.
	PreStart,
	/// Application and wineserver exited, nothing saved yet.
	PostExit,
	/// Files and registry keys saved into the user's folder.
	PostSave,
}

impl Stage {
	/// The name of the stage's bash function.
	pub fn name(self) -> &'static str {
		match self {
			Stage::PreRestore => "pre_restore",
			Stage::PreStart => "pre_start",
			Stage::PostExit => "post_exit",
			Stage::PostSave => "post_save",
		}
	}
}

/// Runs a stage of hooks.sh (if the file exists) in `folder` with the given environment. Fails
/// when a pre_* function vetoes; a failing post_* function is only reported.
pub fn run(script: &Path, folder: &Path, stage: Stage, env: Vec<(&str, OsString)>) -> Result<()> {
	if !script.is_file() {
		return Ok(());
	}
	let status = Command::new("bash")
		.arg("-c")
		.arg(format!("{HELPERS}{RUNNER}"))
		.arg("lapas-hook")
		.arg(script)
		.arg(stage.name())
		.current_dir(folder)
		.stdin(Stdio::null())
		.env("LAPAS_HOOK", stage.name())
		.envs(env)
		.status()?;
	match (status.success(), stage) {
		(true, _) => {},
		(false, Stage::PreRestore | Stage::PreStart) => bail!("The {} hook vetoed the start ({status})", stage.name()),
		(false, _) => eprintln!("Warning: the {} hook failed ({status})", stage.name()),
	}
	Ok(())
}
