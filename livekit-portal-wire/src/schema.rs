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
use std::time::Duration;

use serde::Deserialize;

use crate::dtype::DType;
use crate::encoding::payload_len;
use crate::names::GroupKind;

pub const SCHEMA_VERSION: u32 = 2;
/// Largest yaml a data blob holds.
pub const MAX_YAML_BYTES: usize = 50_000;
pub const DEFAULT_VIEW: &str = "default";
const DEFAULT_GROUP: &str = "default";
const DEFAULT_RATE: f64 = 30.0;
const MAX_TRACK_NAME_LEN: usize = 256;
pub const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(10);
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
    #[error("the yaml is {bytes} bytes, over the {max} byte limit of a data blob")]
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
    pub screencast: bool,
    /// `(width, height)`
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
    /// `None` is the first state group, or the first camera in a view of
    /// cameras.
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
    /// Any caller but the active operator is refused.
    pub active_operator_only: bool,
}

impl Rpc {
    pub fn validate(&self) -> Result<(), String> {
        let name = &self.name;
        let allowed = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
        if name.is_empty() || name.len() > MAX_RPC_NAME_LEN || !name.chars().all(allowed) {
            return Err(format!(
                "RPC name `{name}`: use letters, digits, `_` and `-`, at most {MAX_RPC_NAME_LEN}"
            ));
        }
        if !self.params.is_object() {
            return Err(format!("RPC `{name}`: `params` must be a JSON Schema object"));
        }
        if self.timeout.is_zero() {
            return Err(format!("RPC `{name}`: `timeout` must be above 0"));
        }
        Ok(())
    }

    /// Its entry under `rpcs`, every key written.
    pub fn to_json(&self) -> serde_json::Value {
        let secs = self.timeout.as_secs_f64();
        // Whole seconds are written as an integer, as a person would.
        let timeout = match self.timeout.subsec_nanos() {
            0 => serde_json::json!(self.timeout.as_secs()),
            _ => serde_json::json!(secs),
        };
        serde_json::json!({
            "name": self.name,
            "description": self.description,
            "params": self.params,
            "timeout": timeout,
            "active_operator_only": self.active_operator_only,
        })
    }
}

/// A peer's schema as written, and the RPCs it declared in code.
pub struct DeclaredRpcs<'a> {
    pub written: &'a str,
    pub role: Role,
    pub rpcs: &'a [Rpc],
}

impl DeclaredRpcs<'_> {
    /// The schema as stored: as written, with the RPCs appended, one JSON line each.
    pub fn stored_yaml(&self) -> String {
        if self.rpcs.is_empty() {
            return self.written.to_string();
        }
        let mut yaml = self.written.to_string();
        if !yaml.is_empty() && !yaml.ends_with('\n') {
            yaml.push('\n');
        }
        yaml.push_str(&format!(
            "\n# Added by Portal from the {}'s code.\nrpcs:\n",
            self.role.name()
        ));
        for rpc in self.rpcs {
            yaml.push_str(&format!("  - {}\n", rpc.to_json()));
        }
        yaml
    }
}

/// Whose schema it is. Every schema names it, so one passed in the wrong place fails at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Robot,
    Operator,
    Observer,
}

impl Role {
    pub fn name(self) -> &'static str {
        match self {
            Role::Robot => "robot",
            Role::Operator => "operator",
            Role::Observer => "observer",
        }
    }
}

