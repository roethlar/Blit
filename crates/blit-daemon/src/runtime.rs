use clap::Parser;
use eyre::{eyre, Context, Result};
use serde::de::{DeserializeOwned, Visitor};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use toml::de::{DeTable, DeValue};

use crate::delegation_gate::{parse_allow_entry, DelegationConfig};

#[derive(Debug, Clone)]
pub(crate) struct ModuleConfig {
    pub(crate) name: String,
    /// Effective filesystem path for this transfer. Mirrors the
    /// historical "module root" but may be mutated by the push
    /// handler to bake in a destination subpath (rsync-style "copy
    /// into here" semantics). Use `canonical_root` for F2
    /// containment checks — `path` may be munged.
    pub(crate) path: PathBuf,
    /// Canonicalized module root from config. Never mutated after
    /// runtime load. F2 containment checks resolve against this so
    /// daemon writes can't escape the original root even when
    /// `path` is rewritten with a destination subpath that contains
    /// (or eventually points through) on-disk symlinks.
    pub(crate) canonical_root: PathBuf,
    pub(crate) read_only: bool,
    pub(crate) _comment: Option<String>,
    /// Per-module narrowing override for delegated-pull
    /// (`[delegation]` master switch). Default true: when the daemon
    /// allows delegation globally, every module participates. Set to
    /// false on a specific module to opt that module out of being a
    /// delegation destination, e.g. for sensitive modules that must
    /// never be written by daemon-to-daemon transfers.
    ///
    /// The override can only narrow the daemon-wide policy, never
    /// widen it: if `allow_delegated_pull = false` daemon-wide, this
    /// flag has no effect and delegation remains denied.
    pub(crate) delegation_allowed: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RootExport {
    pub(crate) path: PathBuf,
    /// Canonicalized form of `path`; see `ModuleConfig::canonical_root`.
    pub(crate) canonical_root: PathBuf,
    pub(crate) read_only: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct RootSpec {
    pub(crate) path: PathBuf,
    pub(crate) read_only: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct MdnsConfig {
    pub(crate) disabled: bool,
    pub(crate) name: Option<String>,
}

#[derive(Debug)]
pub(crate) struct DaemonRuntime {
    pub(crate) bind_host: String,
    pub(crate) port: u16,
    pub(crate) modules: HashMap<String, ModuleConfig>,
    pub(crate) default_root: Option<RootExport>,
    pub(crate) mdns: MdnsConfig,
    pub(crate) motd: Option<String>,
    pub(crate) warnings: Vec<String>,
    /// Server-side checksums enabled (default: true)
    pub(crate) server_checksums_enabled: bool,
    /// Delegation gate config. `allow_delegated_pull` defaults to
    /// false; the operator must opt the daemon in (and may further
    /// constrain via `allowed_source_hosts`).
    pub(crate) delegation: DelegationConfig,
    /// `[jobs] keep`: how many finished job logs to keep (JOB_LOGS R7).
    pub(crate) jobs_keep: usize,
}

#[derive(Parser, Debug)]
#[command(
    name = "blit-daemon",
    version = blit_core::transfer_session::session_build_id(),
    about = "Remote transfer daemon for blit v2"
)]
pub(crate) struct DaemonArgs {
    /// Path to the daemon configuration file (TOML). Defaults to /etc/blit/config.toml when present.
    /// A key the daemon does not know stops it from starting.
    #[arg(long)]
    pub(crate) config: Option<PathBuf>,
    /// Host/IP address to bind (overrides config file)
    #[arg(long)]
    pub(crate) bind: Option<String>,
    /// Port to bind (overrides config file)
    #[arg(long)]
    pub(crate) port: Option<u16>,
    /// Exported root path for server:// when no modules are defined
    #[arg(long)]
    pub(crate) root: Option<PathBuf>,
    /// Disable mDNS advertisement even if enabled in config
    #[arg(long)]
    pub(crate) no_mdns: bool,
    /// Override the advertised mDNS instance name
    #[arg(long)]
    pub(crate) mdns_name: Option<String>,
    /// Force the daemon to use the gRPC data plane instead of TCP
    #[arg(long)]
    pub(crate) force_grpc_data: bool,
    /// Disable server-side checksum computation (clients will transfer files for local verification)
    #[arg(long)]
    pub(crate) no_server_checksums: bool,
    /// Enable internal RPC counters (push/pull/purge totals, active gauge,
    /// error counter). No exposure mechanism today; reserved for a future
    /// GUI/TUI gRPC `GetState`-style RPC. Off by default — atomic ops are
    /// skipped entirely when disabled.
    #[arg(long)]
    pub(crate) metrics: bool,
}

// Every struct below is the whole of what its table may hold
// (daemon-config-unknown-key): a key none of them reads stops the daemon
// before it starts (`unknown_keys`), and `deny_unknown_fields` refuses it
// again here, so a table that is not checked there still cannot drop one.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[serde(default)]
    daemon: RawDaemonSection,
    #[serde(default, rename = "module")]
    modules: Vec<RawModule>,
    #[serde(default)]
    delegation: RawDelegationSection,
    #[serde(default)]
    jobs: RawJobsSection,
}

