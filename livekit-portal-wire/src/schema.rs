// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

use std::collections::HashSet;
use std::fmt::Write;
use std::time::Duration;

use serde::Deserialize;

use crate::dtype::DType;
use crate::encoding::payload_len;
use crate::names::GroupKind;

pub(crate) const SCHEMA_VERSION: u32 = 2;
/// Largest schema a data blob holds, as stored: the RPCs declared in code included.
pub(crate) const MAX_YAML_BYTES: usize = 50_000;
const DEFAULT_VIEW: &str = "default";
const DEFAULT_GROUP: &str = "default";
const DEFAULT_RATE: f64 = 30.0;
const MAX_TRACK_NAME_LEN: usize = 256;
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_RPC_TIMEOUT: Duration = Duration::from_secs(3600);
const MAX_RPC_NAME_LEN: usize = 64;
const NO_RPCS_SECTION: &str = "`rpcs` is not a schema section: declare RPCs in code, with the \
     `rpc` decorator in Python or `register_rpc` in Rust";

/// Free-form data Portal carries and never reads.
pub type Meta = serde_json::Map<String, serde_json::Value>;

#[derive(Debug, thiserror::Error)]
pub enum SchemaError {
    #[error("yaml parse error: {0}")]
    Parse(String),
    #[error("unsupported schema version {got}; this build supports version {supported}")]
    UnsupportedVersion { got: u32, supported: u32 },
    #[error(
        "the schema is {bytes} bytes as stored, RPCs included, over the {max} byte limit of a \
         data blob"
    )]
    TooLarge { bytes: usize, max: usize },
    #[error("invalid schema: {0}")]
    Invalid(String),
}

fn invalid<T>(message: String) -> Result<T, SchemaError> {
    Err(SchemaError::Invalid(message))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Codec {
    H264,
    Vp8,
    Vp9,
    Av1,
    H265,
}

impl Codec {
    pub fn name(self) -> &'static str {
        match self {
            Codec::H264 => "h264",
            Codec::Vp8 => "vp8",
            Codec::Vp9 => "vp9",
            Codec::Av1 => "av1",
            Codec::H265 => "h265",
        }
    }
}

/// What a view does with a stream whose newest sample is past its `max_age`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StallBehavior {
    /// Skip the observation.
    #[default]
    Drop,
    /// Deliver the old sample, marked as held.
    Hold,
    /// Deliver the observation without it, marked as omitted.
    Omit,
}