fn check_role(found: Option<Role>, wanted: &[Role]) -> Result<Role, SchemaError> {
    let names = wanted.iter().map(|r| format!("`role: {}`", r.name())).collect::<Vec<_>>();
    let Some(found) = found else {
        return invalid(format!("`role` is missing: add {}", names.join(" or ")));
    };
    if wanted.contains(&found) {
        return Ok(found);
    }
    let hint = if found == Role::Robot {
        ". To check the robot this peer expects, pass the file as the robot schema instead"
    } else {
        ""
    };
    invalid(format!(
        "it is {} {}'s schema (`role: {}`), and {} is needed here{hint}",
        if found == Role::Robot { "a" } else { "an" },
        found.name(),
        found.name(),
        names.join(" or "),
    ))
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
        let raw = parse_raw(yaml)?;
        check_role(raw.role, &[Role::Robot])?;
        Self::try_from(raw)
    }

    /// A robot's schema as written for it: its RPCs are declared in code.
    pub fn parse_written(yaml: &str) -> Result<Self, SchemaError> {
        let raw = written(parse_raw(yaml)?)?;
        check_role(raw.role, &[Role::Robot])?;
        Self::try_from(raw)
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
                    "{context}: '{entry}' is neither a state group nor a camera"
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

    /// Rates, staleness, views, RPCs and `meta` are not compared.
    pub fn wire_differences(&self, other: &RobotSchema) -> Vec<String> {
        let mut out = Vec::new();
        diff_groups("state", &self.state, &other.state, &mut out);
        diff_groups("action", &self.action, &other.action, &mut out);
        if signature(&self.telemetry) != signature(&other.telemetry) {
            out.push("telemetry: fields differ".to_string());
        }
        out
    }
}