/// `[jobs]` block from the daemon config (JOB_LOGS jl-1b).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawJobsSection {
    /// How many finished job logs to keep; the newest stay.
    keep: Option<usize>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDaemonSection {
    bind: Option<String>,
    port: Option<u16>,
    motd: Option<String>,
    no_mdns: Option<bool>,
    mdns_name: Option<String>,
    root: Option<PathBuf>,
    #[serde(default)]
    root_read_only: bool,
    #[serde(default)]
    no_server_checksums: bool,
}

/// `[delegation]` block from the daemon config. Default: feature off.
/// See `delegation_gate.rs` for matching semantics; entries are parsed
/// (and validated) at config load.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawDelegationSection {
    #[serde(default)]
    allow_delegated_pull: bool,
    #[serde(default)]
    allowed_source_hosts: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawModule {
    name: String,
    path: PathBuf,
    #[serde(default)]
    comment: Option<String>,
    #[serde(default)]
    read_only: bool,
    /// Per-module narrowing override. Defaults to true so existing
    /// configs unaffected. See `ModuleConfig::delegation_allowed`.
    #[serde(default = "default_true")]
    delegation_allowed: bool,
}

fn default_true() -> bool {
    true
}

/// Read the configuration file at `path`, refusing one the daemon does not
/// wholly understand (daemon-config-unknown-key): a file that is not TOML,
/// a key or table that no struct above reads, a value of the wrong type, or
/// a setting that has nothing to act on. A daemon that started on such a
/// file would leave out what it did not understand, and a misspelt
/// `read_only` would leave its module writable.
fn read_config_file(path: &Path) -> Result<RawConfig> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    let unknown = unknown_keys(&contents);
    if !unknown.is_empty() {
        return Err(UnknownConfigKeys {
            path: path.to_path_buf(),
            keys: unknown,
        }
        .into());
    }
    let raw = toml::from_str::<RawConfig>(&contents)
        .with_context(|| format!("failed to parse config file {}", path.display()))?;
    // With no root, `root_read_only` protects nothing; the daemon would
    // serve its working directory read-write when it has no module either.
    if raw.daemon.root_read_only && raw.daemon.root.is_none() {
        return Err(eyre!(
            "config file {}: [daemon] has root_read_only = true but no root, so there is no \
             root for it to make read-only (--root is always read-write); set root, or remove \
             root_read_only",
            path.display()
        ));
    }
    Ok(raw)
}

// ---------------------------------------------------------------
// Keys the daemon does not know (daemon-config-unknown-key).
// ---------------------------------------------------------------

/// The table of the file that holds one entry per module, written
/// `[[module]]`: the one array of tables; every other table is written once.
const MODULE_TABLE: &str = "module";

/// The keys a table of the configuration file takes: the field names serde
/// derives for the struct that reads it. The check for keys the daemon does
/// not know, its refusal and its suggestions all come from here, so the
/// structs above are the one list of what each table means.
fn keys_of<T: DeserializeOwned>() -> &'static [&'static str] {
    /// A deserializer that holds nothing and records the field names a
    /// derived struct hands to `deserialize_struct`.
    struct FieldNames(Option<&'static [&'static str]>);

    impl<'de> serde::Deserializer<'de> for &mut FieldNames {
        type Error = serde::de::value::Error;

        fn deserialize_any<V: Visitor<'de>>(self, _visitor: V) -> Result<V::Value, Self::Error> {
            Err(serde::de::Error::custom("not a struct"))
        }

        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _name: &'static str,
            fields: &'static [&'static str],
            _visitor: V,
        ) -> Result<V::Value, Self::Error> {
            self.0 = Some(fields);
            Err(serde::de::Error::custom("field names recorded"))
        }

        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }

    let mut names = FieldNames(None);
    // Reading stops at `deserialize_struct`; the error it returns is the
    // expected end, not a fault.
    let _ = T::deserialize(&mut names);
    names
        .0
        .expect("each table of the configuration file is read by a derived struct")
}

/// The keys the table `name` takes, for each table `RawConfig` reads; none
/// for a name it does not read.
fn table_keys(name: &str) -> &'static [&'static str] {
    match name {
        "daemon" => keys_of::<RawDaemonSection>(),
        MODULE_TABLE => keys_of::<RawModule>(),
        "delegation" => keys_of::<RawDelegationSection>(),
        "jobs" => keys_of::<RawJobsSection>(),
        _ => &[],
    }
}

/// How the file writes the table `name`: `[[module]]`, `[daemon]`.
fn table_header(name: &str) -> String {
    if name == MODULE_TABLE {
        format!("[[{name}]]")
    } else {
        format!("[{name}]")
    }
}

/// Where in the configuration file a key the daemon does not know sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConfigTable {
    /// Outside every table, where the tables themselves are named.
    TopLevel,
    /// `[daemon]`, `[delegation]` or `[jobs]`: a table written once.
    Named(&'static str),
    /// The `number`-th `[[module]]` of the file, counting from 1, with the
    /// name it gives when it gives one.
    Module { number: usize, name: Option<String> },
}

impl fmt::Display for ConfigTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConfigTable::TopLevel => f.write_str("the top level of the file"),
            ConfigTable::Named(name) => f.write_str(&table_header(name)),
            ConfigTable::Module {
                number,
                name: Some(name),
            } => write!(f, "[[module]] #{number} (name = {name:?})"),
            ConfigTable::Module { number, name: None } => write!(f, "[[module]] #{number}"),
        }
    }
}

