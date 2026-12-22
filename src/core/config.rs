//! The configuration file: reading, checking, and the few edits that the menu makes.

use std::fmt;
use std::ops::Range;
use toml_edit::{Document, DocumentMut, Item, TableLike, value};

pub const MAX_LANES: usize = 32;
pub const MAX_CHANNELS: usize = 64;
const DEFAULT_MARGIN_MS: f64 = 1.0;

/// An error with the line it was found in.
#[derive(Clone, Debug, PartialEq)]
pub struct ConfigError {
    pub line: usize,
    pub message: String,
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

/// The four-character codes of an Audio Unit: type, subtype, manufacturer.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PluginId(pub [u32; 3]);

impl PluginId {
    pub fn parse(text: &str) -> Option<Self> {
        let mut codes = [0; 3];
        let mut parts = text.split('/');
        for code in &mut codes {
            let bytes: [u8; 4] = parts.next()?.as_bytes().try_into().ok()?;
            *code = u32::from_be_bytes(bytes);
        }
        parts.next().is_none().then_some(Self(codes))
    }

    pub fn kind(&self) -> [u8; 4] {
        self.0[0].to_be_bytes()
    }
}

impl fmt::Display for PluginId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let [a, b, c] = self.0.map(|code| String::from_utf8_lossy(&code.to_be_bytes()).into_owned());
        write!(f, "{a}/{b}/{c}")
    }
}

impl fmt::Debug for PluginId {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{self}")
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceConfig {
    /// The name used in the lanes.
    pub alias: String,
    pub uid: Option<String>,
    pub name: Option<String>,
    pub buffer: Option<u32>,
    pub sample_rate: Option<f64>,
}

impl DeviceConfig {
    /// How the menu calls it.
    pub fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.alias)
    }
}

/// A channel of a device; `device` is an index into [`Config::devices`], channels count from 0 here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Port {
    pub device: usize,
    pub channel: usize,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OutputConfig {
    pub to: Port,
    /// Lane channel, from 0.
    pub from: usize,
    pub gain_db: f64,
}

impl OutputConfig {
    /// Exactly 1 for 0 dB.
    pub fn gain(&self) -> f32 {
        if self.gain_db == 0.0 { 1.0 } else { 10f64.powf(self.gain_db / 20.0) as f32 }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct PluginConfig {
    pub id: PluginId,
    pub bypass: bool,
    pub channels_out: Option<usize>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct LaneConfig {
    pub name: String,
    pub enabled: bool,
    pub margin_ms: f64,
    pub inputs: Vec<Port>,
    pub plugins: Vec<PluginConfig>,
    pub outputs: Vec<OutputConfig>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub devices: Vec<DeviceConfig>,
    pub lanes: Vec<LaneConfig>,
}

impl Config {
    pub fn lane(&self, name: &str) -> Option<&LaneConfig> {
        self.lanes.iter().find(|l| l.name == name)
    }

    pub fn lane_mut(&mut self, name: &str) -> Option<&mut LaneConfig> {
        self.lanes.iter_mut().find(|l| l.name == name)
    }

    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let parser = Parser { text };
        let document = Document::parse(text)
            .map_err(|e| parser.error(e.span(), e.message().lines().next().unwrap_or("not valid TOML")))?;
        parser.config(document.as_table())
    }
}

/// The part of a lane name that goes into file names.
pub fn file_name(lane: &str) -> String {
    let safe = |c: char| if c.is_alphanumeric() || " -_".contains(c) { c } else { '_' };
    lane.chars().map(safe).collect()
}

struct Parser<'a> {
    text: &'a str,
}

type Parsed<T> = Result<T, ConfigError>;

impl Parser<'_> {
    fn error(&self, span: Option<Range<usize>>, message: impl Into<String>) -> ConfigError {
        let start = span.map_or(0, |s| s.start).min(self.text.len());
        let line = self.text.as_bytes()[..start].iter().filter(|b| **b == b'\n').count() + 1;
        ConfigError { line, message: message.into() }
    }

