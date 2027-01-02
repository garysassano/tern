//! Ask mise about *global requests*, not every version left in its download
//! store. The managers share an offline probe. A request needn't have a
//! resolved version yet, or a shim on the desktop's PATH.
//!
//! Every query runs from the filesystem root with `MISE_CEILING_PATHS` set
//! to it, so a `~/mise.toml` (or any project file) never stands in for the
//! global config: `mise config ls` and `mise install` then see exactly the
//! files `mise ls --global` reads.

#[cfg(windows)]
use std::path::PathBuf;
use std::{
	ffi::{OsStr, OsString},
	path::Path,
	process::Command,
	sync::{Arc, OnceLock},
	time::{Duration, Instant},
};

use serde::Deserialize;
use stencil_i18n::tr;
use stencil_os::{bounded, user};

use super::{Origin, Other, Tool};

/// The login environment is fresh from the registry on Windows, even when
/// Tern was launched before mise was installed.
fn native() -> Option<Command> {
	let env = stencil_login::env::pane("mise", &[]);
	let path = path(env.as_deref());
	let home = user::home()?;
	let exe = if cfg!(windows) { "mise.exe" } else { "mise" };
	let bin = stencil_os::path::which(exe, &path, None).or_else(|| {
		let bin = home.join(".local/bin").join(exe);
		stencil_os::path::executable(&bin).then_some(bin)
	})?;
	let mut cmd = Command::new(bin);
	if let Some(env) = env {
		cmd.env_clear()
			.envs(env.iter().map(|(key, value)| (key, value)));
	}
	let root = root_of(&home);
	cmd.current_dir(&root).env("MISE_CEILING_PATHS", &root);
	Some(cmd)
}

/// The filesystem root `home` is on: no project config can sit above it.
fn root_of(home: &Path) -> std::path::PathBuf {
	home.ancestors().last().unwrap_or(home).to_path_buf()
}

fn var<'a>(env: &'a [(String, String)], name: &str) -> Option<&'a str> {
	env.iter()
		.find(|(k, _)| {
			if cfg!(windows) {
				k.eq_ignore_ascii_case(name)
			} else {
				k == name
			}
		})
		.map(|(_, v)| v.as_str())
		.filter(|v| !v.is_empty())
}

fn path(env: Option<&[(String, String)]>) -> OsString {
	env.and_then(|env| var(env, "PATH"))
		.map_or_else(|| std::env::var_os("PATH").unwrap_or_default(), OsString::from)
}

/// PowerShell activation doesn't put shims on the user Path. Make them a
/// fallback, never a prefix that beats shell activation or a project pin.
#[cfg(windows)]
pub(crate) fn with_shims(env: Option<&[(String, String)]>, path: OsString) -> OsString {
	let get = |key| {
		env.and_then(|e| var(e, key))
			.map(PathBuf::from)
			.or_else(|| {
				std::env::var_os(key)
					.filter(|v| !v.is_empty())
					.map(PathBuf::from)
			})
	};
	let dir = get("MISE_SHIMS_DIR").or_else(|| {
		get("MISE_DATA_DIR")
			.or_else(|| {
				get("XDG_DATA_HOME")
					.or_else(|| get("LOCALAPPDATA"))
					.map(|d| d.join("mise"))
			})
			.map(|d| d.join("shims"))
	});
	let Some(dir) = dir.filter(|d| d.is_absolute() && d.is_dir()) else {
		return path;
	};
	let norm = |p: &Path| {
		p.to_string_lossy()
			.replace('/', "\\")
			.trim_end_matches('\\')
			.to_ascii_lowercase()
	};
	let target = norm(&dir);
	if std::env::split_paths(&path).any(|p| norm(&p) == target) {
		return path;
	}
	std::env::join_paths(std::env::split_paths(&path).chain([dir])).unwrap_or(path)
}

#[cfg(windows)]
pub(crate) fn agent_path() -> OsString {
	let env = stencil_login::env::pane("", &[]);
	with_shims(env.as_deref(), path(env.as_deref()))
}

/// The original path can be a shim (even a copy of mise.exe); the target
/// might instead be in the short Windows identity store. Don't mistake a
/// source repository merely called `mise` for either.
pub(super) fn in_store(text: &str) -> bool {
	let mut parts = text.split('/');
	while let Some(part) = parts.next() {
		if part.eq_ignore_ascii_case("mise")
			&& parts.clone().next().is_some_and(|next| {
				["shims", "installs", "i"]
					.iter()
					.any(|name| next.eq_ignore_ascii_case(name))
			}) {
			return true;
		}
	}
	false
}