/// How a key the daemon does not know is written: as a plain key, or as the
/// name of a table (`[x]`) or of an array of tables (`[[x]]`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KeyShape {
    Key,
    Table,
    ArrayOfTables,
}

/// One key of a configuration file that no table of it takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnknownKey {
    pub(crate) key: String,
    pub(crate) shape: KeyShape,
    pub(crate) table: ConfigTable,
    /// The file's line the key is on, counting from 1.
    pub(crate) line: usize,
    /// What `table` takes.
    pub(crate) takes: &'static [&'static str],
    /// A key `table` takes that is spelt nearly as `key` is. Only a hint:
    /// whether a key is refused never depends on it.
    pub(crate) closest: Option<&'static str>,
    /// Another table that takes exactly `key`. Only a hint, as `closest`.
    pub(crate) belongs_in: Option<&'static str>,
}

impl UnknownKey {
    fn new(
        text: &str,
        key: &toml::Spanned<toml::de::DeString<'_>>,
        value: &DeValue<'_>,
        table: ConfigTable,
        takes: &'static [&'static str],
    ) -> Self {
        let name: &str = key.get_ref();
        let shape = match value {
            DeValue::Table(_) => KeyShape::Table,
            DeValue::Array(items)
                if !items.is_empty()
                    && items
                        .iter()
                        .all(|item| matches!(item.get_ref(), DeValue::Table(_))) =>
            {
                KeyShape::ArrayOfTables
            }
            _ => KeyShape::Key,
        };
        let own = match &table {
            ConfigTable::TopLevel => None,
            ConfigTable::Named(own) => Some(*own),
            ConfigTable::Module { .. } => Some(MODULE_TABLE),
        };
        let belongs_in = (shape == KeyShape::Key)
            .then(|| {
                keys_of::<RawConfig>()
                    .iter()
                    .copied()
                    .filter(|other| Some(*other) != own)
                    .find(|other| table_keys(other).contains(&name))
            })
            .flatten();
        let start = key.span().start.min(text.len());
        UnknownKey {
            key: name.to_string(),
            shape,
            table,
            line: 1 + text.as_bytes()[..start]
                .iter()
                .filter(|&&byte| byte == b'\n')
                .count(),
            takes,
            closest: closest_key(name, takes),
            belongs_in,
        }
    }
}

impl fmt::Display for UnknownKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let top = self.table == ConfigTable::TopLevel;
        match (top, self.shape) {
            (true, KeyShape::Table) => write!(f, "unknown table [{}]", self.key)?,
            (true, KeyShape::ArrayOfTables) => write!(f, "unknown table [[{}]]", self.key)?,
            (true, KeyShape::Key) => {
                write!(f, "unknown key `{}` at the top level of the file", self.key)?
            }
            (false, _) => write!(f, "unknown key `{}` in {}", self.key, self.table)?,
        }
        match (top, self.closest) {
            (true, Some(closest)) => write!(f, "; did you mean {}?", table_header(closest))?,
            (false, Some(closest)) => write!(f, "; did you mean `{closest}`?")?,
            (_, None) => {}
        }
        if let Some(other) = self.belongs_in {
            write!(
                f,
                "; `{}` is a key of {header}: write it below the {header} header",
                self.key,
                header = table_header(other)
            )?;
        }
        let (who, takes): (String, Vec<String>) = match &self.table {
            ConfigTable::TopLevel => (
                "the top level of the file takes the tables".to_string(),
                self.takes.iter().map(|name| table_header(name)).collect(),
            ),
            ConfigTable::Named(name) => (
                format!("{} takes", table_header(name)),
                self.takes.iter().map(|key| key.to_string()).collect(),
            ),
            ConfigTable::Module { .. } => (
                "a [[module]] takes".to_string(),
                self.takes.iter().map(|key| key.to_string()).collect(),
            ),
        };
        write!(f, "\n    {who}: {}", takes.join(", "))
    }
}

/// The daemon's refusal of a configuration file with keys it does not
/// know. Each key carries where it is; the text is for the operator.
#[derive(Debug)]
pub(crate) struct UnknownConfigKeys {
    pub(crate) path: PathBuf,
    pub(crate) keys: Vec<UnknownKey>,
}

impl fmt::Display for UnknownConfigKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let what = match self.keys.len() {
            1 => "a key".to_string(),
            count => format!("{count} keys"),
        };
        write!(
            f,
            "config file {} has {what} the daemon does not know; it does not start on a \
             configuration it does not understand",
            self.path.display()
        )?;
        for key in &self.keys {
            write!(f, "\n  line {}: {key}", key.line)?;
        }
        Ok(())
    }
}

impl std::error::Error for UnknownConfigKeys {}