impl RobotSchema {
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
                "screencast": v.screencast,
                "width": v.resolution.map(|r| r.0),
                "height": v.resolution.map(|r| r.1),
                "meta": v.meta,
            })
        };
        let view = |v: &View| json!({ "name": v.name, "rate": v.rate, "include": v.include, "tick": v.tick });
        json!({
            "version": SCHEMA_VERSION,
            "role": Role::Robot.name(),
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

/// How an operator or observer describes itself. The data sections belong to the robot: only it
/// defines what is on the wire.
#[derive(Debug, Clone, PartialEq)]
pub struct ParticipantSchema {
    /// `Operator` or `Observer`.
    pub role: Role,
    pub meta: Meta,
    pub rpcs: Vec<Rpc>,
}

impl ParticipantSchema {
    /// As written for an operator or observer: its RPCs are declared in code.
    pub fn parse_written(yaml: &str) -> Result<Self, SchemaError> {
        Self::from_raw(written(parse_raw(yaml)?)?)
    }

    /// As stored, RPCs included.
    pub fn parse(yaml: &str) -> Result<Self, SchemaError> {
        Self::from_raw(parse_raw(yaml)?)
    }

    fn from_raw(raw: RawConfig) -> Result<Self, SchemaError> {
        let role = check_role(raw.role, &[Role::Operator, Role::Observer])?;
        let robot_only = [
            ("state", raw.state.is_empty()),
            ("action", raw.action.is_empty()),
            ("telemetry", raw.telemetry.is_empty()),
            ("videos", raw.videos.is_empty()),
            ("views", raw.views.is_none()),
        ];
        if let Some((section, _)) = robot_only.into_iter().find(|(_, absent)| !absent) {
            return invalid(format!(
                "it has a `{section}` section, which only a robot's schema may have; an operator's \
                 or observer's schema holds only `meta`. To check the robot this peer expects, \
                 pass the file as the robot schema instead"
            ));
        }
        Ok(Self { role, meta: raw.meta, rpcs: rpcs(raw.rpcs)? })
    }

    pub fn to_json(&self) -> serde_json::Value {
        let rpcs: Vec<_> = self.rpcs.iter().map(Rpc::to_json).collect();
        let (version, role) = (SCHEMA_VERSION, self.role.name());
        serde_json::json!({ "version": version, "role": role, "meta": self.meta, "rpcs": rpcs })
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

/// Only Portal writes `rpcs`, from the RPCs declared in code.
fn written(raw: RawConfig) -> Result<RawConfig, SchemaError> {
    match raw.rpcs {
        Some(_) => invalid(NO_RPCS_SECTION.to_string()),
        None => Ok(raw),
    }
}

fn rpcs(raw: Option<Vec<RawRpc>>) -> Result<Vec<Rpc>, SchemaError> {
    let rpcs: Vec<Rpc> =
        raw.unwrap_or_default().into_iter().map(Rpc::try_from).collect::<Result<_, _>>()?;
    check_unique(rpcs.iter().map(|r| &r.name), "rpcs")?;
    Ok(rpcs)
}

fn parse_raw(yaml: &str) -> Result<RawConfig, SchemaError> {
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

fn signature(fields: &[Field]) -> Vec<(&str, DType)> {
    fields.iter().map(|f| (f.name.as_str(), f.dtype)).collect()
}

fn diff_groups(kind: &str, ours: &[Group], theirs: &[Group], out: &mut Vec<String>) {
    for group in ours {
        match theirs.iter().find(|g| g.name == group.name) {
            None => out.push(format!("{kind} group '{}': missing on the other side", group.name)),
            Some(other) if signature(&group.fields) != signature(&other.fields) => {
                out.push(format!("{kind} group '{}': fields differ", group.name));
            }
            Some(_) => {}
        }
    }
    for group in theirs {
        if !ours.iter().any(|g| g.name == group.name) {
            out.push(format!("{kind} group '{}': only on the other side", group.name));
        }
    }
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
    role: Option<Role>,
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
    #[serde(default)]
    screencast: bool,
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
    #[serde(default)]
    active_operator_only: bool,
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
                "'{}' names both a camera and a state group; a view could not tell them apart",
                video.name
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

fn groups(group_kind: GroupKind, entries: Vec<RawEntry>) -> Result<Vec<Group>, SchemaError> {
    let kind = match group_kind {
        GroupKind::State => "state",
        GroupKind::Action => "action",
    };
    let flat = entries.iter().filter(|e| e.group.is_none()).count();
    if flat != 0 && flat != entries.len() {
        return invalid(format!("{kind}: mixes groups with bare fields; use one form"));
    }
    let groups = if flat == 0 {
        entries
            .into_iter()
            .map(|entry| {
                let name = entry.group.unwrap_or_default();
                let context = format!("{kind} group '{name}'");
                // The name ends a track name, so it is kept to characters
                // that are safe there. Dots are namespaces (`arm.left`).
                let segment_ok = |s: &str| {
                    !s.is_empty()
                        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
                };
                if !name.split('.').all(segment_ok) {
                    return invalid(format!(
                        "{context}: a group name is letters, digits, `_` and `-`, in segments \
                         separated by dots"
                    ));
                }
                if "portal.action.".len() + name.len() > MAX_TRACK_NAME_LEN {
                    return invalid(format!("{context}: the name is too long for a track name"));
                }
                if entry.name.is_some() || entry.dtype.is_some() {
                    return invalid(format!("{context}: `name` and `dtype` belong under `fields`"));
                }
                let rate = entry.rate.unwrap_or(DEFAULT_RATE);
                check_rate(rate, &context)?;
                let fields = fields(&context, entry.fields.unwrap_or_default())?;
                if fields.is_empty() {
                    return invalid(format!("{context}: has no fields"));
                }
                if group_kind == GroupKind::Action && entry.stall_behavior.is_some() {
                    return invalid(format!(
                        "{context}: `stall_behavior` is for state groups and cameras; \
                         an action past `max_age_ms` is never run"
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
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        let mut bare = Vec::with_capacity(entries.len());
        for entry in entries {
            let extra = entry.rate.is_some()
                || entry.max_age_ms.is_some()
                || entry.stall_behavior.is_some()
                || entry.fields.is_some();
            let (Some(name), Some(dtype), false) = (entry.name, entry.dtype, extra) else {
                return invalid(format!(
                    "{kind}: a bare field takes `name`, `dtype` and `meta`; anything else needs \
                     a `group`"
                ));
            };
            bare.push(Field { name, dtype, meta: entry.meta });
        }
        vec![Group {
            name: DEFAULT_GROUP.to_string(),
            rate: DEFAULT_RATE,
            max_age_ms: None,
            stall_behavior: StallBehavior::default(),
            fields: fields(kind, bare)?,
            meta: Meta::new(),
        }]
    };
    check_unique(groups.iter().map(|g| &g.name), kind)?;
    // `send_state` and `send_action` take one flat map, so a field name
    // must identify its group.
    check_unique(
        groups.iter().flat_map(|g| &g.fields).map(|f| &f.name),
        &format!("{kind} fields"),
    )?;
    Ok(groups)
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
        check_name(&raw.name, "video")?;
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
            screencast: raw.screencast,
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
            Some(secs) => Duration::try_from_secs_f64(secs).map_err(|_| {
                SchemaError::Invalid(format!("RPC `{}`: `timeout` must be above 0", raw.name))
            })?,
        };
        let rpc = Rpc {
            name: raw.name,
            description: raw.description,
            params: raw
                .params
                .unwrap_or_else(|| serde_json::json!({ "type": "object", "properties": {} })),
            timeout,
            active_operator_only: raw.active_operator_only,
        };
        rpc.validate().map_err(SchemaError::Invalid)?;
        Ok(rpc)
    }
}

fn check_name(name: &str, context: &str) -> Result<(), SchemaError> {
    if name.is_empty() {
        return invalid(format!("{context}: a name is empty"));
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
role: robot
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
    active_operator_only: true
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
        assert!(move_to.active_operator_only);
        let limits = &config.rpcs[1];
        assert_eq!(limits.params, serde_json::json!({ "type": "object", "properties": {} }));
        assert_eq!((limits.timeout, limits.active_operator_only), (DEFAULT_RPC_TIMEOUT, false));
        assert_eq!(limits.description, "");
    }

    #[test]
    fn no_views_means_one_view_of_everything() {
        let config = RobotSchema::parse(
            "version: 2\nrole: robot\n\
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
        assert!(RobotSchema::parse("version: 2\nrole: robot\n").unwrap().views.is_empty());
        let none = "version: 2\nrole: robot\nstate:\n  - { name: j1, dtype: f32 }\nviews: []\n";
        assert!(RobotSchema::parse(none).unwrap().views.is_empty());
    }

    #[test]
    fn a_flat_field_list_is_one_default_group() {
        let config = RobotSchema::parse(
            "version: 2\nrole: robot\nstate:\n  - { name: j1, dtype: f32 }\n  - { name: grip, dtype: bool }\n",
        )
        .unwrap();
        let group = &config.state[0];
        assert_eq!((group.name.as_str(), group.rate, group.payload_len()), ("default", 30.0, 5));
        assert!(
            err("version: 2\nrole: robot\nstate:\n  - { name: j1, dtype: f32 }\n  - { group: g, fields: [{ name: a, dtype: u8 }] }\n")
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
        let group = |body: &str| format!("version: 2\nrole: robot\nstate:\n  - {body}\n");
        for (yaml, want) in [
            (group("{ group: 'a b', fields: [{ name: a, dtype: u8 }] }"), "group name is"),
            (group("{ group: a..b, fields: [{ name: a, dtype: u8 }] }"), "group name is"),
            (group("{ group: g, rate: 0, fields: [{ name: a, dtype: u8 }] }"), "`rate` must be from 0.01 to 10000"),
            (group("{ group: g, rate: 1e-13, fields: [{ name: a, dtype: u8 }] }"), "`rate` must be from 0.01 to 10000"),
            (group("{ group: g, rate: 2e6, fields: [{ name: a, dtype: u8 }] }"), "got 2000000"),
            (group("{ group: g, fields: [] }"), "has no fields"),
            (group("{ group: g, fields: [{ name: a, dtype: f16 }] }"), "unknown variant `f16`, expected one of f64, f32"),
            (group("{ group: g, stall_behavior: freeze, fields: [{ name: a, dtype: u8 }] }"), "unknown variant `freeze`, expected one of drop, hold, omit"),
            (group("{ group: g, fields: [{ name: a, dtype: u8 }, { name: a, dtype: u8 }] }"), "'a' is declared twice"),
            (
                "version: 2\nrole: robot\nstate:\n  - { group: g, fields: [{ name: a, dtype: u8 }] }\n  - { group: h, fields: [{ name: a, dtype: u8 }] }\n".to_string(),
                "state fields: 'a' is declared twice",
            ),
            ("version: 2\nrole: robot\nvideos:\n  - { name: cam, codec: mjpeg }\n".to_string(), "unknown variant `mjpeg`, expected one of h264, vp8"),
            ("version: 2\nrole: robot\nvideos:\n  - { name: cam, codec: h264, width: 640 }\n".to_string(), "`width` and `height` together"),
            ("version: 2\nrole: robot\nrpcs:\n  - { name: portal.x }\n".to_string(), "RPC name `portal.x`: use letters"),
            ("version: 2\nrole: robot\nrpcs:\n  - { name: go, params: 3 }\n".to_string(), "JSON Schema object"),
            ("version: 2\nrole: robot\nrpcs:\n  - { name: go, timeout: 0 }\n".to_string(), "`timeout` must be above 0"),
            ("version: 2\nrole: robot\nrpcs:\n  - { name: go, timeout: -1 }\n".to_string(), "`timeout` must be above 0"),
            ("version: 2\nrole: robot\nrpcs:\n  - { name: go, meta: {} }\n".to_string(), "unknown field `meta`"),
            (group("{ group: g, max_age_m: 5, fields: [{ name: a, dtype: u8 }] }"), "max_age_m"),
            ("version: 2\nrole: robot\nobservation_sync: true\n".to_string(), "observation_sync"),
            (
                "version: 2\nrole: robot\naction:\n  - { group: g, stall_behavior: hold, fields: [{ name: a, dtype: u8 }] }\n".to_string(),
                "`stall_behavior` is for state groups and cameras",
            ),
            (format!("version: 2\nrole: robot\n# {}\n", "x".repeat(MAX_YAML_BYTES)), "over the 50000 byte limit"),
            (group("{ name: a, dtype: u8, rate: 5 }"), "needs a `group`"),
            (group("{ group: g }"), "has no fields"),
            (
                "version: 2\nrole: robot\nstate:\n  - { group: g, fields: [{ name: a, dtype: u8 }] }\n  - { group: g, fields: [{ name: b, dtype: u8 }] }\n".to_string(),
                "'g' is declared twice",
            ),
            (group("{ group: a/b, fields: [{ name: a, dtype: u8 }] }"), "a group name is letters"),
            (group("{ group: g, max_age_ms: 0, fields: [{ name: a, dtype: u8 }] }"), "`max_age_ms` must be above 0"),
            (
                "version: 2\nrole: robot\nvideos:\n  - { name: cam, codec: vp8, max_bitrate_kbps: 0 }\n".to_string(),
                "`max_bitrate_kbps` must be above 0",
            ),
            (
                "version: 2\nrole: robot\nvideos:\n  - { name: cam, codec: vp8 }\n  - { name: cam, codec: vp8 }\n".to_string(),
                "videos: 'cam' is declared twice",
            ),
            (
                "version: 2\nrole: robot\nstate:\n  - { name: a, dtype: u8 }\nviews:\n  - { name: v, include: [default] }\n".to_string(),
                "rate",
            ),
            (
                "version: 2\nrole: robot\nstate:\n  - { name: a, dtype: u8 }\nviews:\n  - { name: v, rate: 5, include: [default] }\n  - { name: v, rate: 5, include: [default] }\n".to_string(),
                "views: 'v' is declared twice",
            ),
            ("version: 2\nrole: robot\nrpcs:\n  - { name: home }\n  - { name: home }\n".to_string(), "rpcs: 'home' is declared twice"),
            (
                "version: 2\nrole: robot\ntelemetry:\n  - { name: a, dtype: u8 }\n  - { name: a, dtype: u8 }\n".to_string(),
                "'a' is declared twice",
            ),
        ] {
            let got = err(&yaml);
            assert!(got.contains(want), "expected '{want}' in '{got}'");
        }
    }

    #[test]
    fn a_robot_schema_says_it_is_one() {
        let err = |yaml: &str| RobotSchema::parse(yaml).unwrap_err().to_string();
        assert!(err("version: 2\n").contains("`role` is missing: add `role: robot`"));
        let got = err("version: 2\nrole: operator\n");
        assert!(
            got.contains("an operator's schema (`role: operator`), and `role: robot` is needed"),
            "{got}"
        );
    }

    #[test]
    fn a_participant_schema_is_meta_and_its_stored_rpcs() {
        let yaml = "version: 2\nrole: operator\nmeta: { description: policy }\nrpcs:\n  - { name: run_task, description: Run. }\n";
        let schema = ParticipantSchema::parse(yaml).unwrap();
        assert_eq!((schema.role, &schema.meta["description"]), (Role::Operator, &"policy".into()));
        assert_eq!(schema.rpc_tools()[0]["name"], "run_task");
        assert_eq!(schema.to_json()["rpcs"][0]["description"], "Run.");
        assert_eq!(
            ParticipantSchema::parse("version: 2\nrole: observer\n").unwrap().role,
            Role::Observer
        );

        for (yaml, want) in [
            (
                "version: 2\nrole: operator\nstate:\n  - { name: a, dtype: u8 }\n",
                "`state` section, which only a robot's",
            ),
            (
                "version: 2\nrole: operator\nvideos:\n  - { name: cam, codec: vp8 }\n",
                "`videos` section",
            ),
            ("version: 2\nrole: operator\nviews: []\n", "`views` section"),
            (
                "version: 2\nrole: operator\nrpcs:\n  - { name: go }\n  - { name: go }\n",
                "'go' is declared twice",
            ),
            ("version: 2\nrole: operator\nrpcs:\n  - { name: portal.x }\n", "use letters, digits"),
            ("version: 2\n", "`role` is missing: add `role: operator` or `role: observer`"),
            (
                "version: 2\nrole: robot\n",
                "a robot's schema (`role: robot`), and `role: operator` or `role: observer` is needed here. To check the robot",
            ),
            ("version: 2\nrole: pilot\n", "unknown variant `pilot`"),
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
                "version: 2\nrole: robot\n\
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
        let clash = "version: 2\nrole: robot\n\
             state:\n  - { group: front, fields: [{ name: vx, dtype: f32 }] }\n\
             videos:\n  - { name: front, codec: h264 }\n";
        assert!(err(clash).contains("names both a camera and a state group"));
    }

    #[test]
    fn json_form_fills_in_defaults() {
        let schema = RobotSchema::parse(
            "version: 2\nrole: robot\nstate:\n  - { name: j1, dtype: f32, meta: { unit: rad } }\n\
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
        assert_eq!(home["timeout"], 10);
        assert_eq!(home["active_operator_only"], false);
    }

    #[test]
    fn wire_differences_are_names_and_dtypes_only() {
        const BASE: &str = "version: 2
role: robot
state:
  - group: arm
    rate: 50
    max_age_ms: 100
    stall_behavior: hold
    fields: [{ name: j1, dtype: f32, meta: { unit: rad } }, { name: grip, dtype: bool }]
  - { group: base, fields: [{ name: vx, dtype: f32 }] }
action:
  - { group: arm, fields: [{ name: j1_cmd, dtype: f32 }] }
telemetry:
  - { name: battery, dtype: f32 }
videos:
  - { name: front, codec: h264 }
views:
  - { name: policy, rate: 10, include: [arm, base] }
rpcs:
  - name: calibrate
";
        let ours = RobotSchema::parse(BASE).unwrap();
        let differences = |old: &str, new: &str| {
            assert!(BASE.contains(old), "{old}");
            ours.wire_differences(&RobotSchema::parse(&BASE.replace(old, new)).unwrap())
        };

        for (old, new) in [
            ("unit: rad", "unit: deg"),
            ("rate: 50", "rate: 25"),
            ("max_age_ms: 100", "max_age_ms: 400"),
            ("stall_behavior: hold", "stall_behavior: omit"),
            (
                "{ name: policy, rate: 10, include: [arm, base] }",
                "{ name: mine, rate: 1, include: [arm] }",
            ),
            ("  - name: calibrate\n", "  - name: home\n"),
            ("codec: h264", "codec: vp8"),
        ] {
            assert!(differences(old, new).is_empty(), "{old} -> {new}");
        }

        for (old, new, want) in [
            (
                "{ name: grip, dtype: bool }",
                "{ name: grip, dtype: u8 }",
                "state group 'arm': fields differ",
            ),
            ("name: j1,", "name: joint1,", "state group 'arm': fields differ"),
            ("base", "wheels", "state group 'base': missing on the other side"),
            (
                "{ name: j1_cmd, dtype: f32 }",
                "{ name: j1_cmd, dtype: f64 }",
                "action group 'arm': fields differ",
            ),
            (
                "{ name: battery, dtype: f32 }",
                "{ name: volts, dtype: f32 }",
                "telemetry: fields differ",
            ),
        ] {
            let got = differences(old, new);
            assert!(got.iter().any(|d| d == want), "{old} -> {new}: {got:?}");
        }

        let empty = RobotSchema::default();
        assert_eq!(ours.wire_differences(&empty).len(), 4);
        assert_eq!(empty.wire_differences(&ours)[0], "state group 'arm': only on the other side");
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
            active_operator_only: true,
        }
    }

    #[test]
    fn rpc_names_are_tool_names() {
        let named = |name: &str| rpc(name).validate();
        for ok in ["move_to", "a", "A-b_9", &"x".repeat(64)] {
            assert!(named(ok).is_ok(), "{ok}");
        }
        for bad in ["", &"x".repeat(65), "arm.move_to", "move to", "bewegung_ü", "portal.x"] {
            let got = named(bad).unwrap_err();
            assert_eq!(
                got,
                format!("RPC name `{bad}`: use letters, digits, `_` and `-`, at most 64")
            );
        }
        let no_params = Rpc { params: serde_json::json!(null), ..rpc("go") };
        assert!(no_params.validate().unwrap_err().contains("JSON Schema object"));
        let no_time = Rpc { timeout: Duration::ZERO, ..rpc("go") };
        assert!(no_time.validate().unwrap_err().contains("`timeout` must be above 0"));
    }

    #[test]
    fn a_written_schema_has_no_rpcs_section() {
        let refused = "`rpcs` is not a schema section: declare RPCs in code";
        for yaml in [
            "version: 2\nrole: robot\nrpcs:\n  - { name: go }\n",
            "version: 2\nrole: robot\nrpcs: []\n",
        ] {
            assert!(RobotSchema::parse_written(yaml).unwrap_err().to_string().contains(refused));
            assert!(RobotSchema::parse(yaml).is_ok());
        }
        let operator = "version: 2\nrole: operator\nrpcs:\n  - { name: go }\n";
        assert!(
            ParticipantSchema::parse_written(operator).unwrap_err().to_string().contains(refused)
        );
        assert!(ParticipantSchema::parse(operator).is_ok());
        assert!(RobotSchema::parse_written("version: 2\nrole: robot\n").is_ok());
    }

    #[test]
    fn declared_rpcs_are_appended_and_read_back() {
        let rpcs = [rpc("move_to"), Rpc { timeout: DEFAULT_RPC_TIMEOUT, ..rpc("stop") }];
        for written in [
            "version: 2\nrole: robot\n# the arm\nstate:\n  - { name: j1, dtype: f32 }\n",
            "version: 2\nrole: robot\nstate:\n  - { name: j1, dtype: f32 }",
            "version: 2\nrole: robot\nstate:\n  - { name: j1, dtype: f32 } # last",
            "version: 2\nrole: robot\nmeta:\n  notes: |\n    a block scalar\n",
            "version: 2\nrole: robot",
        ] {
            let yaml = DeclaredRpcs { written, role: Role::Robot, rpcs: &rpcs }.stored_yaml();
            assert!(yaml.starts_with(written), "{yaml}");
            assert!(
                yaml.contains("\n# Added by Portal from the robot's code.\nrpcs:\n  - {\"name\":")
            );
            let schema = RobotSchema::parse(&yaml).unwrap_or_else(|e| panic!("{e}:\n{yaml}"));
            assert_eq!(schema.rpcs, rpcs);
            assert!(RobotSchema::parse_written(&yaml).is_err());
        }
        assert!(
            DeclaredRpcs { written: "", role: Role::Robot, rpcs: &rpcs }
                .stored_yaml()
                .starts_with("\n# Added by Portal")
        );
        let unchanged =
            DeclaredRpcs { written: "version: 2\nrole: robot", role: Role::Robot, rpcs: &[] };
        assert_eq!(unchanged.stored_yaml(), "version: 2\nrole: robot");

        let entry = rpcs[1].to_json();
        assert_eq!(
            (entry["timeout"].as_u64(), &entry["active_operator_only"]),
            (Some(10), &true.into())
        );
        assert_eq!(rpcs[0].to_json()["timeout"], 1.5);
    }
}