    fn fail<T>(&self, item: &Item, message: impl Into<String>) -> Parsed<T> {
        Err(self.error(item.span(), message))
    }

    /// Finds typing errors in keys.
    fn check_keys(&self, table: &dyn TableLike, known: &[&str]) -> Parsed<()> {
        for (name, item) in table.iter() {
            if !known.contains(&name) {
                let span = table.get_key_value(name).and_then(|(k, _)| k.span()).or(item.span());
                let known = known.join(", ");
                return Err(self.error(span, format!("unknown key \"{name}\", expected one of: {known}")));
            }
        }
        Ok(())
    }

    fn table<'i>(&self, item: &'i Item, what: &str) -> Parsed<&'i dyn TableLike> {
        item.as_table_like().map_or_else(|| self.fail(item, format!("{what} must be a table")), Ok)
    }

    fn string(&self, table: &dyn TableLike, key: &str) -> Parsed<Option<String>> {
        table.get(key).map(|i| self.as_string(i, key)).transpose()
    }

    fn as_string(&self, item: &Item, what: &str) -> Parsed<String> {
        match item.as_str() {
            Some(text) if !text.trim().is_empty() => Ok(text.to_string()),
            _ => self.fail(item, format!("{what} must be a text")),
        }
    }

    fn bool(&self, table: &dyn TableLike, key: &str, default: bool) -> Parsed<bool> {
        let Some(item) = table.get(key) else { return Ok(default) };
        item.as_bool().map_or_else(|| self.fail(item, format!("{key} must be true or false")), Ok)
    }

    fn number(&self, table: &dyn TableLike, key: &str, range: Range<f64>) -> Parsed<Option<f64>> {
        let Some(item) = table.get(key) else { return Ok(None) };
        let number = item.as_float().or_else(|| item.as_integer().map(|i| i as f64));
        match number {
            Some(number) if number >= range.start && number <= range.end => Ok(Some(number)),
            _ => self.fail(item, format!("{key} must be a number from {} to {}", range.start, range.end)),
        }
    }

    fn whole(&self, table: &dyn TableLike, key: &str, range: Range<i64>) -> Parsed<Option<usize>> {
        let Some(item) = table.get(key) else { return Ok(None) };
        match item.as_integer() {
            Some(number) if number >= range.start && number <= range.end => Ok(Some(number as usize)),
            _ => {
                self.fail(item, format!("{key} must be a whole number from {} to {}", range.start, range.end))
            }
        }
    }

    /// The entries of `[[key]]` or `key = [...]`.
    fn list<'i>(&self, table: &'i dyn TableLike, key: &str) -> Parsed<Vec<Item>>
    where
        Self: 'i,
    {
        match table.get(key) {
            None => Ok(Vec::new()),
            Some(Item::ArrayOfTables(tables)) => Ok(tables.iter().cloned().map(Item::Table).collect()),
            Some(item) => match item.as_array() {
                Some(array) => Ok(array.iter().cloned().map(Item::Value).collect()),
                None => self.fail(item, format!("{key} must be a list")),
            },
        }
    }

    fn config(&self, root: &dyn TableLike) -> Parsed<Config> {
        self.check_keys(root, &["device", "lane"])?;
        let mut config = Config::default();
        if let Some(item) = root.get("device") {
            for (alias, item) in self.table(item, "device")?.iter() {
                let device = self.device(alias, item)?;
                if device.uid.is_some() && config.devices.iter().any(|d| d.uid == device.uid) {
                    return self.fail(item, "another device entry has the same uid");
                }
                config.devices.push(device);
            }
        }
        for item in self.list(root, "lane")? {
            let lane = self.lane(&item, &config)?;
            if config.lanes.iter().any(|l| file_name(&l.name) == file_name(&lane.name)) {
                return self.fail(&item, format!("there is already a lane \"{}\"", lane.name));
            }
            if config.lanes.len() == MAX_LANES {
                return self.fail(&item, format!("more than {MAX_LANES} lanes"));
            }
            config.lanes.push(lane);
        }
        Ok(config)
    }

    fn device(&self, alias: &str, item: &Item) -> Parsed<DeviceConfig> {
        let table = self.table(item, "a device")?;
        self.check_keys(table, &["uid", "name", "buffer", "sample_rate"])?;
        let device = DeviceConfig {
            alias: alias.to_string(),
            uid: self.string(table, "uid")?,
            name: self.string(table, "name")?,
            buffer: self.whole(table, "buffer", 1..8192)?.map(|b| b as u32),
            sample_rate: self.number(table, "sample_rate", 8_000.0..768_000.0)?,
        };
        if device.uid.is_none() && device.name.is_none() {
            return self.fail(item, format!("device \"{alias}\" needs a uid or a name"));
        }
        Ok(device)
    }

    fn lane(&self, item: &Item, config: &Config) -> Parsed<LaneConfig> {
        let table = self.table(item, "a lane")?;
        self.check_keys(table, &["name", "enabled", "margin_ms", "inputs", "plugin", "outputs"])?;
        let Some(name) = self.string(table, "name")? else {
            return self.fail(item, "the lane needs a name");
        };
        let mut inputs = Vec::new();
        for item in self.list(table, "inputs")? {
            inputs.push(self.port(&item, config)?);
        }
        if inputs.is_empty() || inputs.len() > MAX_CHANNELS {
            return self.fail(item, format!("lane \"{name}\" needs 1 to {MAX_CHANNELS} inputs"));
        }
        let mut plugins = Vec::new();
        let mut channels = inputs.len();
        for item in self.list(table, "plugin")? {
            let plugin = self.plugin(&item)?;
            channels = plugin.channels_out.unwrap_or(channels);
            plugins.push(plugin);
        }
        let mut outputs = Vec::new();
        for (place, item) in self.list(table, "outputs")?.iter().enumerate() {
            outputs.push(self.output(item, place, channels, config)?);
        }
        if outputs.is_empty() || outputs.len() > MAX_CHANNELS {
            return self.fail(item, format!("lane \"{name}\" needs 1 to {MAX_CHANNELS} outputs"));
        }
        Ok(LaneConfig {
            name,
            enabled: self.bool(table, "enabled", true)?,
            margin_ms: self.number(table, "margin_ms", 0.0..50.0)?.unwrap_or(DEFAULT_MARGIN_MS),
            inputs,
            plugins,
            outputs,
        })
    }

    fn plugin(&self, item: &Item) -> Parsed<PluginConfig> {
        let table = self.table(item, "a plugin")?;
        self.check_keys(table, &["id", "bypass", "channels_out"])?;
        let id = self.string(table, "id")?.unwrap_or_default();
        let Some(id) = PluginId::parse(&id) else {
            let item = table.get("id").unwrap_or(item);
            return self.fail(item, "a plugin needs an id like \"aufx/abcd/Manu\"");
        };
        if ![*b"aufx", *b"aumf"].contains(&id.kind()) {
            return self.fail(item, "only effects (aufx, aumf) are supported");
        }
        Ok(PluginConfig {
            id,
            bypass: self.bool(table, "bypass", false)?,
            channels_out: self.whole(table, "channels_out", 1..MAX_CHANNELS as i64)?,
        })
    }

    fn output(&self, item: &Item, place: usize, channels: usize, config: &Config) -> Parsed<OutputConfig> {
        let (to, from, gain_db) = match item.as_table_like() {
            None => (self.port(item, config)?, None, None),
            Some(table) => {
                self.check_keys(table, &["to", "from", "gain_db"])?;
                let Some(to) = table.get("to") else {
                    return self.fail(item, "an output needs \"to\"");
                };
                let from = self.whole(table, "from", 1..MAX_CHANNELS as i64)?;
                (self.port(to, config)?, from, self.number(table, "gain_db", -120.0..24.0)?)
            }
        };
        let from = from.map_or(place, |f| f - 1);
        if from >= channels {
            let message = format!("lane channel {} does not exist, there are {channels}", from + 1);
            return self.fail(item, message);
        }
        Ok(OutputConfig { to, from, gain_db: gain_db.unwrap_or(0.0) })
    }

    /// `"device:channel"`
    fn port(&self, item: &Item, config: &Config) -> Parsed<Port> {
        let text = self.as_string(item, "a channel")?;
        let parts = text.rsplit_once(':').and_then(|(d, c)| Some((d, c.trim().parse::<usize>().ok()?)));
        let Some((device, channel @ 1..=1024)) = parts else {
            return self.fail(item, format!("\"{text}\" is not a channel, write \"device:1\""));
        };
        match config.devices.iter().position(|d| d.alias == device) {
            Some(device) => Ok(Port { device, channel: channel - 1 }),
            None => self.fail(item, format!("there is no [device.{device}]")),
        }
    }
}