/// Every key of `text` that no table of the configuration takes, in the
/// order of the file. A file that is not TOML yields none here: the typed
/// read that follows refuses it, with the line it fails on.
fn unknown_keys(text: &str) -> Vec<UnknownKey> {
    let Ok(document) = DeTable::parse(text) else {
        return Vec::new();
    };
    let tables = keys_of::<RawConfig>();
    let mut found = Vec::new();
    for (key, value) in document.get_ref() {
        let name: &str = key.get_ref();
        let Some(&table) = tables.iter().find(|known| **known == name) else {
            found.push(UnknownKey::new(
                text,
                key,
                value.get_ref(),
                ConfigTable::TopLevel,
                tables,
            ));
            continue;
        };
        let takes = table_keys(table);
        match value.get_ref() {
            DeValue::Array(modules) if table == MODULE_TABLE => {
                for (index, module) in modules.iter().enumerate() {
                    if let DeValue::Table(entries) = module.get_ref() {
                        let name = entries
                            .get("name")
                            .and_then(|name| name.get_ref().as_str())
                            .map(str::to_string);
                        let at = ConfigTable::Module {
                            number: index + 1,
                            name,
                        };
                        unknown_in(text, entries, &at, takes, &mut found);
                    }
                }
            }
            DeValue::Table(entries) if table != MODULE_TABLE => {
                unknown_in(text, entries, &ConfigTable::Named(table), takes, &mut found);
            }
            // A table of the wrong shape is the typed read's to refuse.
            _ => {}
        }
    }
    found.sort_by_key(|unknown| unknown.line);
    found
}

/// Add each key of `entries` that `takes` does not name to `found`.
fn unknown_in(
    text: &str,
    entries: &DeTable<'_>,
    table: &ConfigTable,
    takes: &'static [&'static str],
    found: &mut Vec<UnknownKey>,
) {
    for (key, value) in entries {
        let name: &str = key.get_ref();
        if !takes.contains(&name) {
            found.push(UnknownKey::new(
                text,
                key,
                value.get_ref(),
                table.clone(),
                takes,
            ));
        }
    }
}

/// The known key spelt most nearly as `key` (two edits at most, ignoring
/// case), for the refusal's "did you mean".
fn closest_key(key: &str, known: &'static [&'static str]) -> Option<&'static str> {
    let key = key.to_lowercase();
    known
        .iter()
        .map(|candidate| (edit_distance(&key, candidate), *candidate))
        .filter(|(distance, _)| *distance <= 2)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

/// Levenshtein distance between `a` and `b`, counted in characters.
fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, from) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, to) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = if from == *to {
                diagonal
            } else {
                1 + diagonal.min(above).min(row[j])
            };
            diagonal = above;
        }
    }
    row[b.len()]
}

fn default_config_path() -> PathBuf {
    if cfg!(windows) {
        PathBuf::from(r"C:\ProgramData\Blit\config.toml")
    } else {
        PathBuf::from("/etc/blit/config.toml")
    }
}

pub(crate) fn load_runtime(args: &DaemonArgs) -> Result<DaemonRuntime> {
    let mut warnings = Vec::new();

    let config_path = if let Some(path) = &args.config {
        Some(path.clone())
    } else {
        let candidate = default_config_path();
        if candidate.exists() {
            Some(candidate)
        } else {
            None
        }
    };

    let raw = match &config_path {
        Some(path) => read_config_file(path)?,
        None => RawConfig::default(),
    };

    let bind_host = args
        .bind
        .clone()
        .or_else(|| raw.daemon.bind.clone())
        .unwrap_or_else(|| "0.0.0.0".to_string());
    let port = args
        .port
        .or(raw.daemon.port)
        .unwrap_or(blit_core::remote::endpoint::RemoteEndpoint::DEFAULT_PORT);

    let motd = raw.daemon.motd.clone();
    let mdns_disabled = if args.no_mdns {
        true
    } else {
        raw.daemon.no_mdns.unwrap_or(false)
    };
    let mdns_name = args.mdns_name.clone().or(raw.daemon.mdns_name.clone());
    let mdns = MdnsConfig {
        disabled: mdns_disabled,
        name: mdns_name,
    };

    // Server checksums: enabled by default, can be disabled via CLI or config
    let server_checksums_enabled = if args.no_server_checksums {
        false
    } else {
        !raw.daemon.no_server_checksums
    };

    // Parse delegation gate config first so an invalid CIDR / bad
    // hostname surfaces as a config-load error before we touch any
    // module paths. This is the §4.3.2 contract: invalid entries fail
    // config load loudly.
    let mut allowed_source_hosts = Vec::with_capacity(raw.delegation.allowed_source_hosts.len());
    for entry in &raw.delegation.allowed_source_hosts {
        let parsed = parse_allow_entry(entry).with_context(|| {
            format!(
                "failed to parse allowed_source_hosts entry '{}' in [delegation]",
                entry
            )
        })?;
        allowed_source_hosts.push(parsed);
    }
    let delegation = DelegationConfig {
        allow_delegated_pull: raw.delegation.allow_delegated_pull,
        allowed_source_hosts,
    };

    let mut modules = HashMap::new();
    for module in raw.modules {
        if module.name.trim().is_empty() {
            return Err(eyre!("module names cannot be empty"));
        }
        if modules.contains_key(&module.name) {
            return Err(eyre!("duplicate module '{}' in config", module.name));
        }
        let canonical = fs::canonicalize(&module.path).with_context(|| {
            format!(
                "failed to resolve path '{}' for module '{}'",
                module.path.display(),
                module.name
            )
        })?;
        modules.insert(
            module.name.clone(),
            ModuleConfig {
                name: module.name,
                path: canonical.clone(),
                canonical_root: canonical,
                read_only: module.read_only,
                _comment: module.comment,
                delegation_allowed: module.delegation_allowed,
            },
        );
    }

    let mut root_spec = if let Some(cli_root) = &args.root {
        Some(RootSpec {
            path: cli_root.clone(),
            read_only: false,
        })
    } else if let Some(cfg_root) = raw.daemon.root.clone() {
        Some(RootSpec {
            path: cfg_root,
            read_only: raw.daemon.root_read_only,
        })
    } else {
        None
    };

    let mut default_root = None;

    if modules.is_empty() {
        let chosen = if let Some(spec) = root_spec.take() {
            spec
        } else {
            let cwd = std::env::current_dir().context("failed to determine working directory")?;
            warnings.push(format!(
                "no modules configured; exporting working directory {} as 'default'",
                cwd.display()
            ));
            RootSpec {
                path: cwd,
                read_only: false,
            }
        };
        let canonical = fs::canonicalize(&chosen.path).with_context(|| {
            format!(
                "failed to resolve default export path '{}'",
                chosen.path.display()
            )
        })?;
        modules.insert(
            "default".to_string(),
            ModuleConfig {
                name: "default".to_string(),
                path: canonical.clone(),
                canonical_root: canonical.clone(),
                read_only: chosen.read_only,
                _comment: None,
                // Implicit "default" module follows the daemon-wide
                // delegation policy without further narrowing.
                delegation_allowed: true,
            },
        );
        default_root = Some(RootExport {
            path: canonical.clone(),
            canonical_root: canonical,
            read_only: chosen.read_only,
        });
    } else if let Some(spec) = root_spec {
        let canonical = fs::canonicalize(&spec.path).with_context(|| {
            format!(
                "failed to resolve root export path '{}'",
                spec.path.display()
            )
        })?;
        default_root = Some(RootExport {
            path: canonical.clone(),
            canonical_root: canonical,
            read_only: spec.read_only,
        });
    } else if !modules.contains_key("default") {
        warnings.push(
            "no default root configured; server:// requests will be rejected until --root or config root is provided"
                .to_string(),
        );
    }

    Ok(DaemonRuntime {
        bind_host,
        port,
        modules,
        default_root,
        mdns,
        motd,
        warnings,
        server_checksums_enabled,
        delegation,
        jobs_keep: raw.jobs.keep.unwrap_or(blit_core::job_log::DEFAULT_KEEP),
    })
}