impl StallBehavior {
    pub fn name(self) -> &'static str {
        match self {
            StallBehavior::Drop => "drop",
            StallBehavior::Hold => "hold",
            StallBehavior::Omit => "omit",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Field {
    pub name: String,
    pub dtype: DType,
    #[serde(default)]
    pub meta: Meta,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Group {
    pub name: String,
    pub rate: f64,
    /// `None` means two periods.
    pub max_age_ms: Option<u32>,
    pub stall_behavior: StallBehavior,
    pub fields: Vec<Field>,
    pub meta: Meta,
}

impl Group {
    pub fn period_us(&self) -> u64 {
        period_us(self.rate)
    }

    pub fn max_age_us(&self) -> u64 {
        max_age_us(self.max_age_ms, self.rate)
    }

    /// Bytes of one state sample. An action sample is 8 more.
    pub fn payload_len(&self) -> usize {
        payload_len(&self.fields)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Video {
    pub name: String,
    pub codec: Codec,
    pub rate: f64,
    pub max_age_ms: Option<u32>,
    pub stall_behavior: StallBehavior,
    pub max_bitrate_kbps: Option<u32>,
    pub simulcast: bool,
    pub resolution: Option<(u32, u32)>,
    pub meta: Meta,
}

impl Video {
    pub fn period_us(&self) -> u64 {
        period_us(self.rate)
    }

    pub fn max_age_us(&self) -> u64 {
        max_age_us(self.max_age_ms, self.rate)
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct View {
    pub name: String,
    pub rate: f64,
    pub include: Vec<String>,
    /// `None` is the first state group, or the first video in a view of videos.
    pub tick: Option<String>,
}

impl View {
    pub fn period_us(&self) -> u64 {
        period_us(self.rate)
    }
}

/// An RPC a peer declared in code. Its schema as stored lists it under `rpcs`.
#[derive(Debug, Clone, PartialEq)]
pub struct Rpc {
    pub name: String,
    pub description: String,
    /// JSON Schema of the payload, a JSON object of the arguments.
    pub params: serde_json::Value,
    /// How long a caller waits for the reply.
    pub timeout: Duration,
    /// Left out of the stored schema: it answers a call by name, but no peer sees it.
    pub hidden: bool,
}

impl Rpc {
    pub fn validate(&self) -> Result<(), SchemaError> {
        let name = &self.name;
        let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if name.is_empty() || name.len() > MAX_RPC_NAME_LEN || !name.chars().all(allowed) {
            return invalid(format!(
                "RPC name `{name}`: use letters, digits, `_` and `-`, at most {MAX_RPC_NAME_LEN}"
            ));
        }
        if !self.params.is_object() {
            return invalid(format!("RPC `{name}`: `params` must be a JSON Schema object"));
        }
        if self.timeout.is_zero() || self.timeout > MAX_RPC_TIMEOUT {
            return invalid(timeout_error(name));
        }
        Ok(())
    }

    /// Its entry under `rpcs`, every key written; `hidden` only when set, as a peer reads back
    /// its own, since none stored is.
    pub fn to_json(&self) -> serde_json::Value {
        // Whole seconds are written as an integer, as a person would.
        let timeout = match self.timeout.subsec_nanos() {
            0 => serde_json::json!(self.timeout.as_secs()),
            _ => serde_json::json!(self.timeout.as_secs_f64()),
        };
        let mut json = serde_json::json!({
            "name": self.name,
            "description": self.description,
            "params": self.params,
            "timeout": timeout,
        });
        if self.hidden {
            json["hidden"] = true.into();
        }
        json
    }
}

fn timeout_error(name: &str) -> String {
    let max = MAX_RPC_TIMEOUT.as_secs();
    format!("RPC `{name}`: `timeout` must be above 0 and at most {max} seconds")
}

/// A robot's schema as written, and the RPCs it declared in code.
pub struct DeclaredRpcs<'a> {
    pub written: &'a str,
    pub rpcs: &'a [Rpc],
}

impl DeclaredRpcs<'_> {
    /// The schema as stored: as written, with the RPCs appended, one JSON line each. `written`
    /// has passed `RobotSchema::parse_written`, which refuses a text they cannot be appended to.
    pub fn stored_yaml(&self) -> String {
        let mut yaml = self.written.to_string();
        if self.rpcs.is_empty() {
            return yaml;
        }
        if !yaml.is_empty() && !yaml.ends_with('\n') {
            yaml.push('\n');
        }
        yaml.push_str("\n# Added by Portal from the robot's code.\nrpcs:\n");
        push_rpcs(&mut yaml, self.rpcs);
        yaml
    }
}

fn push_rpcs(yaml: &mut String, rpcs: &[Rpc]) {
    for rpc in rpcs {
        let _ = writeln!(yaml, "  - {}", rpc.to_json());
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct RobotSchema {
    pub meta: Meta,
    pub state: Vec<Group>,
    pub action: Vec<Group>,
    /// Never part of a view.
    pub telemetry: Vec<Field>,
    pub videos: Vec<Video>,
    pub views: Vec<View>,
    pub rpcs: Vec<Rpc>,
}

impl RobotSchema {
    /// A robot's schema as stored, RPCs included.
    pub fn parse(yaml: &str) -> Result<Self, SchemaError> {
        Self::try_from(parse_versioned::<RawConfig>(yaml)?)
    }

    /// A robot's schema as written for it: its RPCs are declared in code, and appended to it.
    pub fn parse_written(yaml: &str) -> Result<Self, SchemaError> {
        let raw: RawConfig = parse_versioned(yaml)?;
        if raw.rpcs.is_some() {
            return invalid(NO_RPCS_SECTION.to_string());
        }
        let schema = Self::try_from(raw)?;
        check_appendable(yaml)?;
        Ok(schema)
    }

    pub fn state_group(&self, name: &str) -> Option<&Group> {
        self.state.iter().find(|g| g.name == name)
    }

    pub fn action_group(&self, name: &str) -> Option<&Group> {
        self.action.iter().find(|g| g.name == name)
    }

    pub fn video(&self, name: &str) -> Option<&Video> {
        self.videos.iter().find(|v| v.name == name)
    }

    pub fn view(&self, name: &str) -> Option<&View> {
        self.views.iter().find(|v| v.name == name)
    }

    pub fn validate_view(&self, view: &View) -> Result<(), SchemaError> {
        let context = format!("view '{}'", view.name);
        check_name(&view.name, &context)?;
        check_rate(view.rate, &context)?;
        if view.include.is_empty() {
            return invalid(format!("{context}: `include` is empty"));
        }
        let mut seen = HashSet::new();
        for entry in &view.include {
            if self.state_group(entry).is_none() && self.video(entry).is_none() {
                return invalid(format!(
                    "{context}: '{entry}' is neither a state group nor a video"
                ));
            }
            if !seen.insert(entry) {
                return invalid(format!("{context}: '{entry}' is included twice"));
            }
        }
        if let Some(tick) = view.tick.as_ref().filter(|tick| !view.include.contains(tick)) {
            return invalid(format!("{context}: `tick` is '{tick}', which is not in `include`"));
        }
        Ok(())
    }

    /// Defaults filled in; a binding builds its schema types from this.
    pub fn to_json(&self) -> serde_json::Value {
        use serde_json::json;
        let field = |f: &Field| json!({ "name": f.name, "dtype": f.dtype.name(), "meta": f.meta });
        let group = |g: &Group| {
            json!({
                "name": g.name,
                "rate": g.rate,
                "max_age_ms": g.max_age_us() as f64 / 1000.0,
                "stall_behavior": g.stall_behavior.name(),
                "fields": g.fields.iter().map(field).collect::<Vec<_>>(),
                "meta": g.meta,
            })
        };
        let video = |v: &Video| {
            json!({
                "name": v.name,
                "codec": v.codec.name(),
                "rate": v.rate,
                "max_age_ms": v.max_age_us() as f64 / 1000.0,
                "stall_behavior": v.stall_behavior.name(),
                "max_bitrate_kbps": v.max_bitrate_kbps,
                "simulcast": v.simulcast,
                "width": v.resolution.map(|r| r.0),
                "height": v.resolution.map(|r| r.1),
                "meta": v.meta,
            })
        };
        let view = |v: &View| json!({ "name": v.name, "rate": v.rate, "include": v.include, "tick": v.tick });
        json!({
            "version": SCHEMA_VERSION,
            "meta": self.meta,
            "state": self.state.iter().map(group).collect::<Vec<_>>(),
            "action": self.action.iter().map(group).collect::<Vec<_>>(),
            "telemetry": self.telemetry.iter().map(field).collect::<Vec<_>>(),
            "videos": self.videos.iter().map(video).collect::<Vec<_>>(),
            "views": self.views.iter().map(view).collect::<Vec<_>>(),
            "rpcs": self.rpcs.iter().map(Rpc::to_json).collect::<Vec<_>>(),
        })
    }

    pub fn rpc_tools(&self) -> serde_json::Value {
        rpc_tools(&self.rpcs)
    }
}

/// How an operator or observer describes itself: its `meta` and the RPCs it declared in code.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ParticipantSchema {
    pub meta: Meta,
    pub rpcs: Vec<Rpc>,
}

impl ParticipantSchema {
    /// As stored.
    pub fn parse(yaml: &str) -> Result<Self, SchemaError> {
        let raw: RawParticipant = parse_versioned(yaml)?;
        Ok(Self { meta: raw.meta, rpcs: rpcs(raw.rpcs)? })
    }

    /// The schema as stored: `meta` on one line, then one line per RPC.
    pub fn stored_yaml(&self) -> String {
        let meta = serde_json::Value::Object(self.meta.clone());
        let mut yaml = format!("# Written by Portal\nversion: {SCHEMA_VERSION}\nmeta: {meta}\n");
        if !self.rpcs.is_empty() {
            yaml.push_str("rpcs:\n");
            push_rpcs(&mut yaml, &self.rpcs);
        }
        yaml
    }

    pub fn to_json(&self) -> serde_json::Value {
        let rpcs: Vec<_> = self.rpcs.iter().map(Rpc::to_json).collect();
        serde_json::json!({ "version": SCHEMA_VERSION, "meta": self.meta, "rpcs": rpcs })
    }

    pub fn rpc_tools(&self) -> serde_json::Value {
        rpc_tools(&self.rpcs)
    }
}

fn rpc_tools(rpcs: &[Rpc]) -> serde_json::Value {
    let tools = rpcs.iter().map(|rpc| {
        serde_json::json!({
            "name": rpc.name,
            "description": rpc.description,
            "parameters": rpc.params,
        })
    });
    serde_json::Value::Array(tools.collect())
}

/// RPCs appended to the written text must read back as its `rpcs` section, which takes a block
/// mapping at the root: not `{...}`, not indented, not ended by `...`.
fn check_appendable(written: &str) -> Result<(), SchemaError> {
    #[derive(Deserialize)]
    struct Appended {
        rpcs: Option<Vec<serde::de::IgnoredAny>>,
    }
    let probe = Rpc {
        name: "probe".to_string(),
        description: String::new(),
        params: serde_json::json!({ "type": "object" }),
        timeout: DEFAULT_RPC_TIMEOUT,
        hidden: false,
    };
    let stored = DeclaredRpcs { written, rpcs: std::slice::from_ref(&probe) }.stored_yaml();
    match serde_saphyr::from_str::<Appended>(&stored) {
        Ok(Appended { rpcs: Some(rpcs) }) if rpcs.len() == 1 => Ok(()),
        _ => invalid(
            "the top level must be a block mapping, `key: value` lines from the first column, \
             with no `...` end marker: Portal appends the RPCs declared in code to it"
                .to_string(),
        ),
    }
}

fn rpcs(raw: Option<Vec<RawRpc>>) -> Result<Vec<Rpc>, SchemaError> {
    let rpcs: Vec<Rpc> =
        raw.unwrap_or_default().into_iter().map(Rpc::try_from).collect::<Result<_, _>>()?;
    check_unique(rpcs.iter().map(|r| &r.name), "rpcs")?;
    Ok(rpcs)
}

fn parse_versioned<T: serde::de::DeserializeOwned>(yaml: &str) -> Result<T, SchemaError> {
    if yaml.len() > MAX_YAML_BYTES {
        return Err(SchemaError::TooLarge { bytes: yaml.len(), max: MAX_YAML_BYTES });
    }
    let parse_error = |e: serde_saphyr::Error| SchemaError::Parse(e.to_string());
    let RawVersion { version } = serde_saphyr::from_str(yaml).map_err(parse_error)?;
    if version != SCHEMA_VERSION {
        return Err(SchemaError::UnsupportedVersion { got: version, supported: SCHEMA_VERSION });
    }
    serde_saphyr::from_str(yaml).map_err(parse_error)
}

fn period_us(rate: f64) -> u64 {
    (1e6 / rate).round() as u64
}

fn max_age_us(max_age_ms: Option<u32>, rate: f64) -> u64 {
    max_age_ms.map_or(2 * period_us(rate), |ms| u64::from(ms) * 1000)
}

#[derive(Deserialize)]
struct RawVersion {
    version: u32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawConfig {
    #[expect(dead_code, reason = "the key must be accepted here; `RawVersion` reads it")]
    version: u32,
    #[serde(default)]
    meta: Meta,
    #[serde(default)]
    state: Vec<RawEntry>,
    #[serde(default)]
    action: Vec<RawEntry>,
    #[serde(default)]
    telemetry: Vec<Field>,
    #[serde(default)]
    videos: Vec<RawVideo>,
    /// Absent means one view of everything; `[]` means none.
    #[serde(default)]
    views: Option<Vec<View>>,
    #[serde(default)]
    rpcs: Option<Vec<RawRpc>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawParticipant {
    #[expect(dead_code, reason = "the key must be accepted here; `RawVersion` reads it")]
    version: u32,
    #[serde(default)]
    meta: Meta,
    #[serde(default)]
    rpcs: Option<Vec<RawRpc>>,
}

/// A group, or a bare field of the flat form.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEntry {
    group: Option<String>,
    rate: Option<f64>,
    max_age_ms: Option<u32>,
    stall_behavior: Option<StallBehavior>,
    fields: Option<Vec<Field>>,
    #[serde(default)]
    meta: Meta,
    name: Option<String>,
    dtype: Option<DType>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawVideo {
    name: String,
    codec: Codec,
    rate: Option<f64>,
    max_age_ms: Option<u32>,
    stall_behavior: Option<StallBehavior>,
    max_bitrate_kbps: Option<u32>,
    #[serde(default)]
    simulcast: bool,
    width: Option<u32>,
    height: Option<u32>,
    #[serde(default)]
    meta: Meta,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRpc {
    name: String,
    #[serde(default)]
    description: String,
    params: Option<serde_json::Value>,
    /// Seconds.
    timeout: Option<f64>,
}

impl TryFrom<RawConfig> for RobotSchema {
    type Error = SchemaError;

    fn try_from(raw: RawConfig) -> Result<Self, SchemaError> {
        let mut config = RobotSchema {
            meta: raw.meta,
            state: groups(GroupKind::State, raw.state)?,
            action: groups(GroupKind::Action, raw.action)?,
            telemetry: fields("telemetry", raw.telemetry)?,
            videos: raw.videos.into_iter().map(Video::try_from).collect::<Result<_, _>>()?,
            views: Vec::new(),
            rpcs: rpcs(raw.rpcs)?,
        };
        check_unique(config.videos.iter().map(|v| &v.name), "videos")?;
        if let Some(video) = config.videos.iter().find(|v| config.state_group(&v.name).is_some()) {
            return invalid(format!(
                "'{}' names both a video and a state group; a view could not tell them apart",
                video.name
            ));
        }
        let mut state_fields = config.state.iter().flat_map(|g| &g.fields);
        if let Some(field) = state_fields.find(|f| config.video(&f.name).is_some()) {
            return invalid(format!(
                "'{}' names both a state field and a video; an observation read as one flat \
                 map could not tell them apart",
                field.name
            ));
        }
        let Some(views) = raw.views else {
            let first_rate =
                config.state.first().map(|g| g.rate).or(config.videos.first().map(|v| v.rate));
            if let Some(rate) = first_rate {
                let include = config
                    .state
                    .iter()
                    .map(|g| g.name.clone())
                    .chain(config.videos.iter().map(|v| v.name.clone()))
                    .collect();
                config.views =
                    vec![View { name: DEFAULT_VIEW.to_string(), rate, include, tick: None }];
            }
            return Ok(config);
        };
        check_unique(views.iter().map(|v| &v.name), "views")?;
        for view in &views {
            config.validate_view(view)?;
        }
        config.views = views;
        Ok(config)
    }
}

fn groups(kind: GroupKind, entries: Vec<RawEntry>) -> Result<Vec<Group>, SchemaError> {
    let context = kind.name();
    let flat = entries.iter().filter(|e| e.group.is_none()).count();
    let groups = if flat == 0 {
        entries.into_iter().map(|entry| group(kind, entry)).collect::<Result<Vec<_>, _>>()?
    } else if flat == entries.len() {
        vec![default_group(context, entries)?]
    } else {
        return invalid(format!("{context}: mixes groups with bare fields; use one form"));
    };
    check_unique(groups.iter().map(|g| &g.name), context)?;
    // `send_state` and `send_action` take one flat map, so a field name
    // must identify its group.
    check_unique(
        groups.iter().flat_map(|g| &g.fields).map(|f| &f.name),
        &format!("{context} fields"),
    )?;
    Ok(groups)
}

fn group(kind: GroupKind, entry: RawEntry) -> Result<Group, SchemaError> {
    let name = entry.group.unwrap_or_default();
    let context = format!("{} group '{name}'", kind.name());
    check_track_name(&name, "portal.action.".len(), &context)?;
    if entry.name.is_some() || entry.dtype.is_some() {
        return invalid(format!("{context}: `name` and `dtype` belong under `fields`"));
    }
    let rate = entry.rate.unwrap_or(DEFAULT_RATE);
    check_rate(rate, &context)?;
    let fields = fields(&context, entry.fields.unwrap_or_default())?;
    if fields.is_empty() {
        return invalid(format!("{context}: has no fields"));
    }
    if kind == GroupKind::Action && entry.stall_behavior.is_some() {
        return invalid(format!(
            "{context}: `stall_behavior` is for state groups and videos; an action past \
             `max_age_ms` is never run"
        ));
    }
    Ok(Group {
        name,
        rate,
        max_age_ms: check_max_age(entry.max_age_ms, &context)?,
        stall_behavior: entry.stall_behavior.unwrap_or_default(),
        fields,
        meta: entry.meta,
    })
}

/// The flat form: bare fields, one group.
fn default_group(context: &str, entries: Vec<RawEntry>) -> Result<Group, SchemaError> {
    let mut bare = Vec::with_capacity(entries.len());
    for entry in entries {
        let extra = entry.rate.is_some()
            || entry.max_age_ms.is_some()
            || entry.stall_behavior.is_some()
            || entry.fields.is_some();
        let (Some(name), Some(dtype), false) = (entry.name, entry.dtype, extra) else {
            return invalid(format!(
                "{context}: a bare field takes `name`, `dtype` and `meta`; anything else needs a \
                 `group`"
            ));
        };
        bare.push(Field { name, dtype, meta: entry.meta });
    }
    Ok(Group {
        name: DEFAULT_GROUP.to_string(),
        rate: DEFAULT_RATE,
        max_age_ms: None,
        stall_behavior: StallBehavior::default(),
        fields: fields(context, bare)?,
        meta: Meta::new(),
    })
}

fn fields(context: &str, fields: Vec<Field>) -> Result<Vec<Field>, SchemaError> {
    for field in &fields {
        check_name(&field.name, &format!("{context}: field"))?;
    }
    check_unique(fields.iter().map(|f| &f.name), context)?;
    Ok(fields)
}

impl TryFrom<RawVideo> for Video {
    type Error = SchemaError;

    fn try_from(raw: RawVideo) -> Result<Self, SchemaError> {
        let context = format!("video '{}'", raw.name);
        check_track_name(&raw.name, 0, &context)?;
        if raw.name.starts_with("portal.") {
            return invalid(format!("{context}: names starting with `portal.` are Portal's"));
        }
        let rate = raw.rate.unwrap_or(DEFAULT_RATE);
        check_rate(rate, &context)?;
        let resolution = match (raw.width, raw.height) {
            (Some(width), Some(height))
                if width > 0 && height > 0 && width % 2 == 0 && height % 2 == 0 =>
            {
                Some((width, height))
            }
            (None, None) => None,
            _ => {
                return invalid(format!(
                    "{context}: give `width` and `height` together, both even and above 0"
                ));
            }
        };
        if raw.max_bitrate_kbps == Some(0) {
            return invalid(format!("{context}: `max_bitrate_kbps` must be above 0"));
        }
        Ok(Video {
            name: raw.name,
            codec: raw.codec,
            rate,
            max_age_ms: check_max_age(raw.max_age_ms, &context)?,
            stall_behavior: raw.stall_behavior.unwrap_or_default(),
            max_bitrate_kbps: raw.max_bitrate_kbps,
            simulcast: raw.simulcast,
            resolution,
            meta: raw.meta,
        })
    }
}

impl TryFrom<RawRpc> for Rpc {
    type Error = SchemaError;

    fn try_from(raw: RawRpc) -> Result<Self, SchemaError> {
        let timeout = match raw.timeout {
            None => DEFAULT_RPC_TIMEOUT,
            Some(secs) => Duration::try_from_secs_f64(secs)
                .map_err(|_| SchemaError::Invalid(timeout_error(&raw.name)))?,
        };
        let rpc = Rpc {
            name: raw.name,
            description: raw.description,
            params: raw
                .params
                .unwrap_or_else(|| serde_json::json!({ "type": "object", "properties": {} })),
            timeout,
            hidden: false,
        };
        rpc.validate()?;
        Ok(rpc)
    }
}

fn check_name(name: &str, context: &str) -> Result<(), SchemaError> {
    if name.trim().is_empty() {
        return invalid(format!("{context}: a name is blank"));
    }
    Ok(())
}

/// A name that ends a track name, after a prefix of `prefix_len` bytes: letters, digits, `_` and
/// `-`, in segments separated by dots (`arm.left`).
fn check_track_name(name: &str, prefix_len: usize, context: &str) -> Result<(), SchemaError> {
    let segment_ok = |s: &str| {
        !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    };
    if !name.split('.').all(segment_ok) {
        return invalid(format!(
            "{context}: a name is letters, digits, `_` and `-`, in segments separated by dots"
        ));
    }
    if prefix_len + name.len() > MAX_TRACK_NAME_LEN {
        return invalid(format!("{context}: the name is too long for a track name"));
    }
    Ok(())
}

/// Periods and buffer sizes are computed from a rate, so it is kept where they stay sane.
const RATE_RANGE: std::ops::RangeInclusive<f64> = 0.01..=10_000.0;

fn check_rate(rate: f64, context: &str) -> Result<(), SchemaError> {
    if !RATE_RANGE.contains(&rate) {
        return invalid(format!("{context}: `rate` must be from 0.01 to 10000, got {rate}"));
    }
    Ok(())
}

fn check_max_age(max_age_ms: Option<u32>, context: &str) -> Result<Option<u32>, SchemaError> {
    if max_age_ms == Some(0) {
        return invalid(format!("{context}: `max_age_ms` must be above 0"));
    }
    Ok(max_age_ms)
}

fn check_unique<'a>(
    names: impl Iterator<Item = &'a String>,
    context: &str,
) -> Result<(), SchemaError> {
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(name) {
            return invalid(format!("{context}: '{name}' is declared twice"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r#"
version: 2
meta: { description: "SO-101 arm on a wheeled base" }

state:
  - group: arm.left
    rate: 30
    fields:
      - { name: j1, dtype: f32, meta: { unit: rad, min: -3.14, max: 3.14 } }
      - { name: j2, dtype: f32 }
  - group: base
    rate: 10
    max_age_ms: 300
    stall_behavior: hold
    fields: [{ name: vx, dtype: f32 }, { name: wz, dtype: f32 }]

action:
  - group: arm.left
    rate: 30
    max_age_ms: 100
    fields: [{ name: j1, dtype: f32 }, { name: j2, dtype: f32 }]

videos:
  - { name: front, codec: h264, rate: 30 }
  - { name: wrist, codec: h264, rate: 15 }

views:
  - { name: policy, rate: 10, include: [arm.left, front, wrist] }
  - { name: nav, rate: 5, include: [base, front] }

rpcs:
  - name: move_to
    description: "Move the end effector to (x, y), metres."
    params: { type: object, properties: { x: { type: number }, y: { type: number } } }
    timeout: 2.5
  - name: set_joint_limits
"#;

    fn err(yaml: &str) -> String {
        RobotSchema::parse(yaml).unwrap_err().to_string()
    }

    #[test]
    fn parses_the_full_example() {
        let config = RobotSchema::parse(FULL).unwrap();
        assert_eq!(config.meta["description"], "SO-101 arm on a wheeled base");

        let arm = config.state_group("arm.left").unwrap();
        assert_eq!((arm.rate, arm.payload_len()), (30.0, 8));
        assert_eq!(arm.max_age_us(), 66_666);
        assert_eq!(arm.stall_behavior, StallBehavior::Drop);
        assert_eq!(arm.fields[0].meta["unit"], "rad");

        let base = config.state_group("base").unwrap();
        assert_eq!((base.max_age_us(), base.stall_behavior), (300_000, StallBehavior::Hold));
        assert_eq!(config.action_group("arm.left").unwrap().max_age_us(), 100_000);
        assert_eq!(config.video("wrist").unwrap().rate, 15.0);
        assert_eq!(config.view("nav").unwrap().include, ["base", "front"]);

        let move_to = &config.rpcs[0];
        assert_eq!(move_to.params["properties"]["x"]["type"], "number");
        assert_eq!(move_to.timeout, Duration::from_millis(2500));
        let limits = &config.rpcs[1];
        assert_eq!(limits.params, serde_json::json!({ "type": "object", "properties": {} }));
        assert_eq!(limits.timeout, DEFAULT_RPC_TIMEOUT);
        assert_eq!(limits.description, "");
    }

    #[test]
    fn no_views_means_one_view_of_everything() {
        let config = RobotSchema::parse(
            "version: 2\n\
             state:\n  - { group: base, rate: 10, fields: [{ name: vx, dtype: f32 }] }\n\
             videos:\n  - { name: front, codec: vp8 }\n",
        )
        .unwrap();
        assert_eq!(
            config.views,
            [View {
                name: DEFAULT_VIEW.into(),
                rate: 10.0,
                include: vec!["base".into(), "front".into()],
                tick: None,
            }]
        );
        assert!(RobotSchema::parse("version: 2\n").unwrap().views.is_empty());
        let none = "version: 2\nstate:\n  - { name: j1, dtype: f32 }\nviews: []\n";
        assert!(RobotSchema::parse(none).unwrap().views.is_empty());
    }

    #[test]
    fn a_flat_field_list_is_one_default_group() {
        let config = RobotSchema::parse(
            "version: 2\nstate:\n  - { name: j1, dtype: f32 }\n  - { name: grip, dtype: bool }\n",
        )
        .unwrap();
        let group = &config.state[0];
        assert_eq!((group.name.as_str(), group.rate, group.payload_len()), ("default", 30.0, 5));
        assert!(
            err("version: 2\nstate:\n  - { name: j1, dtype: f32 }\n  - { group: g, fields: [{ name: a, dtype: u8 }] }\n")
                .contains("mixes groups with bare fields")
        );
    }

    #[test]
    fn other_versions_are_refused_before_their_keys_are_read() {
        assert!(err("version: 1\nfps: 30\n").contains("unsupported schema version 1"));
        assert!(err("fps: 30\n").contains("yaml parse error"));
    }

    #[test]
    fn invalid_configs_say_why() {
        let group = |body: &str| format!("version: 2\nstate:\n  - {body}\n");
        for (yaml, want) in [
            (group("{ group: 'a b', fields: [{ name: a, dtype: u8 }] }"), "a name is letters"),
            (group("{ group: a..b, fields: [{ name: a, dtype: u8 }] }"), "a name is letters"),
            (group("{ group: g, fields: [{ name: ' ', dtype: u8 }] }"), "field: a name is blank"),
            ("version: 2\nvideos:\n  - { name: 'a b', codec: h264 }\n".to_string(), "video 'a b': a name is letters"),
            ("version: 2\nvideos:\n  - { name: portal.state.arm, codec: h264 }\n".to_string(), "names starting with `portal.` are Portal's"),
            (format!("version: 2\nvideos:\n  - {{ name: {}, codec: h264 }}\n", "v".repeat(257)), "too long for a track name"),
            ("version: 2\nrpcs:\n  - { name: go, timeout: 3601 }\n".to_string(), "at most 3600 seconds"),
            ("version: 2\nrpcs:\n  - { name: go, timeout: 1e30 }\n".to_string(), "at most 3600 seconds"),
            (group("{ group: g, rate: 0, fields: [{ name: a, dtype: u8 }] }"), "`rate` must be from 0.01 to 10000"),
            (group("{ group: g, rate: 1e-13, fields: [{ name: a, dtype: u8 }] }"), "`rate` must be from 0.01 to 10000"),
            (group("{ group: g, rate: 2e6, fields: [{ name: a, dtype: u8 }] }"), "got 2000000"),
            (group("{ group: g, fields: [] }"), "has no fields"),
            (
                "version: 2\nstate:\n  - { name: cam, dtype: f32 }\nvideos:\n  - { name: cam, codec: h264 }\n".to_string(),
                "'cam' names both a state field and a video",
            ),
            (group("{ group: g, fields: [{ name: a, dtype: f16 }] }"), "unknown variant `f16`, expected one of f64, f32"),
            (group("{ group: g, stall_behavior: freeze, fields: [{ name: a, dtype: u8 }] }"), "unknown variant `freeze`, expected one of drop, hold, omit"),
            (group("{ group: g, fields: [{ name: a, dtype: u8 }, { name: a, dtype: u8 }] }"), "'a' is declared twice"),
            (
                "version: 2\nstate:\n  - { group: g, fields: [{ name: a, dtype: u8 }] }\n  - { group: h, fields: [{ name: a, dtype: u8 }] }\n".to_string(),
                "state fields: 'a' is declared twice",
            ),
            ("version: 2\nvideos:\n  - { name: cam, codec: mjpeg }\n".to_string(), "unknown variant `mjpeg`, expected one of h264, vp8"),
            ("version: 2\nvideos:\n  - { name: cam, codec: h264, width: 640 }\n".to_string(), "`width` and `height` together"),
            ("version: 2\nrpcs:\n  - { name: portal.x }\n".to_string(), "RPC name `portal.x`: use letters"),
            ("version: 2\nrpcs:\n  - { name: go, params: 3 }\n".to_string(), "JSON Schema object"),
            ("version: 2\nrpcs:\n  - { name: go, timeout: 0 }\n".to_string(), "`timeout` must be above 0"),
            ("version: 2\nrpcs:\n  - { name: go, timeout: -1 }\n".to_string(), "`timeout` must be above 0"),
            ("version: 2\nrpcs:\n  - { name: go, meta: {} }\n".to_string(), "unknown field `meta`"),
            (group("{ group: g, max_age_m: 5, fields: [{ name: a, dtype: u8 }] }"), "max_age_m"),
            ("version: 2\nobservation_sync: true\n".to_string(), "observation_sync"),
            (
                "version: 2\naction:\n  - { group: g, stall_behavior: hold, fields: [{ name: a, dtype: u8 }] }\n".to_string(),
                "`stall_behavior` is for state groups and videos",
            ),
            (format!("version: 2\n# {}\n", "x".repeat(MAX_YAML_BYTES)), "over the 50000 byte limit"),
            (group("{ name: a, dtype: u8, rate: 5 }"), "needs a `group`"),
            (group("{ group: g }"), "has no fields"),
            (
                "version: 2\nstate:\n  - { group: g, fields: [{ name: a, dtype: u8 }] }\n  - { group: g, fields: [{ name: b, dtype: u8 }] }\n".to_string(),
                "'g' is declared twice",
            ),
            (group("{ group: a/b, fields: [{ name: a, dtype: u8 }] }"), "a name is letters"),
            (group("{ group: g, max_age_ms: 0, fields: [{ name: a, dtype: u8 }] }"), "`max_age_ms` must be above 0"),
            (
                "version: 2\nvideos:\n  - { name: cam, codec: vp8, max_bitrate_kbps: 0 }\n".to_string(),
                "`max_bitrate_kbps` must be above 0",
            ),
            (
                "version: 2\nvideos:\n  - { name: cam, codec: vp8 }\n  - { name: cam, codec: vp8 }\n".to_string(),
                "videos: 'cam' is declared twice",
            ),
            (
                "version: 2\nstate:\n  - { name: a, dtype: u8 }\nviews:\n  - { name: v, include: [default] }\n".to_string(),
                "rate",
            ),
            (
                "version: 2\nstate:\n  - { name: a, dtype: u8 }\nviews:\n  - { name: v, rate: 5, include: [default] }\n  - { name: v, rate: 5, include: [default] }\n".to_string(),
                "views: 'v' is declared twice",
            ),
            ("version: 2\nrpcs:\n  - { name: home }\n  - { name: home }\n".to_string(), "rpcs: 'home' is declared twice"),
            (
                "version: 2\ntelemetry:\n  - { name: a, dtype: u8 }\n  - { name: a, dtype: u8 }\n".to_string(),
                "'a' is declared twice",
            ),
        ] {
            let got = err(&yaml);
            assert!(got.contains(want), "expected '{want}' in '{got}'");
        }
    }

    #[test]
    fn a_participant_schema_is_meta_and_its_rpcs() {
        let schema = ParticipantSchema {
            meta: serde_json::json!({ "description": "policy: pick # and place", "n": [1, 2] })
                .as_object()
                .unwrap()
                .clone(),
            rpcs: vec![rpc("run_task")],
        };
        let yaml = schema.stored_yaml();
        assert!(yaml.starts_with("# Written by Portal\nversion: 2\nmeta: {\""), "{yaml}");
        assert_eq!(yaml.lines().filter(|l| l.starts_with("meta: ")).count(), 1);
        assert_eq!(ParticipantSchema::parse(&yaml).unwrap(), schema);
        assert_eq!(schema.rpc_tools()[0]["name"], "run_task");
        assert_eq!(schema.to_json()["meta"]["n"][1], 2);

        let empty = ParticipantSchema::default();
        assert_eq!(empty.stored_yaml(), "# Written by Portal\nversion: 2\nmeta: {}\n");
        assert_eq!(ParticipantSchema::parse(&empty.stored_yaml()).unwrap(), empty);

        for (yaml, want) in [
            ("version: 2\nstate:\n  - { name: a, dtype: u8 }\n", "unknown field `state`"),
            ("version: 2\nrpcs:\n  - { name: go }\n  - { name: go }\n", "'go' is declared twice"),
            ("version: 2\nrpcs:\n  - { name: portal.x }\n", "use letters, digits"),
            ("version: 3\n", "unsupported schema version"),
        ] {
            let got = ParticipantSchema::parse(yaml).unwrap_err().to_string();
            assert!(got.contains(want), "expected '{want}' in '{got}'");
        }
    }

    #[test]
    fn views_must_point_at_something() {
        let yaml = |view: &str| {
            format!(
                "version: 2\n\
                 state:\n  - {{ group: base, fields: [{{ name: vx, dtype: f32 }}] }}\n\
                 videos:\n  - {{ name: front, codec: h264 }}\n\
                 views:\n  - {view}\n"
            )
        };
        assert!(RobotSchema::parse(&yaml("{ name: v, rate: 5, include: [base, front] }")).is_ok());
        assert!(err(&yaml("{ name: v, rate: 5, include: [arm] }")).contains("'arm' is neither"));
        assert!(err(&yaml("{ name: v, rate: 5, include: [] }")).contains("`include` is empty"));
        assert!(
            err(&yaml("{ name: v, rate: 5, include: [base, base] }")).contains("included twice")
        );
        let ticked = yaml("{ name: v, rate: 5, include: [base, front], tick: front }");
        let ticked = RobotSchema::parse(&ticked).unwrap();
        assert_eq!(ticked.view("v").unwrap().tick.as_deref(), Some("front"));
        assert!(
            err(&yaml("{ name: v, rate: 5, include: [base], tick: front }"))
                .contains("not in `include`")
        );
        let clash = "version: 2\n\
             state:\n  - { group: front, fields: [{ name: vx, dtype: f32 }] }\n\
             videos:\n  - { name: front, codec: h264 }\n";
        assert!(err(clash).contains("names both a video and a state group"));
    }

    #[test]
    fn json_form_fills_in_defaults() {
        let schema = RobotSchema::parse(
            "version: 2\nstate:\n  - { name: j1, dtype: f32, meta: { unit: rad } }\n\
             rpcs:\n  - { name: home, description: Go home }\n  \
             - { name: stop }\n",
        )
        .unwrap();
        let json = schema.to_json();
        assert_eq!(json["state"][0]["name"], "default");
        assert_eq!(json["state"][0]["rate"], 30.0);
        assert_eq!(json["state"][0]["stall_behavior"], "drop");
        assert_eq!(json["state"][0]["fields"][0]["dtype"], "f32");
        assert_eq!(json["state"][0]["fields"][0]["meta"]["unit"], "rad");
        assert_eq!(json["views"][0]["name"], "default");
        let tools = schema.rpc_tools();
        assert_eq!(tools.as_array().unwrap().len(), 2);
        assert_eq!(tools[0]["name"], "home");
        assert_eq!(tools[0]["description"], "Go home");
        assert_eq!(tools[0]["parameters"]["type"], "object");
        let home = &json["rpcs"][0];
        assert_eq!(
            home,
            &serde_json::json!({
                "name": "home",
                "description": "Go home",
                "params": home["params"],
                "timeout": 10,
            })
        );
    }

    fn rpc(name: &str) -> Rpc {
        Rpc {
            name: name.to_string(),
            description: "Move: (x, y) # not a comment".to_string(),
            params: serde_json::json!({
                "type": "object",
                "properties": { "x": { "type": "number", "description": "m\n\"quoted\"" } },
                "required": ["x"],
            }),
            timeout: Duration::from_millis(1500),
            hidden: false,
        }
    }

    #[test]
    fn rpc_names_are_tool_names() {
        let named = |name: &str| rpc(name).validate();
        for ok in ["move_to", "a", "A-b_9", &"x".repeat(64)] {
            assert!(named(ok).is_ok(), "{ok}");
        }
        for bad in ["", &"x".repeat(65), "arm.move_to", "move to", "bewegung_ü", "portal.x"] {
            let got = named(bad).unwrap_err().to_string();
            assert_eq!(
                got,
                format!(
                    "invalid schema: RPC name `{bad}`: use letters, digits, `_` and `-`, at most 64"
                )
            );
        }
        let no_params = Rpc { params: serde_json::json!(null), ..rpc("go") };
        assert!(no_params.validate().unwrap_err().to_string().contains("JSON Schema object"));
        for timeout in [Duration::ZERO, MAX_RPC_TIMEOUT + Duration::from_nanos(1), Duration::MAX] {
            let error = Rpc { timeout, ..rpc("go") }.validate().unwrap_err().to_string();
            assert!(error.contains("above 0 and at most 3600 seconds"), "{timeout:?}: {error}");
        }
        assert!(Rpc { timeout: MAX_RPC_TIMEOUT, ..rpc("go") }.validate().is_ok());
    }

    #[test]
    fn a_written_schema_has_no_rpcs_section() {
        let refused = "`rpcs` is not a schema section: declare RPCs in code";
        for yaml in ["version: 2\nrpcs:\n  - { name: go }\n", "version: 2\nrpcs: []\n"] {
            assert!(RobotSchema::parse_written(yaml).unwrap_err().to_string().contains(refused));
            assert!(RobotSchema::parse(yaml).is_ok());
        }
        assert!(RobotSchema::parse_written("version: 2\n").is_ok());

        let refused = "the top level must be a block mapping";
        for yaml in [
            "{ version: 2, state: [{ name: j1, dtype: f32 }] }",
            "  version: 2\n  state:\n    - { name: j1, dtype: f32 }\n",
            "version: 2\nstate:\n  - { name: j1, dtype: f32 }\n...\n",
        ] {
            let got = RobotSchema::parse_written(yaml).unwrap_err().to_string();
            assert!(got.contains(refused), "{yaml:?}: {got}");
        }
    }

    #[test]
    fn declared_rpcs_are_appended_and_read_back() {
        let rpcs = [rpc("move_to"), Rpc { timeout: DEFAULT_RPC_TIMEOUT, ..rpc("stop") }];
        for written in [
            "version: 2\n# the arm\nstate:\n  - { name: j1, dtype: f32 }\n",
            "version: 2\nstate:\n  - { name: j1, dtype: f32 }",
            "version: 2\nstate:\n  - { name: j1, dtype: f32 } # last",
            "version: 2\nmeta:\n  notes: |\n    a block scalar\n",
            "version: 2",
        ] {
            let yaml = DeclaredRpcs { written, rpcs: &rpcs }.stored_yaml();
            assert!(yaml.starts_with(written), "{yaml}");
            assert!(
                yaml.contains("\n# Added by Portal from the robot's code.\nrpcs:\n  - {\"name\":")
            );
            let schema = RobotSchema::parse(&yaml).unwrap_or_else(|e| panic!("{e}:\n{yaml}"));
            assert_eq!(schema.rpcs, rpcs);
            assert!(RobotSchema::parse_written(&yaml).is_err());
        }
        assert!(
            DeclaredRpcs { written: "", rpcs: &rpcs }
                .stored_yaml()
                .starts_with("\n# Added by Portal")
        );
        let unchanged = DeclaredRpcs { written: "version: 2", rpcs: &[] };
        assert_eq!(unchanged.stored_yaml(), "version: 2");

        assert_eq!(rpcs[1].to_json()["timeout"], 10);
        assert_eq!(rpcs[0].to_json()["timeout"], 1.5);
        assert!(rpcs[0].to_json().get("hidden").is_none());
        let hidden = Rpc { hidden: true, ..rpcs[0].clone() };
        assert_eq!(hidden.to_json()["hidden"], true);
    }
}