/// A change that the menu writes into the file. Everything else in it stays as it is.
#[derive(Clone, Debug, PartialEq)]
pub enum Edit {
    Enabled { lane: String, on: bool },
    Bypass { lane: String, slot: usize, on: bool },
    Buffer { device: String, frames: u32 },
}

impl Edit {
    pub fn apply(&self, text: &str) -> Result<String, String> {
        Config::parse(text).map_err(|e| e.to_string())?;
        let mut document: DocumentMut = text.parse().map_err(|e| format!("{e}"))?;
        let changed = match self {
            Self::Enabled { lane, on } => {
                find_lane(&mut document, lane).map(|table| set(table, "enabled", (*on).into()))
            }
            Self::Bypass { lane, slot, on } => find_lane(&mut document, lane)
                .and_then(|table| nth(table.get_mut("plugin")?, *slot))
                .map(|table| set(table, "bypass", (*on).into())),
            Self::Buffer { device, frames } => document
                .get_mut("device")
                .and_then(|devices| devices.as_table_like_mut()?.get_mut(device)?.as_table_like_mut())
                .map(|table| set(table, "buffer", i64::from(*frames).into())),
        };
        changed.ok_or("the entry is no longer in the file")?;
        let text = document.to_string();
        Config::parse(&text).map_err(|e| e.to_string())?;
        Ok(text)
    }