#[cfg(test)]
mod delegation_config_tests {
    //! Tests pinning that bad delegation-gate config fails config
    //! load loudly (Phase 1 unit-test list, R23-F3 contract).
    use super::*;
    use std::io::Write;
    use tempfile::TempDir;

    fn with_config(toml: &str) -> (TempDir, DaemonArgs) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("config.toml");
        let mut f = std::fs::File::create(&cfg_path).expect("create config");
        f.write_all(toml.as_bytes()).expect("write config");
        let args = DaemonArgs {
            config: Some(cfg_path),
            bind: None,
            port: None,
            root: Some(dir.path().to_path_buf()),
            no_mdns: true,
            mdns_name: None,
            force_grpc_data: false,
            no_server_checksums: false,
            metrics: false,
        };
        (dir, args)
    }

    #[test]
    fn invalid_cidr_fails_config_load() {
        let toml = r#"
            [delegation]
            allow_delegated_pull = true
            allowed_source_hosts = ["10.0.0.0/99"]
        "#;
        let (_dir, args) = with_config(toml);
        let err = load_runtime(&args).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("invalid CIDR") || msg.contains("allowed_source_hosts"),
            "expected CIDR-related config error, got: {msg}"
        );
    }

    #[test]
    fn empty_allowlist_entry_fails_config_load() {
        let toml = r#"
            [delegation]
            allow_delegated_pull = true
            allowed_source_hosts = ["", "10.0.0.0/8"]
        "#;
        let (_dir, args) = with_config(toml);
        let err = load_runtime(&args).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("empty entry") || msg.contains("allowed_source_hosts"),
            "expected empty-entry rejection, got: {msg}"
        );
    }

    #[test]
    fn valid_cidr_and_hostname_load_cleanly() {
        let toml = r#"
            [delegation]
            allow_delegated_pull = true
            allowed_source_hosts = ["10.0.0.0/8", "server-a.lan", "[::1]"]
        "#;
        let (_dir, args) = with_config(toml);
        let runtime = load_runtime(&args).expect("config loads");
        assert!(runtime.delegation.allow_delegated_pull);
        assert_eq!(runtime.delegation.allowed_source_hosts.len(), 3);
    }

    #[test]
    fn delegation_block_omitted_defaults_to_disabled() {
        // Existing configs without [delegation] still load.
        let toml = "";
        let (_dir, args) = with_config(toml);
        let runtime = load_runtime(&args).expect("default load");
        assert!(!runtime.delegation.allow_delegated_pull);
        assert!(runtime.delegation.allowed_source_hosts.is_empty());
    }

    #[test]
    fn per_module_delegation_allowed_defaults_true() {
        // A module without an explicit `delegation_allowed` setting
        // follows the daemon-wide policy without further narrowing.
        let dir = tempfile::tempdir().expect("tempdir");
        let mod_path = dir.path().join("mod1");
        std::fs::create_dir_all(&mod_path).expect("create module dir");
        let cfg_path = dir.path().join("config.toml");
        let toml = format!(
            r#"
                [[module]]
                name = "alpha"
                path = {path:?}
            "#,
            path = mod_path.canonicalize().unwrap().to_str().unwrap()
        );
        std::fs::write(&cfg_path, toml).expect("write config");
        let args = DaemonArgs {
            config: Some(cfg_path),
            bind: None,
            port: None,
            root: None,
            no_mdns: true,
            mdns_name: None,
            force_grpc_data: false,
            no_server_checksums: false,
            metrics: false,
        };
        let runtime = load_runtime(&args).expect("config loads");
        assert!(runtime.modules["alpha"].delegation_allowed);
    }

    #[test]
    fn per_module_delegation_allowed_can_opt_out() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mod_path = dir.path().join("mod1");
        std::fs::create_dir_all(&mod_path).expect("create module dir");
        let cfg_path = dir.path().join("config.toml");
        let toml = format!(
            r#"
                [[module]]
                name = "alpha"
                path = {path:?}
                delegation_allowed = false
            "#,
            path = mod_path.canonicalize().unwrap().to_str().unwrap()
        );
        std::fs::write(&cfg_path, toml).expect("write config");
        let args = DaemonArgs {
            config: Some(cfg_path),
            bind: None,
            port: None,
            root: None,
            no_mdns: true,
            mdns_name: None,
            force_grpc_data: false,
            no_server_checksums: false,
            metrics: false,
        };
        let runtime = load_runtime(&args).expect("config loads");
        assert!(!runtime.modules["alpha"].delegation_allowed);
    }

    #[test]
    fn jobs_keep_defaults_to_fifty_and_reads_the_config() {
        let (_dir, args) = with_config("");
        assert_eq!(load_runtime(&args).expect("default load").jobs_keep, 50);
        let (_dir, args) = with_config("[jobs]\nkeep = 7\n");
        assert_eq!(load_runtime(&args).expect("config loads").jobs_keep, 7);
    }
}

