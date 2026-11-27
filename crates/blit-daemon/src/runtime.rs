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
    /// A key the daemon does not know, or a section that is not a table, stops it from starting.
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
// before it starts (`not_understood`), and `deny_unknown_fields` refuses it
// again here, so a table that is not checked there still cannot drop one.
// Serde would also fill a struct from a list by position and drop what is
// left over; `not_understood` refuses a section that is not a table before
// any of them reads it (cr-r47-4).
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
/// wholly understand (daemon-config-unknown-key, cr-r47-4): a file that is
/// not TOML, a key or table that no struct above reads, a section written
/// as something other than the table it is read as, a value of the wrong
/// type, or a setting that has nothing to act on. A daemon that started on
/// such a file would leave out what it did not understand, and a misspelt
/// `read_only` would leave its module writable.
fn read_config_file(path: &Path) -> Result<RawConfig> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("failed to read config file {}", path.display()))?;
    let (keys, misshapen) = not_understood(&contents);
    if !keys.is_empty() || !misshapen.is_empty() {
        return Err(ConfigNotUnderstood {
            path: path.to_path_buf(),
            keys,
            misshapen,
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

/// What the daemon reads a section of the file as (cr-r47-4). Every section
/// is a table; `[[module]]`, the one array of tables, is an array whose
/// every element is a table. The keys of every section are values, never
/// tables (`a_table_written_for_any_key_of_a_section_is_refused`), so these
/// are the only places the file holds a table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SectionShape {
    Table,
    ArrayOfTables,
}

/// The shape the section `name` is read as.
fn section_shape(name: &str) -> SectionShape {
    if name == MODULE_TABLE {
        SectionShape::ArrayOfTables
    } else {
        SectionShape::Table
    }
}

/// What a value of the configuration file is written as, taken from the
/// file itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WrittenAs {
    String,
    Integer,
    Float,
    Boolean,
    Datetime,
    Array,
    /// `[[x]]`, or an inline array whose every element is a table.
    ArrayOfTables,
    Table,
}

impl WrittenAs {
    fn of(value: &DeValue<'_>) -> Self {
        match value {
            DeValue::String(_) => WrittenAs::String,
            DeValue::Integer(_) => WrittenAs::Integer,
            DeValue::Float(_) => WrittenAs::Float,
            DeValue::Boolean(_) => WrittenAs::Boolean,
            DeValue::Datetime(_) => WrittenAs::Datetime,
            DeValue::Array(items)
                if !items.is_empty()
                    && items
                        .iter()
                        .all(|item| matches!(item.get_ref(), DeValue::Table(_))) =>
            {
                WrittenAs::ArrayOfTables
            }
            DeValue::Array(_) => WrittenAs::Array,
            DeValue::Table(_) => WrittenAs::Table,
        }
    }
}

impl fmt::Display for WrittenAs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            WrittenAs::String => "a string",
            WrittenAs::Integer => "an integer",
            WrittenAs::Float => "a float",
            WrittenAs::Boolean => "a boolean",
            WrittenAs::Datetime => "a date-time",
            WrittenAs::Array => "an array",
            WrittenAs::ArrayOfTables => "an array of tables",
            WrittenAs::Table => "a table",
        })
    }
}

/// A section of the file, or one `[[module]]` of it, written as something
/// other than the table it is read as (cr-r47-4). Read as it is written, a
/// list would fill the section's keys by position and drop what is left
/// over: `jobs = [7, { extra = true }]` started a daemon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MisshapenSection {
    /// The section, as the top level of the file names it.
    pub(crate) section: &'static str,
    /// For one element of `[[module]]`, its place, counting from 1; `None`
    /// for the section as a whole.
    pub(crate) element: Option<usize>,
    /// What the file has there.
    pub(crate) found: WrittenAs,
    /// The file's line it is on, counting from 1.
    pub(crate) line: usize,
    /// What the section's table takes.
    pub(crate) takes: &'static [&'static str],
}