    /// The same change to a configuration in memory.
    pub fn apply_to(&self, config: &mut Config) {
        match self {
            Self::Enabled { lane, on } => {
                if let Some(lane) = config.lane_mut(lane) {
                    lane.enabled = *on;
                }
            }
            Self::Bypass { lane, slot, on } => {
                if let Some(plugin) = config.lane_mut(lane).and_then(|l| l.plugins.get_mut(*slot)) {
                    plugin.bypass = *on;
                }
            }
            Self::Buffer { device, frames } => {
                if let Some(device) = config.devices.iter_mut().find(|d| d.alias == *device) {
                    device.buffer = Some(*frames);
                }
            }
        }
    }
}

fn find_lane<'d>(document: &'d mut DocumentMut, name: &str) -> Option<&'d mut dyn TableLike> {
    let lanes = document.get_mut("lane")?;
    let is_it = |table: &dyn TableLike| table.get("name").and_then(Item::as_str) == Some(name);
    let index = match &*lanes {
        Item::ArrayOfTables(tables) => tables.iter().position(|t| is_it(t)),
        item => item.as_array()?.iter().position(|v| v.as_inline_table().is_some_and(|t| is_it(t))),
    }?;
    nth(lanes, index)
}

fn nth(list: &mut Item, index: usize) -> Option<&mut dyn TableLike> {
    match list {
        Item::ArrayOfTables(tables) => tables.get_mut(index).map(|t| t as &mut dyn TableLike),
        item => {
            let table = item.as_array_mut()?.get_mut(index)?.as_inline_table_mut()?;
            Some(table as &mut dyn TableLike)
        }
    }
}