#[cfg(test)]
mod unknown_key_tests {
    //! daemon-config-unknown-key: a configuration file with a key the
    //! daemon does not know stops it before it starts, naming the key, the
    //! table it is in and the file. Measured before the fix: a module with
    //! `readonly = true` took pushes, and the daemon said nothing.
    use super::*;
    use std::collections::BTreeSet;
    use tempfile::TempDir;

    /// `text` as `config.toml` in a new directory holding `mod/` and
    /// `root/`, written into `text` as `{mod}` and `{root}`, and the
    /// arguments that load it.
    fn config(text: &str) -> (TempDir, DaemonArgs) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut text = text.to_string();
        for name in ["mod", "root"] {
            let path = dir.path().join(name);
            std::fs::create_dir_all(&path).expect("create dir");
            let quoted = toml::Value::String(path.to_str().expect("utf-8 path").to_string());
            text = text.replace(&format!("{{{name}}}"), &quoted.to_string());
        }
        let cfg_path = dir.path().join("config.toml");
        std::fs::write(&cfg_path, text).expect("write config");
        let args = DaemonArgs {
            config: Some(cfg_path),
            bind: None,
            port: None,
            root: None,
            no_mdns: false,
            mdns_name: None,
            force_grpc_data: false,
            no_server_checksums: false,
            metrics: false,
        };
        (dir, args)
    }

    /// The unknown keys `args`' file is refused for, and the refusal's text,
    /// which must name the file.
    fn refused(args: &DaemonArgs) -> (Vec<UnknownKey>, String) {
        let error = load_runtime(args).expect_err("the daemon must refuse this file");
        let text = error.to_string();
        let refusal = error
            .downcast_ref::<UnknownConfigKeys>()
            .unwrap_or_else(|| panic!("not the unknown-key refusal: {error:#}"));
        assert_eq!(Some(&refusal.path), args.config.as_ref());
        let path = refusal.path.display().to_string();
        assert!(text.contains(&path), "the refusal names {path}: {text}");
        (refusal.keys.clone(), text)
    }

    #[test]
    fn a_misspelt_read_only_is_refused_naming_the_key_the_module_and_the_file() {
        let (_dir, args) = config("[[module]]\nname = \"backup\"\npath = {mod}\nreadonly = true\n");
        let (keys, text) = refused(&args);
        assert_eq!(
            keys,
            vec![UnknownKey {
                key: "readonly".into(),
                shape: KeyShape::Key,
                table: ConfigTable::Module {
                    number: 1,
                    name: Some("backup".into()),
                },
                line: 4,
                takes: keys_of::<RawModule>(),
                closest: Some("read_only"),
                belongs_in: None,
            }]
        );
        assert_eq!(
            text,
            format!(
                "config file {} has a key the daemon does not know; it does not start on a \
                 configuration it does not understand\n  \
                 line 4: unknown key `readonly` in [[module]] #1 (name = \"backup\"); did you \
                 mean `read_only`?\n    \
                 a [[module]] takes: name, path, comment, read_only, delegation_allowed",
                args.config.as_ref().unwrap().display()
            )
        );
    }

    #[test]
    fn an_unknown_key_in_any_table_is_refused_naming_key_table_and_what_it_takes() {
        let cases = [
            ("", ConfigTable::TopLevel),
            ("[daemon]\n", ConfigTable::Named("daemon")),
            (
                "[[module]]\nname = \"m\"\npath = {mod}\n",
                ConfigTable::Module {
                    number: 1,
                    name: Some("m".into()),
                },
            ),
            ("[delegation]\n", ConfigTable::Named("delegation")),
            ("[jobs]\n", ConfigTable::Named("jobs")),
        ];
        // Every table the code reads is a case here: a table added later
        // must be added above too.
        let covered: BTreeSet<&str> = cases
            .iter()
            .filter_map(|(_, table)| match table {
                ConfigTable::TopLevel => None,
                ConfigTable::Named(name) => Some(*name),
                ConfigTable::Module { .. } => Some(MODULE_TABLE),
            })
            .collect();
        assert_eq!(
            covered,
            keys_of::<RawConfig>()
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
        );
        for (header, table) in cases {
            let (_dir, args) = config(&format!("{header}bogus_setting = 1\n"));
            let (keys, text) = refused(&args);
            assert_eq!(keys.len(), 1, "{text}");
            let unknown = &keys[0];
            assert_eq!(unknown.key, "bogus_setting", "{text}");
            assert_eq!(unknown.table, table, "{text}");
            assert_eq!(unknown.closest, None, "no hint is needed to refuse: {text}");
            assert!(text.contains("unknown key `bogus_setting`"), "{text}");
            assert!(text.contains(&table.to_string()), "names {table}: {text}");
            let takes = match &table {
                ConfigTable::TopLevel => keys_of::<RawConfig>(),
                ConfigTable::Named(name) => table_keys(name),
                ConfigTable::Module { .. } => table_keys(MODULE_TABLE),
            };
            assert!(!takes.is_empty());
            assert_eq!(unknown.takes, takes);
            for key in takes {
                assert!(text.contains(key), "lists `{key}`: {text}");
            }
        }
    }

    #[test]
    fn an_unknown_or_misspelt_table_is_refused() {
        let (_dir, args) = config("[mdns]\nname = \"nas\"\n");
        let (keys, text) = refused(&args);
        assert_eq!(keys.len(), 1, "{text}");
        assert_eq!(
            (keys[0].key.as_str(), keys[0].shape, &keys[0].table),
            ("mdns", KeyShape::Table, &ConfigTable::TopLevel)
        );
        assert!(text.contains("unknown table [mdns]"), "{text}");
        assert!(
            text.contains("[daemon], [[module]], [delegation], [jobs]"),
            "{text}"
        );

        let (_dir, args) = config("[deamon]\nport = 9031\n");
        let (keys, text) = refused(&args);
        assert_eq!(keys[0].closest, Some("daemon"), "{text}");
        assert!(text.contains("did you mean [daemon]?"), "{text}");

        let (_dir, args) = config("[[modules]]\nname = \"m\"\npath = {mod}\n");
        let (keys, text) = refused(&args);
        assert_eq!(keys[0].shape, KeyShape::ArrayOfTables, "{text}");
        assert!(
            text.contains("unknown table [[modules]]; did you mean [[module]]?"),
            "{text}"
        );
    }

    #[test]
    fn a_key_in_the_wrong_table_is_refused_and_told_where_it_belongs() {
        // Written before any header, `port` is no part of [daemon].
        let (_dir, args) = config("port = 9031\n[daemon]\nbind = \"127.0.0.1\"\n");
        let (keys, text) = refused(&args);
        assert_eq!(keys[0].belongs_in, Some("daemon"), "{text}");
        assert!(text.contains("`port` is a key of [daemon]"), "{text}");

        // Below a module's header, a key is the module's.
        let (_dir, args) = config("[[module]]\nname = \"m\"\npath = {mod}\nport = 9031\n");
        let (keys, text) = refused(&args);
        assert_eq!(keys[0].belongs_in, Some("daemon"), "{text}");
        assert!(text.contains("in [[module]] #1 (name = \"m\")"), "{text}");
    }

    #[test]
    fn every_unknown_key_is_named_in_file_order_and_a_module_by_its_place() {
        let (_dir, args) = config(
            "[daemon]\nprot = 9031\n\
             [[module]]\nname = \"a\"\npath = {mod}\n\
             [[module]]\npath = {mod}\nRead_Only = true\n\
             [jobs]\nkeeps = 3\n",
        );
        let (keys, text) = refused(&args);
        let found: Vec<(&str, &ConfigTable, usize, Option<&str>)> = keys
            .iter()
            .map(|key| (key.key.as_str(), &key.table, key.line, key.closest))
            .collect();
        assert_eq!(
            found,
            vec![
                ("prot", &ConfigTable::Named("daemon"), 2, Some("port")),
                (
                    "Read_Only",
                    &ConfigTable::Module {
                        number: 2,
                        name: None
                    },
                    8,
                    Some("read_only")
                ),
                ("keeps", &ConfigTable::Named("jobs"), 10, Some("keep")),
            ],
            "{text}"
        );
        assert!(
            text.contains("has 3 keys the daemon does not know"),
            "{text}"
        );
        assert!(
            text.contains("unknown key `Read_Only` in [[module]] #2; did you mean `read_only`?"),
            "{text}"
        );
    }

    #[test]
    fn every_key_the_code_reads_loads_and_takes_effect() {
        let text = "\
[daemon]
bind = \"127.0.0.1\"
port = 9555
motd = \"hello\"
no_mdns = true
mdns_name = \"nas\"
root = {root}
root_read_only = true
no_server_checksums = true

[[module]]
name = \"backup\"
path = {mod}
read_only = true
comment = \"kept for people\"
delegation_allowed = false

[delegation]
allow_delegated_pull = true
allowed_source_hosts = [\"10.0.0.0/8\"]

[jobs]
keep = 7
";
        let (dir, args) = config(text);
        // This file names every key each table takes, and no other: a key
        // added to the code must be added here, where it is shown to load.
        let written: toml::Table =
            toml::from_str(&std::fs::read_to_string(args.config.as_ref().unwrap()).unwrap())
                .expect("TOML");
        assert_eq!(
            written.keys().map(String::as_str).collect::<BTreeSet<_>>(),
            keys_of::<RawConfig>()
                .iter()
                .copied()
                .collect::<BTreeSet<_>>()
        );
        for (table, value) in &written {
            let entries = match value {
                toml::Value::Array(modules) => modules[0].as_table().expect("a module table"),
                other => other.as_table().expect("a table"),
            };
            assert_eq!(
                entries.keys().map(String::as_str).collect::<BTreeSet<_>>(),
                table_keys(table).iter().copied().collect::<BTreeSet<_>>(),
                "the keys of [{table}]"
            );
        }

        let runtime = load_runtime(&args).expect("every key the code reads loads");
        assert_eq!(runtime.bind_host, "127.0.0.1");
        assert_eq!(runtime.port, 9555);
        assert_eq!(runtime.motd.as_deref(), Some("hello"));
        assert!(runtime.mdns.disabled);
        assert_eq!(runtime.mdns.name.as_deref(), Some("nas"));
        let root = runtime.default_root.as_ref().expect("the root is served");
        assert_eq!(root.path, dir.path().join("root").canonicalize().unwrap());
        assert!(root.read_only);
        assert!(!runtime.server_checksums_enabled);
        let module = &runtime.modules["backup"];
        assert_eq!(module.path, dir.path().join("mod").canonicalize().unwrap());
        assert!(module.read_only);
        assert_eq!(module._comment.as_deref(), Some("kept for people"));
        assert!(!module.delegation_allowed);
        assert!(runtime.delegation.allow_delegated_pull);
        assert_eq!(runtime.delegation.allowed_source_hosts.len(), 1);
        assert_eq!(runtime.jobs_keep, 7);
    }

    #[test]
    fn nonsense_of_other_kinds_is_refused_too() {
        // The wrong type, a module named twice: refused before this fix
        // as well; pinned so they stay refused.
        let (_dir, args) = config("[[module]]\nname = \"m\"\npath = {mod}\nread_only = \"yes\"\n");
        let error = format!("{:#}", load_runtime(&args).unwrap_err());
        assert!(error.contains("expected a boolean"), "{error}");
        let (_dir, args) = config(
            "[[module]]\nname = \"m\"\npath = {mod}\n[[module]]\nname = \"m\"\npath = {mod}\n",
        );
        let error = format!("{:#}", load_runtime(&args).unwrap_err());
        assert!(error.contains("duplicate module 'm'"), "{error}");

        // `root_read_only = true` with no root protected nothing, and with
        // no module the daemon then served its working directory writable.
        let (_dir, args) = config("[daemon]\nroot_read_only = true\n");
        let error = load_runtime(&args).unwrap_err();
        assert!(error.downcast_ref::<UnknownConfigKeys>().is_none());
        let error = error.to_string();
        assert!(
            error.contains("root_read_only = true but no root"),
            "{error}"
        );
        assert!(
            error.contains(&args.config.as_ref().unwrap().display().to_string()),
            "{error}"
        );
        let (_dir, args) =
            config("[daemon]\nroot_read_only = false\n[[module]]\nname = \"m\"\npath = {mod}\n");
        load_runtime(&args).expect("root_read_only = false promises nothing");
    }

    #[test]
    fn the_closest_key_is_a_hint_within_two_edits() {
        assert_eq!(edit_distance("readonly", "read_only"), 1);
        assert_eq!(edit_distance("", "keep"), 4);
        assert_eq!(edit_distance("deamon", "daemon"), 2);
        let module = keys_of::<RawModule>();
        assert_eq!(closest_key("readonly", module), Some("read_only"));
        assert_eq!(closest_key("READ_ONLY", module), Some("read_only"));
        assert_eq!(closest_key("bogus_key", module), None);
    }
}

#[cfg(test)]
mod cli_surface_tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn version_reports_the_exact_session_build_identity() {
        let error = DaemonArgs::try_parse_from(["blit-daemon", "--version"])
            .expect_err("--version exits through clap's display path");
        assert_eq!(error.kind(), ErrorKind::DisplayVersion);
        assert_eq!(
            error.to_string().trim(),
            format!(
                "blit-daemon {}",
                blit_core::transfer_session::session_build_id()
            )
        );
    }
}