/// Custom stores don't necessarily have `mise` in the path. The layout
/// receipts are beside (legacy) or inside (identity) the installation.
pub(super) fn receipt(real: &Path) -> bool {
	real.ancestors().skip(1).any(|dir| {
		if dir.join(".mise.backend.toml").is_file() {
			return true;
		}
		let (Some(store), Some(name)) = (dir.parent(), dir.file_name()) else {
			return false;
		};
		[dir.join(".mise-install.toml"), store.join(".mise-receipts").join(name)]
			.iter()
			.any(|file| {
				file.is_file()
					&& std::fs::read_to_string(file)
						.ok()
						.and_then(|s| toml::from_str::<Receipt>(&s).ok())
						.is_some_and(|r| OsStr::new(&r.dir) == name)
			})
	})
}

#[derive(Deserialize)]
struct Receipt {
	dir: String,
}

/// Only the configured WSL shell may start a distribution. A Linux path
/// is never passed to a native Windows process as an executable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Host {
	Native,
	#[cfg(any(windows, test))]
	Wsl,
}

impl Host {
	pub(crate) const fn label(self) -> &'static str {
		match self {
			Self::Native => "mise",
			#[cfg(any(windows, test))]
			Self::Wsl => "mise in WSL",
		}
	}

	pub(crate) const fn wsl(self) -> bool {
		!matches!(self, Self::Native)
	}

	fn command(self, probe: bool) -> Option<Command> {
		let mut cmd = match self {
			Self::Native => {
				let mut cmd = native()?;
				if probe {
					cmd.env("MISE_OFFLINE", "1").env("MISE_AUTO_INSTALL", "0");
				}
				cmd
			},
			#[cfg(any(windows, test))]
			Self::Wsl => {
				// Startup files in `-l -i` may `cd ~`; move back to `/` after
				// they run so `~/mise.toml` never counts as global, and keep
				// `~/.local/bin` as a fallback just as `native()` does.
				let script = if probe {
					crate::profile::wsl_login!(
						"cd / || exit 1; export MISE_OFFLINE=1 MISE_AUTO_INSTALL=0 \
						 MISE_CEILING_PATHS=/; PATH=\"$PATH:$HOME/.local/bin\"; exec mise \"$@\""
					)
				} else {
					crate::profile::wsl_login!(
						"cd / || exit 1; export MISE_CEILING_PATHS=/; PATH=\"$PATH:$HOME/.local/bin\"; \
						 exec mise \"$@\""
					)
				};
				let mut cmd = Command::new("wsl.exe");
				cmd.env("WSL_UTF8", "1")
					.args(["--cd", "/", "--exec", "/bin/sh", "-c", script, "_"]);
				cmd
			},
		};
		stencil_os::console::windowless(&mut cmd);
		Some(cmd)
	}

	/// Both queries must answer: with an empty release cache, offline `ls`
	/// silently omits floating requests, and only the config's *names*
	/// prove a request absent before Add runs `use --global`, which would
	/// overwrite it. Without that proof there is no catalog at all.
	fn read(self) -> Option<Catalog> {
		let timeout = if self.wsl() {
			Duration::from_secs(20)
		} else {
			Duration::from_secs(8)
		};
		let deadline = Instant::now() + timeout;
		let query = |args: &[&str]| {
			let mut cmd = self.command(true)?;
			cmd.args(args);
			bounded::output(cmd, None, deadline, 4 << 20).ok()
		};
		let listed = query(&["ls", "--global", "--json"])?;
		let config = query(&["config", "ls", "--json"])?;
		Catalog::read(self, &listed, &config)
	}
}

/// The two command managers share this probe, including negative answers.
#[derive(Default)]
pub(crate) struct Discovery {
	#[cfg(windows)]
	wsl:   bool,
	found: OnceLock<Option<Arc<Catalog>>>,
}

impl Discovery {
	pub(crate) fn new(_shell: &str) -> Arc<Self> {
		Arc::new(Self {
			#[cfg(windows)]
			wsl:                 crate::profile::shell_name(_shell.trim()) == "wsl",
			found:               OnceLock::new(),
		})
	}