/// Replaces a value and keeps the comment behind it.
fn set(table: &mut dyn TableLike, key: &str, new: toml_edit::Value) {
    match table.get_mut(key).and_then(Item::as_value_mut) {
        Some(old) => {
            let decor = old.decor().clone();
            *old = new;
            *old.decor_mut() = decor;
        }
        None => {
            table.insert(key, value(new));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EXAMPLE: &str = r#"# My setup
[device.scarlett]
name = "Interface"
buffer = 16 # as low as it goes

[device.speakers]
uid = "ABC"

[[lane]]
name = "Speakers"
inputs = ["scarlett:11", "scarlett:12"]
outputs = ["scarlett:3", "scarlett:4", { to = "speakers:1", from = 2, gain_db = -6 }]
[[lane.plugin]]
id = "aufx/PSTj/SoWp"
# the end

[[lane]]
name = "Phones"
enabled = false # for now
inputs = ["scarlett:11"]
outputs = ["scarlett:5"]
"#;

    fn error_of(text: &str) -> String {
        Config::parse(text).unwrap_err().to_string()
    }

    #[test]
    fn reads_everything() {
        let config = Config::parse(EXAMPLE).unwrap();
        assert_eq!(config.devices[0].buffer, Some(16));
        let lane = &config.lanes[0];
        assert!(lane.enabled && !config.lanes[1].enabled);
        assert_eq!(lane.inputs[1], Port { device: 0, channel: 11 });
        assert_eq!(lane.outputs[2].to, Port { device: 1, channel: 0 });
        assert_eq!((lane.outputs[2].from, lane.outputs[0].gain()), (1, 1.0));
        assert_eq!(lane.plugins[0].id.to_string(), "aufx/PSTj/SoWp");
        assert_eq!(Config::parse("").unwrap(), Config::default());
    }

    #[test]
    fn errors_name_the_line() {
        assert_eq!(error_of("\n\nx = 1"), "line 3: unknown key \"x\", expected one of: device, lane");
        assert!(error_of("[device.a]\nname = ").starts_with("line 2: "));
        let broken = EXAMPLE.replace("scarlett:12", "scarlet:12");
        assert_eq!(error_of(&broken), "line 11: there is no [device.scarlet]");
        let broken = EXAMPLE.replace("from = 2", "from = 3");
        assert_eq!(error_of(&broken), "line 12: lane channel 3 does not exist, there are 2");
        let broken = EXAMPLE.replace("scarlett:5", "scarlett:0");
        assert_eq!(error_of(&broken), "line 21: \"scarlett:0\" is not a channel, write \"device:1\"");
        let broken = EXAMPLE.replace("\"Phones\"", "\"Speakers\"");
        assert_eq!(error_of(&broken), "line 17: there is already a lane \"Speakers\"");
        assert!(error_of(&EXAMPLE.replace("aufx", "aumu")).starts_with("line 13: only effects"));
        assert!(error_of(&EXAMPLE.replace("= 16", "= \"16\"")).starts_with("line 4: buffer must"));
    }

    #[test]
    fn edits_keep_comments() {
        let edits = [
            Edit::Enabled { lane: "Phones".into(), on: true },
            Edit::Buffer { device: "scarlett".into(), frames: 32 },
            Edit::Bypass { lane: "Speakers".into(), slot: 0, on: true },
        ];
        let mut text = EXAMPLE.to_string();
        let mut config = Config::parse(EXAMPLE).unwrap();
        for edit in edits {
            text = edit.apply(&text).unwrap();
            edit.apply_to(&mut config);
        }
        assert!(text.contains("enabled = true # for now"));
        assert!(text.contains("buffer = 32 # as low as it goes"));
        assert!(text.contains("bypass = true\n"));
        assert!(text.starts_with("# My setup\n") && text.contains("# the end\n"));
        assert_eq!(Config::parse(&text).unwrap(), config);
    }

    #[test]
    fn edits_refuse_a_broken_file() {
        let edit = Edit::Enabled { lane: "Phones".into(), on: true };
        assert!(edit.apply("[[lane]").is_err());
        assert!(edit.apply("").is_err());
    }
}