impl MisshapenSection {
    /// The shape the daemon reads this place of the file as.
    pub(crate) fn expected(&self) -> SectionShape {
        match self.element {
            Some(_) => SectionShape::Table,
            None => section_shape(self.section),
        }
    }
}

impl fmt::Display for MisshapenSection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let header = table_header(self.section);
        match (self.element, self.expected()) {
            (Some(number), _) => write!(
                f,
                "{header} #{number} is {}, and the daemon reads each {header} as a table",
                self.found
            )?,
            (None, SectionShape::Table) => write!(
                f,
                "`{}` is {}, and the daemon reads {header} as a table",
                self.section, self.found
            )?,
            (None, SectionShape::ArrayOfTables) => write!(
                f,
                "`{}` is {}, and the daemon reads {header} as an array of tables",
                self.section, self.found
            )?,
        }
        let (who, how) = match section_shape(self.section) {
            SectionShape::Table => (
                format!("{header} takes"),
                format!("write {header} on a line of its own, its keys on the lines below it"),
            ),
            SectionShape::ArrayOfTables => (
                format!("a {header} takes"),
                format!(
                    "write {header} on a line of its own above each {}'s keys",
                    self.section
                ),
            ),
        };
        write!(f, ": {how}\n    {who}: {}", self.takes.join(", "))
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
        UnknownKey {
            key: name.to_string(),
            shape,
            table,
            line: line_of(text, key.span().start),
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

/// The daemon's refusal of a configuration file it does not wholly
/// understand: keys it does not know, and sections of the wrong shape. Each
/// carries where it is and what it is; the text is for the operator.
#[derive(Debug)]
pub(crate) struct ConfigNotUnderstood {
    pub(crate) path: PathBuf,
    pub(crate) keys: Vec<UnknownKey>,
    pub(crate) misshapen: Vec<MisshapenSection>,
}

impl fmt::Display for ConfigNotUnderstood {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let keys = match self.keys.len() {
            0 => None,
            1 => Some("a key the daemon does not know".to_string()),
            count => Some(format!("{count} keys the daemon does not know")),
        };
        let misshapen = match self.misshapen.len() {
            0 => None,
            1 => Some("a section of the wrong shape".to_string()),
            count => Some(format!("{count} sections of the wrong shape")),
        };
        let what = match (keys, misshapen) {
            (Some(keys), Some(misshapen)) => format!("{keys} and {misshapen}"),
            (Some(one), None) | (None, Some(one)) => one,
            (None, None) => "nothing the daemon does not understand".to_string(),
        };
        write!(
            f,
            "config file {} has {what}; it does not start on a configuration it does not \
             understand",
            self.path.display()
        )?;
        let mut lines: Vec<(usize, &dyn fmt::Display)> = self
            .keys
            .iter()
            .map(|key| (key.line, key as &dyn fmt::Display))
            .chain(
                self.misshapen
                    .iter()
                    .map(|section| (section.line, section as &dyn fmt::Display)),
            )
            .collect();
        lines.sort_by_key(|(line, _)| *line);
        for (line, said) in lines {
            write!(f, "\n  line {line}: {said}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ConfigNotUnderstood {}

/// The file's line the byte `at` of `text` is on, counting from 1.
fn line_of(text: &str, at: usize) -> usize {
    1 + text.as_bytes()[..at.min(text.len())]
        .iter()
        .filter(|&&byte| byte == b'\n')
        .count()
}

/// Every key of `text` that no table of the configuration takes, and every
/// section written as something other than what it is read as
/// (`section_shape`), each in the order of the file. One rule for every
/// section: what the file has where a section is read must be a table, or
/// for `[[module]]` an array of tables; nothing is read from a section of
/// any other shape. A file that is not TOML yields none here: the typed
/// read that follows refuses it, with the line it fails on.
fn not_understood(text: &str) -> (Vec<UnknownKey>, Vec<MisshapenSection>) {
    let Ok(document) = DeTable::parse(text) else {
        return (Vec::new(), Vec::new());
    };
    let tables = keys_of::<RawConfig>();
    let mut found = Vec::new();
    let mut misshapen = Vec::new();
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
        let wrong = |element: Option<usize>, at: &toml::Spanned<DeValue<'_>>| MisshapenSection {
            section: table,
            element,
            found: WrittenAs::of(at.get_ref()),
            // A section's own value can span the file; its key says where
            // it is written. An element of `[[module]]` is where it starts.
            line: line_of(
                text,
                match element {
                    Some(_) => at.span().start,
                    None => key.span().start,
                },
            ),
            takes,
        };
        match (section_shape(table), value.get_ref()) {
            (SectionShape::Table, DeValue::Table(entries)) => {
                unknown_in(text, entries, &ConfigTable::Named(table), takes, &mut found);
            }
            (SectionShape::ArrayOfTables, DeValue::Array(elements)) => {
                for (index, element) in elements.iter().enumerate() {
                    let DeValue::Table(entries) = element.get_ref() else {
                        misshapen.push(wrong(Some(index + 1), element));
                        continue;
                    };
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
            _ => misshapen.push(wrong(None, value)),
        }
    }
    found.sort_by_key(|unknown| unknown.line);
    misshapen.sort_by_key(|section| section.line);
    (found, misshapen)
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

    /// The refusal of `args`' file, which must name the file, and its text.
    fn refusal(args: &DaemonArgs) -> (Vec<UnknownKey>, Vec<MisshapenSection>, String) {
        let error = load_runtime(args).expect_err("the daemon must refuse this file");
        let text = error.to_string();
        let refusal = error
            .downcast_ref::<ConfigNotUnderstood>()
            .unwrap_or_else(|| panic!("not the refusal of a file not understood: {error:#}"));
        assert_eq!(Some(&refusal.path), args.config.as_ref());
        let path = refusal.path.display().to_string();
        assert!(text.contains(&path), "the refusal names {path}: {text}");
        (refusal.keys.clone(), refusal.misshapen.clone(), text)
    }

    /// The unknown keys `args`' file is refused for, and the refusal's text.
    fn refused(args: &DaemonArgs) -> (Vec<UnknownKey>, String) {
        let (keys, misshapen, text) = refusal(args);
        assert_eq!(misshapen, vec![], "{text}");
        (keys, text)
    }

    /// The sections of the wrong shape `args`' file is refused for, and the
    /// refusal's text.
    fn misshapen(args: &DaemonArgs) -> (Vec<MisshapenSection>, String) {
        let (keys, misshapen, text) = refusal(args);
        assert_eq!(keys, vec![], "{text}");
        assert!(!misshapen.is_empty(), "{text}");
        (misshapen, text)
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
        assert!(error.downcast_ref::<ConfigNotUnderstood>().is_none());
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

    // cr-r47-4: a section written as a list was read by position, and what
    // was left over was dropped: `jobs = [7, { extra = true }]` started a
    // daemon (measured by the reviewer).

    #[test]
    fn the_measured_jobs_list_is_refused_naming_the_section_and_what_it_takes() {
        let (_dir, args) = config("jobs = [7, { extra = true }]\n");
        // The typed read alone takes this list, by position.
        let written = std::fs::read_to_string(args.config.as_ref().unwrap()).unwrap();
        assert_eq!(
            toml::from_str::<RawConfig>(&written)
                .expect("serde takes a list for a struct")
                .jobs
                .keep,
            Some(7)
        );
        let (misshapen, text) = misshapen(&args);
        assert_eq!(
            misshapen,
            vec![MisshapenSection {
                section: "jobs",
                element: None,
                found: WrittenAs::Array,
                line: 1,
                takes: keys_of::<RawJobsSection>(),
            }]
        );
        assert_eq!(misshapen[0].expected(), SectionShape::Table);
        assert_eq!(
            text,
            format!(
                "config file {} has a section of the wrong shape; it does not start on a \
                 configuration it does not understand\n  \
                 line 1: `jobs` is an array, and the daemon reads [jobs] as a table: write \
                 [jobs] on a line of its own, its keys on the lines below it\n    \
                 [jobs] takes: keep",
                args.config.as_ref().unwrap().display()
            )
        );
    }

    #[test]
    fn every_section_written_as_anything_but_what_it_is_read_as_is_refused() {
        // Lists the typed read alone would take by position, dropping the
        // last element: the faults this rule closes.
        let positional = [
            (
                "daemon",
                "daemon = [\"127.0.0.1\", 9555, \"hi\", true, \"nas\", {root}, false, false, \
                 \"extra\"]\n",
            ),
            (
                "delegation",
                "delegation = [true, [\"10.0.0.0/8\"], \"extra\"]\n",
            ),
            ("jobs", "jobs = [7, { extra = true }]\n"),
        ];
        for (section, text) in positional {
            let (_dir, args) = config(text);
            let written = std::fs::read_to_string(args.config.as_ref().unwrap()).unwrap();
            assert!(
                toml::from_str::<RawConfig>(&written).is_ok(),
                "the typed read alone takes {written}"
            );
            let (misshapen, said) = misshapen(&args);
            assert_eq!(
                misshapen
                    .iter()
                    .map(|m| (m.section, m.element, m.found))
                    .collect::<Vec<_>>(),
                vec![(section, None, WrittenAs::Array)],
                "{said}"
            );
        }

        // Every other shape, for every section the top level takes: the
        // rule is one, so each section must meet it the same way.
        let wrong_for_a_table = [
            ("\"x\"", WrittenAs::String),
            ("7", WrittenAs::Integer),
            ("7.5", WrittenAs::Float),
            ("true", WrittenAs::Boolean),
            ("1979-05-27T07:32:00Z", WrittenAs::Datetime),
            ("[]", WrittenAs::Array),
            ("[{ a = 1 }]", WrittenAs::ArrayOfTables),
        ];
        for &section in keys_of::<RawConfig>() {
            let mut cases: Vec<(String, WrittenAs, usize)> = Vec::new();
            for (value, found) in wrong_for_a_table {
                let shape_is_right = section_shape(section) == SectionShape::ArrayOfTables
                    && matches!(found, WrittenAs::Array | WrittenAs::ArrayOfTables);
                if !shape_is_right {
                    cases.push((format!("{section} = {value}\n"), found, 1));
                }
            }
            match section_shape(section) {
                SectionShape::Table => {
                    // `[[jobs]]`: a header of the other kind, on line 2.
                    cases.push((format!("\n[[{section}]]\n"), WrittenAs::ArrayOfTables, 2));
                }
                SectionShape::ArrayOfTables => {
                    cases.push((
                        format!("\n[{section}]\nname = \"m\"\npath = {{mod}}\n"),
                        WrittenAs::Table,
                        2,
                    ));
                    cases.push((
                        format!("{section} = {{ name = \"m\", path = {{mod}} }}\n"),
                        WrittenAs::Table,
                        1,
                    ));
                }
            }
            for (text, found, line) in cases {
                let (_dir, args) = config(&text);
                let (misshapen, said) = misshapen(&args);
                assert_eq!(
                    misshapen,
                    vec![MisshapenSection {
                        section,
                        element: None,
                        found,
                        line,
                        takes: table_keys(section),
                    }],
                    "{text}"
                );
                assert!(
                    said.contains(&format!("line {line}: `{section}` is {found}")),
                    "{said}"
                );
                let header = table_header(section);
                assert!(
                    said.contains(&format!("the daemon reads {header} as a")),
                    "{said}"
                );
                for key in table_keys(section) {
                    assert!(said.contains(key), "lists `{key}`: {said}");
                }
            }
        }
    }

    #[test]
    fn a_module_that_is_not_a_table_is_refused_by_its_place_and_the_others_still_checked() {
        // A module written as a list was read by position too.
        let positional = "module = [[\"m\", {mod}, \"c\", true, false, \"extra\"]]\n";
        let (_dir, args) = config(positional);
        let written = std::fs::read_to_string(args.config.as_ref().unwrap()).unwrap();
        assert_eq!(
            toml::from_str::<RawConfig>(&written)
                .expect("serde takes a list for a module")
                .modules[0]
                .name,
            "m"
        );
        let (misshapen, text) = misshapen(&args);
        assert_eq!(
            misshapen,
            vec![MisshapenSection {
                section: MODULE_TABLE,
                element: Some(1),
                found: WrittenAs::Array,
                line: 1,
                takes: keys_of::<RawModule>(),
            }]
        );
        assert!(
            text.contains(
                "line 1: [[module]] #1 is an array, and the daemon reads each [[module]] as a \
                 table: write [[module]] on a line of its own above each module's keys\n    \
                 a [[module]] takes: name, path, comment, read_only, delegation_allowed"
            ),
            "{text}"
        );

        // Each element is held to the rule by its place, and an element of
        // the right shape is still checked for keys the daemon does not know.
        let (_dir, args) = config(
            "module = [\n  { name = \"a\", path = {mod}, readonly = true },\n  \
             [\"b\", {mod}],\n  \"c\",\n]\n",
        );
        let (keys, misshapen, text) = refusal(&args);
        assert_eq!(
            keys.iter()
                .map(|key| (key.key.as_str(), &key.table, key.line))
                .collect::<Vec<_>>(),
            vec![(
                "readonly",
                &ConfigTable::Module {
                    number: 1,
                    name: Some("a".into())
                },
                2
            )],
            "{text}"
        );
        assert_eq!(
            misshapen
                .iter()
                .map(|m| (m.element, m.found, m.line))
                .collect::<Vec<_>>(),
            vec![
                (Some(2), WrittenAs::Array, 3),
                (Some(3), WrittenAs::String, 4)
            ],
            "{text}"
        );
        assert!(
            text.contains("has a key the daemon does not know and 2 sections of the wrong shape"),
            "{text}"
        );
        let at = |said: &str| text.find(said).unwrap_or_else(|| panic!("{said}: {text}"));
        assert!(
            at("line 2: unknown key `readonly`") < at("line 3: [[module]] #2 is an array")
                && at("line 3: [[module]] #2") < at("line 4: [[module]] #3 is a string"),
            "in the order of the file: {text}"
        );
    }

    #[test]
    fn a_section_written_inline_is_a_table_and_loads() {
        let (_dir, args) = config(
            "jobs = { keep = 3 }\ndaemon = { motd = \"hi\" }\n\
             delegation = { allow_delegated_pull = true }\n\
             module = [{ name = \"m\", path = {mod} }]\n",
        );
        let runtime = load_runtime(&args).expect("an inline table is a table");
        assert_eq!(runtime.jobs_keep, 3);
        assert_eq!(runtime.motd.as_deref(), Some("hi"));
        assert!(runtime.delegation.allow_delegated_pull);
        assert!(runtime.modules.contains_key("m"));
        // No module at all is an array of none.
        let (_dir, args) = config("module = []\n[daemon]\nroot = {root}\n");
        load_runtime(&args).expect("an empty array of modules is no module");
    }

    #[test]
    fn a_table_written_for_any_key_of_a_section_is_refused() {
        // The keys of every section are values: a table, or a list of
        // tables, where one is written is refused by its type, never read
        // in part. (Were a key of a section ever read as a table, this
        // fails, and `not_understood` must hold that table to its shape.)
        for &section in keys_of::<RawConfig>() {
            for &key in table_keys(section) {
                for value in ["{ a = 1 }", "{}", "[{ a = 1 }]"] {
                    let mut entries: Vec<String> = Vec::new();
                    if section == MODULE_TABLE {
                        for (required, given) in [("name", "\"m\""), ("path", "{mod}")] {
                            if required != key {
                                entries.push(format!("{required} = {given}"));
                            }
                        }
                    }
                    entries.push(format!("{key} = {value}"));
                    let text = format!("{}\n{}\n", table_header(section), entries.join("\n"));
                    let (_dir, args) = config(&text);
                    let error = load_runtime(&args)
                        .map(|_| ())
                        .expect_err(&format!("refused: {text}"));
                    assert!(
                        error.downcast_ref::<toml::de::Error>().is_some(),
                        "refused by the typed read: {error:#}\n{text}"
                    );
                }
            }
        }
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