	pub(super) fn get(&self, tool: &Tool) -> Option<Arc<Catalog>> {
		tool.command()?;
		self
			.found
			.get_or_init(|| {
				#[cfg(windows)]
				if self.wsl {
					return Host::Wsl.read().map(Arc::new);
				}
				Host::Native.read().map(Arc::new)
			})
			.clone()
	}
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
pub(crate) struct Version {
	version:              Option<String>,
	requested_version:    Option<String>,
	#[serde(default)]
	pub(crate) installed: bool,
	source:               Option<Source>,
}

impl Version {
	pub(crate) fn is_system(&self) -> bool {
		self.requested_version.as_deref() == Some("system")
	}
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Source {
	path: Option<String>,
}

/// Known `mise` tool names for one Tern CLI: only allowlisted names go into a
/// `mise` command, never arbitrary fields from a config file.
struct ToolSpec {
	/// The CLI or built-in agent id (`omp`, `claude`, `agy`, …).
	id:    &'static str,
	/// Global `mise` tool or backend names recognized for this CLI.
	names: &'static [&'static str],
	/// Official `mise` registry short name for **Add to mise**
	/// (`mise use --global`), or `None` when not in `mise`'s registry.
	add:   Option<&'static str>,
}

const SPECS: &[ToolSpec] = &[
	ToolSpec {
		id:    "omp",
		names: &["oh-my-pi", "github:can1357/oh-my-pi", "npm:@oh-my-pi/pi-coding-agent"],
		add:   Some("oh-my-pi"),
	},
	ToolSpec { id: "ovnfs", names: &["ovnfs"], add: None },
	ToolSpec {
		id:    "claude",
		names: &[
			"claude",
			"claude-code",
			"npm:@anthropic-ai/claude-code",
			"aqua:anthropics/claude-code",
			"http:claude",
		],
		add:   Some("claude"),
	},
	ToolSpec {
		id:    "codex",
		names: &["codex", "npm:@openai/codex", "aqua:openai/codex"],
		add:   Some("codex"),
	},
	ToolSpec {
		id:    "copilot",
		names: &[
			"copilot",
			"copilot-cli",
			"github:github/copilot-cli",
			"aqua:github/copilot-cli",
			"npm:@github/copilot",
		],
		add:   Some("copilot"),
	},
	ToolSpec {
		id:    "agy",
		names: &["antigravity-cli", "aqua:google-antigravity/antigravity-cli", "agy"],
		add:   Some("antigravity-cli"),
	},
	ToolSpec {
		id:    "opencode",
		names: &[
			"opencode",
			"npm:opencode-ai",
			"github:anomalyco/opencode",
			"npm:@opencode/cli",
			"aqua:anomalyco/opencode",
		],
		add:   Some("opencode"),
	},
	ToolSpec {
		id:    "pi",
		names: &[
			"pi",
			"npm:@earendil-works/pi-coding-agent",
			"aqua:earendil-works/pi",
			"github:earendil-works/pi",
		],
		add:   Some("pi"),
	},
	ToolSpec {
		id:    "vibe",
		names: &["mistral-vibe", "pypi:mistral-vibe", "pipx:mistral-vibe", "vibe"],
		add:   None,
	},
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Catalog {
	pub(crate) host: Host,
	tools:           Vec<(&'static str, &'static str, Version)>,
	/// The global config requests other tools: mise is in use here.
	configured:      bool,
}

impl Catalog {
	/// Both answers of a probe: the global requests, and the config files
	/// (global ones only, from the root) whose tools fill in what offline
	/// `ls` left out. Either unreadable, or no config at all: `None`.
	pub(crate) fn read(host: Host, listed: &[u8], config: &[u8]) -> Option<Self> {
		#[derive(Deserialize)]
		struct Config {
			path:  String,
			#[serde(default)]
			tools: Vec<String>,
		}
		let files = serde_json::from_slice::<Vec<Config>>(config).ok()?;
		let mut catalog = Self::parse(host, listed)?;
		catalog.configured |= files.iter().any(|file| !file.tools.is_empty());
		// `mise config ls --json` orders files highest-precedence first
		// (`config.local.toml` ahead of `config.toml`).
		for file in &files {
			for spec in SPECS {
				if catalog.version(spec.id).is_some() {
					continue;
				}
				if let Some(&name) = spec
					.names
					.iter()
					.find(|name| file.tools.iter().any(|n| n == **name))
				{
					let version = Version {
						version:           None,
						requested_version: None,
						installed:         false,
						source:            Some(Source { path: Some(file.path.clone()) }),
					};
					catalog.tools.push((spec.id, name, version));
				}
			}
		}
		(!catalog.tools.is_empty() || catalog.configured).then_some(catalog)
	}

	/// `mise ls --global --json`. An empty object is a working mise with no
	/// resolved global tools yet; only [`Self::read`] decides whether that
	/// is a catalog.
	fn parse(host: Host, out: &[u8]) -> Option<Self> {
		let mut records: std::collections::BTreeMap<String, Vec<Version>> =
			serde_json::from_slice(out).ok()?;
		let configured = !records.is_empty();
		let tools = SPECS
			.iter()
			.filter_map(|spec| {
				spec.names.iter().find_map(|&name| {
					let mut versions = records.remove(name)?;
					if versions.is_empty() {
						return None;
					}
					let pick = versions.iter().position(|v| v.installed).unwrap_or(0);
					Some((spec.id, name, versions.swap_remove(pick)))
				})
			})
			.collect();
		Some(Self { host, tools, configured })
	}

	pub(crate) fn version(&self, id: &str) -> Option<&Version> {
		self
			.tools
			.iter()
			.find(|(cli, ..)| *cli == id)
			.map(|(_, _, v)| v)
	}

	pub(crate) fn installed(&self, id: &str) -> bool {
		self.version(id).is_some_and(|v| v.installed)
	}

	/// What an agent block runs for the installed global request of `id` in
	/// `shell`: that exact version, with installs off. A bare `mise x -- <cli>`
	/// resolves the pane's directory, so a project pin or a missing
	/// unrelated tool would trigger an install before the agent starts.
	pub(crate) fn launch(&self, id: &str, shell: &str) -> Option<String> {
		let (cli, name, v) = self.tools.iter().find(|(cli, ..)| *cli == id)?;
		let version = v.version.as_deref().filter(|ver| {
			v.installed && !v.is_system() && super::plain(ver) && !ver.starts_with('-')
		})?;
		if self.host.wsl() {
			return Some(format!("env MISE_AUTO_INSTALL=0 mise x {name}@{version} -- {cli}"));
		}
		let program = shell.trim();
		let program = if program.is_empty() {
			crate::profile::shell()
		} else {
			program
		};
		let command = match crate::profile::shell_name(program).as_str() {
			"pwsh" | "powershell" => {
				format!("$env:MISE_AUTO_INSTALL='0'; mise x '{name}@{version}' '--' {cli}")
			},
			"cmd" => format!("set \"MISE_AUTO_INSTALL=0\" && mise x {name}@{version} -- {cli}"),
			"nu" => {
				format!("with-env {{MISE_AUTO_INSTALL: '0'}} {{ mise x '{name}@{version}' -- {cli} }}")
			},
			_ => format!("env MISE_AUTO_INSTALL=0 mise x {name}@{version} -- {cli}"),
		};
		Some(command)
	}

	pub(crate) fn status(&self, id: &str) -> String {
		let host = self.host.label();
		let Some(v) = self.version(id) else {
			return tr!("stage.managed.mise_install_with", tool = id, host = host);
		};
		let mut words = match (&v.version, v.installed) {
			(Some(version), true) => format!("{id} {version}"),
			(Some(version), false) => {
				tr!("stage.managed.mise_version_not_installed", tool = id, version = version.as_str())
			},
			(None, _) => tr!("stage.managed.mise_not_installed", tool = id),
		};
		if self.host.wsl() {
			words.push_str(" · WSL");
		}
		if v.requested_version.as_deref() == Some("system") {
			return words;
		}
		if let Some(request) = &v.requested_version {
			if Some(request) == v.version.as_ref() {
				words.push_str(" · ");
				words.push_str(&tr!("stage.managed.mise_pinned"));
			} else {
				words.push_str(" · ");
				words.push_str(request);
			}
		}
		if let Some(file) = v.source.as_ref().and_then(|s| s.path.as_deref()) {
			words.push_str(" · ");
			words.push_str(file);
		}
		words
	}

	pub(crate) fn request(&self, id: &str) -> Option<Request> {
		let (id, name, op) = match self.tools.iter().find(|(cli, ..)| *cli == id) {
			Some((_, _, v)) if v.requested_version.as_deref() == Some("system") => return None,
			Some(&(cli, name, ref v)) => (
				cli,
				name,
				if v.installed {
					Op::Upgrade
				} else {
					Op::Install
				},
			),
			None => {
				let spec = SPECS.iter().find(|spec| spec.id == id)?;
				(spec.id, spec.add?, Op::Use)
			},
		};
		Some(Request { host: self.host, id, name, op })
	}
}

/// A PATH match alone is enough to protect a shim, but isn't permission
/// to create or change a global request. A working mise with other tools
/// offers first-time setup only if there's no existing omp to replace.
pub(super) fn owns(
	tool: &Tool,
	other: Option<&Other>,
	managed: bool,
	catalog: Option<&Catalog>,
) -> bool {
	other.is_some_and(|o| o.origin == Origin::Mise)
		|| catalog.is_some_and(|c| {
			c.version(tool.name).is_some()
				|| (tool.name == super::OMP.name && !managed && other.is_none())
		})
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op {
	Use,
	Install,
	Upgrade,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Request {
	pub(crate) host: Host,
	pub(crate) id:   &'static str,
	name:            &'static str,
	op:              Op,
}

impl Request {
	pub(crate) fn label(self) -> String {
		match self.op {
			Op::Use => tr!("stage.managed.mise_add"),
			Op::Install => tr!("stage.managed.mise_install"),
			Op::Upgrade => tr!("stage.managed.mise_update"),
		}
		.into_owned()
	}

	pub(crate) fn adds_config(self) -> bool {
		self.op == Op::Use
	}

	pub(crate) fn update(self) -> bool {
		self.op == Op::Upgrade
	}

	fn args(self) -> &'static [&'static str] {
		match self.op {
			Op::Use => &["use", "--global"],
			Op::Install => &["install"],
			Op::Upgrade => &["upgrade", "--global"],
		}
	}

	pub(crate) fn hint(self) -> String {
		let host = self.host.label();
		match self.op {
			Op::Use => tr!("stage.managed.mise_adds", tool = self.name, host = host),
			Op::Install => tr!("stage.managed.mise_installs_request", host = host),
			Op::Upgrade => tr!("stage.managed.mise_controls_updates", host = host),
		}
	}

	/// Re-read before acting: an old Add button must never replace a pin
	/// written since Settings opened, and a probe that can't finish proves
	/// nothing (no catalog, so no request). Never retry through Tern's
	/// installer.
	pub(super) fn run(self) -> Result<Arc<Catalog>, String> {
		let changed = || tr!("stage.managed.mise_config_changed").into_owned();
		if self.host.read().and_then(|c| c.request(self.id)) != Some(self) {
			return Err(changed());
		}
		let mut cmd = self.host.command(false).ok_or_else(changed)?;
		cmd.args(self.args()).arg(self.name);
		bounded::output(cmd, None, Instant::now() + Duration::from_mins(5), 4 << 20).map_err(
			|e| match e {
				bounded::Bounded::NotFound => tr!("stage.managed.mise_not_found").into_owned(),
				bounded::Bounded::Failed(why) => format!("mise {}: {why}", self.args()[0]),
			},
		)?;
		self
			.host
			.read()
			.filter(|c| c.installed(self.id))
			.map(Arc::new)
			.ok_or_else(changed)
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::managed::{ABKIT, OMP, OVNFS};

	#[test]
	fn global_requests_are_scoped_to_their_login_and_keep_pins() {
		let c = Catalog::read(Host::Wsl, br#"{
			"oh-my-pi": [{"version":"19.8.12","requested_version":"19.8.12","installed":true}],
			"claude-code": [{"version":"2.1.358","requested_version":"latest","installed":false,"active":false}],
			"npm:@openai/codex": [{"version":"0.180.0","requested_version":"latest","installed":true}],
			"copilot": [{"version":"system","requested_version":"system","installed":true}]
		}"#, b"[]").unwrap();
		let omp = c.request("omp").unwrap();
		assert_eq!((omp.host, omp.name), (Host::Wsl, "oh-my-pi"));
		assert_eq!(omp.args(), ["upgrade", "--global"]);
		let claude = c.request("claude").unwrap();
		assert_eq!(claude.name, "claude-code");
		assert_eq!(claude.args(), ["install"]);
		assert!(!c.installed("claude"));
		assert_eq!(c.request("codex").unwrap().name, "npm:@openai/codex");
		assert_eq!(c.request("copilot"), None);
		assert_eq!(c.request("unknown"), None);
		assert!(owns(&OMP, None, true, Some(&c)));
		assert!(!owns(&OVNFS, None, false, Some(&c)));
		assert!(!owns(&ABKIT, None, false, Some(&c)));
	}

	#[test]
	fn all_builtin_agents_are_recognized_and_registry_ones_can_be_added() {
		let configured = Catalog::read(
			Host::Wsl,
			br#"{
				"antigravity-cli": [{"version":"1.6.7","requested_version":"latest","installed":true}],
				"opencode": [{"version":"2.7.0","requested_version":"latest","installed":true}],
				"pi": [{"version":"0.4.0","requested_version":"latest","installed":false}],
				"pypi:mistral-vibe": [{"version":"3.2.10","requested_version":"latest","installed":true}]
			}"#,
			b"[]",
		)
		.unwrap();
		assert_eq!(
			configured.request("agy").map(|r| (r.name, r.op)),
			Some(("antigravity-cli", Op::Upgrade))
		);
		assert_eq!(
			configured.launch("agy", "wsl.exe").as_deref(),
			Some("env MISE_AUTO_INSTALL=0 mise x antigravity-cli@1.6.7 -- agy")
		);
		assert_eq!(
			configured.request("opencode").map(|r| (r.name, r.op)),
			Some(("opencode", Op::Upgrade))
		);
		assert_eq!(
			configured.launch("opencode", "wsl.exe").as_deref(),
			Some("env MISE_AUTO_INSTALL=0 mise x opencode@2.7.0 -- opencode")
		);
		assert_eq!(configured.request("pi").map(|r| (r.name, r.op)), Some(("pi", Op::Install)));
		assert_eq!(configured.launch("pi", "wsl.exe"), None);
		assert_eq!(
			configured.request("vibe").map(|r| (r.name, r.op)),
			Some(("pypi:mistral-vibe", Op::Upgrade))
		);
		assert_eq!(
			configured.launch("vibe", "wsl.exe").as_deref(),
			Some("env MISE_AUTO_INSTALL=0 mise x pypi:mistral-vibe@3.2.10 -- vibe")
		);

		// Alternate backend specs and aliases match the same built-in agent ids.
		let aliases = Catalog::read(
			Host::Native,
			br#"{
				"aqua:google-antigravity/antigravity-cli": [{"version":"1.6.7","requested_version":"latest","installed":true}],
				"pipx:mistral-vibe": [{"version":"3.2.10","requested_version":"latest","installed":true}]
			}"#,
			b"[]",
		)
		.unwrap();
		assert_eq!(
			aliases.request("agy").map(|r| (r.name, r.op)),
			Some(("aqua:google-antigravity/antigravity-cli", Op::Upgrade))
		);
		assert_eq!(
			aliases.request("vibe").map(|r| (r.name, r.op)),
			Some(("pipx:mistral-vibe", Op::Upgrade))
		);

		// With mise active for other tools, every built-in in mise's registry
		// offers Add to mise; non-registry tools do not.
		let empty =
			Catalog::read(Host::Native, br#"{"node":[{"version":"24","installed":true}]}"#, b"[]")
				.unwrap();
		for (id, expected) in [
			("omp", "oh-my-pi"),
			("claude", "claude"),
			("codex", "codex"),
			("copilot", "copilot"),
			("agy", "antigravity-cli"),
			("opencode", "opencode"),
			("pi", "pi"),
		] {
			let req = empty
				.request(id)
				.unwrap_or_else(|| panic!("expected Add for {id}"));
			assert_eq!((req.id, req.name, req.op), (id, expected, Op::Use));
		}
		assert_eq!(empty.request("vibe"), None);
		assert_eq!(empty.request("ovnfs"), None);
		assert_eq!(empty.request("unknown"), None);
	}

	#[test]
	fn every_builtin_agent_and_managed_command_round_trips_through_mise() {
		let empty =
			Catalog::read(Host::Native, br#"{"node":[{"version":"24","installed":true}]}"#, b"[]")
				.unwrap();
		let expected_ids = crate::managed::TOOLS
			.iter()
			.filter(|tool| tool.command().is_some())
			.map(|tool| tool.name)
			.chain(stencil_acp::catalog::BUILTINS.iter().map(|b| b.id));
		for id in expected_ids {
			let spec = SPECS
				.iter()
				.find(|spec| spec.id == id)
				.unwrap_or_else(|| panic!("missing mise::SPECS entry for built-in CLI `{id}`"));
			let primary = spec.names[0];
			let listed = format!(
				r#"{{"{primary}":[{{"version":"1.2.3","requested_version":"latest","installed":true}}]}}"#
			);
			let catalog = Catalog::read(Host::Native, listed.as_bytes(), b"[]").unwrap();
			assert!(catalog.installed(id), "Catalog::read did not recognize `{primary}` for `{id}`");
			assert_eq!(catalog.request(id).map(|r| (r.name, r.op)), Some((primary, Op::Upgrade)));
			assert_eq!(
				catalog.launch(id, "/bin/zsh").as_deref(),
				Some(format!("env MISE_AUTO_INSTALL=0 mise x {primary}@1.2.3 -- {id}").as_str())
			);
			// Every Add target must also round-trip back through `Catalog::read`,
			// matching `Request::run`'s post-install verification.
			if let Some(add) = spec.add {
				assert_eq!(empty.request(id).map(|r| (r.name, r.op)), Some((add, Op::Use)));
				let added = format!(
					r#"{{"{add}":[{{"version":"1.2.3","requested_version":"latest","installed":true}}]}}"#
				);
				let after = Catalog::read(Host::Native, added.as_bytes(), b"[]").unwrap();
				assert!(after.installed(id), "Add target `{add}` is not recognized for `{id}`");
			}
		}
	}

	#[test]
	fn empty_or_unreadable_config_does_not_change_the_installer() {
		for (listed, config) in [
			(b"{}".as_slice(), b"[]".as_slice()),
			(b"broken", b"[]"),
			(br#"{"node":[{"version":"24","installed":true}]}"#, b"broken"),
		] {
			assert!(Catalog::read(Host::Native, listed, config).is_none());
		}
		let c =
			Catalog::read(Host::Native, br#"{"node":[{"version":"24","installed":true}]}"#, b"[]")
				.unwrap();
		assert!(owns(&OMP, None, false, Some(&c)));
		assert!(!owns(&OMP, None, true, Some(&c)));
		assert_eq!(c.request("omp").unwrap().args(), ["use", "--global"]);
	}

	#[test]
	fn an_uncached_request_cannot_be_overwritten_by_add_to_mise() {
		let c = Catalog::read(
			Host::Native,
			b"{}",
			br#"[{"path":"C:\\config\\mise\\config.toml","tools":["oh-my-pi","claude-code"]}]"#,
		)
		.unwrap();
		assert!(!c.installed("omp"));
		assert_eq!(c.request("omp").unwrap().op, Op::Install);
		let claude = c.request("claude").unwrap();
		assert_eq!((claude.op, claude.name), (Op::Install, "claude-code"));
		assert!(c.request("codex").unwrap().adds_config());
		// Not installed: nothing to launch, so no agent row either.
		assert_eq!(c.launch("omp", "/bin/zsh"), None);
	}

	#[test]
	fn an_installed_request_launches_its_exact_version_without_installing() {
		let c = Catalog::read(
			Host::Wsl,
			br#"{
				"oh-my-pi": [{"version":"19.8.12","requested_version":"19.8.12","installed":true}],
				"claude-code": [{"version":"2.1.358","requested_version":"latest","installed":true}],
				"copilot": [{"version":"system","requested_version":"system","installed":true}]
			}"#,
			b"[]",
		)
		.unwrap();
		assert_eq!(
			c.launch("omp", "wsl.exe").as_deref(),
			Some("env MISE_AUTO_INSTALL=0 mise x oh-my-pi@19.8.12 -- omp")
		);
		assert_eq!(
			c.launch("claude", "wsl.exe").as_deref(),
			Some("env MISE_AUTO_INSTALL=0 mise x claude-code@2.1.358 -- claude")
		);
		// `system` is whatever the PATH has: nothing of mise's to pin.
		assert_eq!(c.launch("copilot", "wsl.exe"), None);

		// Native shells format the env assignment for the configured shell.
		let native = Catalog::read(
			Host::Native,
			br#"{
				"oh-my-pi": [{"version":"19.8.12","requested_version":"19.8.12","installed":true}],
				"npm:@openai/codex": [{"version":"0.180.0","requested_version":"latest","installed":true}],
				"claude": [{"version":"1.0; rm -rf /","requested_version":"latest","installed":true}]
			}"#,
			b"[]",
		)
		.unwrap();
		assert_eq!(
			native.launch("omp", "/bin/zsh").as_deref(),
			Some("env MISE_AUTO_INSTALL=0 mise x oh-my-pi@19.8.12 -- omp")
		);
		assert_eq!(
			native.launch("omp", "pwsh.exe").as_deref(),
			Some("$env:MISE_AUTO_INSTALL='0'; mise x 'oh-my-pi@19.8.12' '--' omp")
		);
		assert_eq!(
			native.launch("codex", "powershell.exe").as_deref(),
			Some("$env:MISE_AUTO_INSTALL='0'; mise x 'npm:@openai/codex@0.180.0' '--' codex")
		);
		assert_eq!(
			native.launch("omp", "cmd.exe").as_deref(),
			Some(r#"set "MISE_AUTO_INSTALL=0" && mise x oh-my-pi@19.8.12 -- omp"#)
		);
		assert_eq!(
			native.launch("omp", "nu").as_deref(),
			Some("with-env {MISE_AUTO_INSTALL: '0'} { mise x 'oh-my-pi@19.8.12' -- omp }")
		);
		// Unsafe version strings are never interpolated into a shell command.
		assert_eq!(native.launch("claude", "/bin/zsh"), None);
	}

	#[test]
	fn higher_precedence_configs_uncached_tools_and_multi_version_arrays_are_respected() {
		// `config ls` lists higher-precedence files first (`config.local.toml`
		// before `config.toml`).
		let c = Catalog::read(
			Host::Native,
			b"{}",
			br#"[
				{"path":"/home/me/.config/mise/config.local.toml","tools":["github:can1357/oh-my-pi"]},
				{"path":"/home/me/.config/mise/config.toml","tools":["oh-my-pi"]}
			]"#,
		)
		.unwrap();
		assert_eq!(c.request("omp").unwrap().name, "github:can1357/oh-my-pi");
		assert!(c.status("omp").contains("config.local.toml"));

		// A global config whose only tools are uncached floating non-agent tools
		// still counts.
		let other = Catalog::read(
			Host::Native,
			b"{}",
			br#"[{"path":"/home/me/.config/mise/config.toml","tools":["node"]}]"#,
		)
		.unwrap();
		assert!(owns(&OMP, None, false, Some(&other)));

		// Multi-version arrays prefer an installed entry over an earlier
		// uninstalled one.
		let multi = Catalog::read(
			Host::Native,
			br#"{"oh-my-pi":[
				{"version":"19.8.10","requested_version":"19.8.10","installed":false},
				{"version":"19.8.12","requested_version":"19.8.12","installed":true}
			]}"#,
			b"[]",
		)
		.unwrap();
		assert!(multi.installed("omp"));
		assert_eq!(
			multi.launch("omp", "/bin/zsh").as_deref(),
			Some("env MISE_AUTO_INSTALL=0 mise x oh-my-pi@19.8.12 -- omp")
		);
	}

	#[test]
	fn a_custom_store_requires_a_matching_install_receipt() {
		let tmp = tempfile::tempdir().unwrap();
		let dir = tmp.path().join("custom/omp-123");
		std::fs::create_dir_all(&dir).unwrap();
		let file = dir.join("bin/omp.exe");
		let marker = dir.join(".mise-install.toml");
		std::fs::write(&marker, "dir = 'other'").unwrap();
		assert!(!receipt(&file));
		std::fs::write(&marker, "dir = 'omp-123'").unwrap();
		assert!(receipt(&file));
	}

	#[cfg(windows)]
	#[test]
	fn custom_shims_are_a_fallback_and_never_duplicated() {
		let tmp = tempfile::tempdir().unwrap();
		let shims = tmp.path().join("shims");
		std::fs::create_dir(&shims).unwrap();
		let vars = [(String::from("mise_shims_dir"), shims.display().to_string())];
		let path = with_shims(Some(&vars), OsString::from(r"C:\project\bin"));
		assert_eq!(std::env::split_paths(&path).collect::<Vec<_>>(), [
			PathBuf::from(r"C:\project\bin"),
			shims.clone()
		]);
		assert_eq!(with_shims(Some(&vars), path.clone()), path);
		// A trailing slash or forward slash is the same directory.
		let trailing = OsString::from(format!(r"C:\project\bin;{}\", shims.display()));
		assert_eq!(with_shims(Some(&vars), trailing.clone()), trailing);
	}
}
