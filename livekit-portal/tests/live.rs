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

//! Skipped unless `PORTAL_LIVE_URL` points at a LiveKit server started with
//! `enable_participant_data_blob: true`. Tokens are minted with the `lk` CLI.

use std::collections::{BTreeSet, HashMap};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use livekit_portal::{
    DEFAULT_RPC_TIMEOUT, Observer, Operator, Options, ParticipantSchema, PerformRpc, PortalError,
    Robot, Role, RpcHandler, RpcMethod, SendAction, SendVideoFrame, Source, TypedValue, Values,
};
use tokio::sync::watch;

const SCHEMA: &str = r#"
version: 2
meta: { description: "Test arm" }

state:
  - group: arm
    rate: 50
    fields:
      - { name: j1, dtype: f32 }   # shoulder
      - { name: j2, dtype: f32 }
  - group: base
    rate: 10
    fields: [{ name: vx, dtype: f64 }]

action:
  - group: arm
    rate: 50
    max_age_ms: 300
    fields: [{ name: j1_cmd, dtype: f32 }, { name: j2_cmd, dtype: f32 }]

telemetry:
  - { name: battery, dtype: f32 }

videos:
  - { name: front, codec: vp8, rate: 30, width: 320, height: 240 }

views:
  - { name: fast, rate: 50, include: [arm] }
  - { name: policy, rate: 10, include: [arm, base, front] }
"#;

/// Guards against a hang only: every wait is for a condition.
const WAIT: Duration = Duration::from_secs(10);

fn url() -> Option<String> {
    std::env::var("PORTAL_LIVE_URL").ok()
}

fn lk() -> Command {
    let env = |name: &str, default: &str| std::env::var(name).unwrap_or(default.to_string());
    let mut lk = Command::new("lk");
    lk.args(["--api-key", &env("LIVEKIT_API_KEY", "devkey")])
        .args(["--api-secret", &env("LIVEKIT_API_SECRET", "secret")]);
    lk
}

fn token(room: &str, identity: &str) -> String {
    let out = lk()
        .args(["token", "create", "--join", "--valid-for", "10m"])
        .args(["--room", room, "--identity", identity])
        .args(["--grant", r#"{"canUpdateOwnMetadata":true}"#])
        .output()
        .expect("the lk CLI mints the test tokens");
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().find_map(|l| l.strip_prefix("Access token: "));
    line.unwrap_or_else(|| panic!("no token in lk output: {text}")).trim().to_string()
}

fn room(name: &str) -> String {
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    format!("portal-{name}-{}", nonce.as_millis())
}

fn values(pairs: &[(&str, TypedValue)]) -> Values {
    pairs.iter().map(|(name, value)| (name.to_string(), *value)).collect()
}

fn rpc(name: &str, handler: RpcHandler) -> RpcMethod {
    RpcMethod {
        name: name.into(),
        description: format!("{name}, for the test."),
        params: serde_json::json!({ "type": "object", "properties": {} }),
        timeout: DEFAULT_RPC_TIMEOUT,
        hidden: false,
        handler,
    }
}

fn robot() -> Robot {
    let robot = Robot::new(SCHEMA, Options::default()).unwrap();
    let home: RpcHandler =
        Arc::new(|data| Box::pin(async move { Ok(format!("homed:{}", data.payload)) }));
    robot.register_rpc(rpc("home", home)).unwrap();
    robot
}

fn home(payload: &str) -> PerformRpc<'_> {
    PerformRpc { method: "home", payload: payload.into(), ..Default::default() }
}

/// What a callback reports, to wait on: `report` goes into the callback.
fn watched<T: Send + Sync + 'static>(init: T) -> (impl Fn(T) + use<T>, watch::Receiver<T>) {
    let (tx, rx) = watch::channel(init);
    (move |value| drop(tx.send_replace(value)), rx)
}

async fn until<T>(what: &str, rx: &mut watch::Receiver<T>, ready: impl FnMut(&T) -> bool) {
    let waited = tokio::time::timeout(WAIT, rx.wait_for(ready)).await;
    assert!(matches!(waited, Ok(Ok(_))), "timed out waiting for {what}");
}

/// Repeats `act` at a robot's pace until `ready`.
async fn repeat_until<T>(
    what: &str,
    rx: &mut watch::Receiver<T>,
    ready: impl FnMut(&T) -> bool,
    mut act: impl FnMut(),
) {
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    let acting = async {
        loop {
            tick.tick().await;
            act();
        }
    };
    tokio::select! {
        _ = acting => {}
        _ = until(what, rx, ready) => {}
    }
}

/// Streams state and video until dropped.
struct Streaming(tokio::task::JoinHandle<()>);

impl Drop for Streaming {
    fn drop(&mut self) {
        self.0.abort();
    }
}

fn stream(robot: Arc<Robot>) -> Streaming {
    Streaming(tokio::spawn(async move {
        let frame = vec![128u8; 320 * 240 * 3];
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        for i in 0u32..u32::MAX {
            tick.tick().await;
            let state = values(&[
                ("j1", (i as f32).into()),
                ("j2", 0.5f32.into()),
                ("vx", (i as f64).into()),
            ]);
            robot.send_state(&state).unwrap();
            let video = SendVideoFrame {
                video: "front",
                rgb: &frame,
                width: 320,
                height: 240,
                ..Default::default()
            };
            robot.send_video_frame(video).unwrap();
        }
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_end_to_end() {
    let Some(url) = url() else {
        return;
    };
    let room = room("session");
    let robot = Arc::new(robot());
    let (report, mut operator) = watched(None);
    robot.on_active_operator_changed(move |id| report(id.map(str::to_string)));
    let (report, mut action) = watched(None);
    robot.on_action(move |action| report(Some(action.clone())));
    robot.connect(&url, &token(&room, "robot")).await.unwrap();

    let op = Arc::new(Operator::new(Options::default()).unwrap());
    let (report, mut robot_seen) = watched(None);
    op.on_robot_changed(move |robot| report(robot.map(|r| r.identity().to_string())));
    op.connect(&url, &token(&room, "op")).await.unwrap();
    let found = op.find_robot_participant(WAIT).await.unwrap();
    assert_eq!(found.identity(), "robot");
    assert_eq!(found.get_raw_schema(), &*robot.get_raw_schema());
    assert!(found.get_raw_schema().starts_with(SCHEMA), "comments and all");
    assert_eq!(found.get_schema(), &robot.get_schema());
    assert_eq!(found.get_schema().rpcs[0].description, "home, for the test.");
    assert!(found.get_raw_schema().contains("# shoulder"));
    assert!(op.is_time_synced());
    let names: Vec<_> = op.get_views().into_iter().map(|v| v.name).collect();
    assert_eq!(names, ["fast", "policy"]);

    let observer = Observer::new(Options::default()).unwrap();
    let (report, mut telemetry) = watched(false);
    observer.on_telemetry(move |t| report(t.sender == "robot"));
    observer.connect(&url, &token(&room, "observer")).await.unwrap();
    observer.find_robot_participant(WAIT).await.unwrap();

    op.set_active_operator(Some("op".into())).await.unwrap();
    until("the robot to name the operator", &mut operator, |id| id.as_deref() == Some("op")).await;

    let replier = op.clone();
    op.on_observation(Some("policy"), move |obs| {
        let action = values(&[("j1_cmd", 1.0f32.into()), ("j2_cmd", 2.0f32.into())]);
        let reply = SendAction { in_reply_to_ts_us: Some(obs.timestamp_us), ..(&action).into() };
        replier.send_action(reply).unwrap();
    });

    let streaming = stream(robot.clone());
    let answered = |a: &Option<livekit_portal::Action>| {
        a.as_ref().is_some_and(|a| a.in_reply_to_ts_us.is_some())
    };
    until("an action answering an observation", &mut action, answered).await;
    drop(streaming);

    let obs = op.get_observation(Some("policy")).expect("a policy observation");
    assert_eq!(obs.groups.keys().collect::<BTreeSet<_>>().len(), 2);
    assert_eq!(obs.groups["arm"].source, Source::Live);
    assert_eq!(obs.groups["arm"].values["j2"], TypedValue::F32(0.5));
    assert!(obs.groups["arm"].timestamp_us <= obs.timestamp_us);
    assert!(obs.groups["base"].timestamp_us <= obs.timestamp_us);
    let frame = &obs.frames["front"];
    assert!(frame.timestamp_us <= obs.timestamp_us);
    assert_eq!((frame.width, frame.height), (320, 240));
    assert!(op.get_observation(None).is_some(), "the first view is the default");

    let arm = robot.get_action("arm").expect("an arm action");
    assert_eq!(arm.values["j2_cmd"], TypedValue::F32(2.0));
    assert_eq!(arm.sender, "op");
    assert_eq!(robot.get_actions().len(), 1);

    let reply = op.perform_rpc(home("now")).await.unwrap();
    assert_eq!(reply, "homed:now");
    let battery = values(&[("battery", 0.9f32.into())]);
    let send = || robot.send_telemetry(&battery).unwrap();
    repeat_until("telemetry", &mut telemetry, |seen| *seen, send).await;
    assert!(observer.get_telemetry("robot").is_some());

    let metrics = op.get_metrics();
    println!("operator metrics: {metrics:?}");

    robot.disconnect().await.unwrap();
    until("the robot to be gone", &mut robot_seen, Option::is_none).await;
    robot.connect(&url, &token(&room, "robot")).await.unwrap();
    until("the robot to be back", &mut robot_seen, Option::is_some).await;
    let reply = op.perform_rpc(home("again")).await.unwrap();
    assert_eq!(reply, "homed:again", "its RPCs are served again");

    op.disconnect().await.unwrap();
    assert!(op.get_observation(None).is_none(), "nothing from before a disconnect is read");
    assert!(op.get_state("arm").is_none());
    observer.disconnect().await.unwrap();
    robot.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_participant_is_listed_with_its_role_and_meta() {
    let Some(url) = url() else {
        return;
    };
    let room = room("participants");
    let robot = robot();
    let (tx, mut lists) = watch::channel(Vec::<Vec<String>>::new());
    robot.on_participants_changed(move |list| {
        let ids = list.iter().map(|p| p.identity().to_string()).collect();
        tx.send_modify(|lists| lists.push(ids));
    });
    robot.connect(&url, &token(&room, "robot")).await.unwrap();

    let meta = serde_json::json!({ "description": "A policy." }).as_object().unwrap().clone();
    let op = Operator::new(Options { meta: meta.clone(), ..Options::default() }).unwrap();
    op.connect(&url, &token(&room, "op")).await.unwrap();
    let observer = Observer::new(Options::default()).unwrap();
    observer.connect(&url, &token(&room, "obs")).await.unwrap();

    let found_op = robot.find_participant("op", WAIT).await.unwrap();
    assert_eq!((found_op.role(), &found_op.get_schema().meta), (Role::Operator, &meta));
    let found_obs = robot.find_participant("obs", WAIT).await.unwrap();
    assert_eq!(found_obs.role(), Role::Observer);
    assert_eq!(**found_obs.get_schema(), ParticipantSchema::default());
    assert_eq!(found_obs.get_raw_schema(), "# Written by Portal\nversion: 2\nmeta: {}\n");
    let from_obs = observer.find_participant("op", WAIT).await.unwrap();
    assert_eq!(from_obs.get_schema().meta, meta);
    let ids: Vec<_> = robot.get_participants().iter().map(|p| p.identity().to_string()).collect();
    assert_eq!(ids, ["obs", "op"]);
    assert!(observer.get_participants().iter().all(|p| p.identity() != "robot"));

    let missing = robot.find_participant("nobody", Duration::from_millis(300)).await;
    assert!(matches!(missing, Err(PortalError::NoParticipant(id)) if id == "nobody"));

    op.disconnect().await.unwrap();
    let only_obs = |lists: &Vec<Vec<String>>| lists.last().is_some_and(|l| l == &["obs"]);
    until("the operator to be gone", &mut lists, only_obs).await;
    assert!(lists.borrow().iter().any(|l| l.len() == 2), "{:?}", lists.borrow());

    observer.disconnect().await.unwrap();
    robot.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rpcs_are_called_with_json_arguments() {
    let Some(url) = url() else {
        return;
    };
    let room = room("rpc");
    let robot = robot();
    let whoami: RpcHandler = Arc::new(|data| {
        Box::pin(async move { Ok(serde_json::json!(data.caller_identity).to_string()) })
    });
    robot.register_rpc(RpcMethod { hidden: true, ..rpc("whoami", whoami) }).unwrap();
    let never: RpcHandler = Arc::new(|_| Box::pin(std::future::pending()));
    let declared = Duration::from_secs(1);
    robot.register_rpc(RpcMethod { timeout: declared, ..rpc("never", never) }).unwrap();
    robot.connect(&url, &token(&room, "robot")).await.unwrap();
    let late: RpcHandler = Arc::new(|_| Box::pin(async move { Ok(String::new()) }));
    let refused = robot.register_rpc(rpc("late", late));
    assert!(matches!(refused, Err(PortalError::RpcAfterConnect)));
    assert_eq!(robot.get_rpcs().len(), 3);

    let op = Operator::new(Options::default()).unwrap();
    let echo: RpcHandler = Arc::new(|data| Box::pin(async move { Ok(data.payload) }));
    op.register_rpc(rpc("echo", echo)).unwrap();
    op.connect(&url, &token(&room, "op")).await.unwrap();
    let found = op.find_robot_participant(WAIT).await.unwrap();
    // Hidden: it answers by name, but no tool lists it.
    assert_eq!(found.call("whoami", serde_json::json!({})).await.unwrap(), "op");
    let tools = found.get_rpc_tool_schemas("robot_");
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["robot_home", "robot_never"]);
    assert_eq!(tools[1]["parameters"]["type"], "object");

    // It never answers: the call ends at the declared 1 s, not the default 10 s.
    let unanswered = found.call("never", serde_json::json!({})).await;
    assert!(
        matches!(&unanswered, Err(PortalError::Rpc(e)) if e.to_string().contains("timeout")),
        "{unanswered:?}"
    );

    let op_seen = robot.find_participant("op", WAIT).await.unwrap();
    let arguments = serde_json::json!({ "x": [1, 2.5] });
    assert_eq!(op_seen.call("echo", arguments.clone()).await.unwrap(), arguments);
    assert_eq!(op_seen.get_rpc_tool_schemas("")[0]["name"], "echo");

    op.disconnect().await.unwrap();
    robot.disconnect().await.unwrap();
}

async fn control_survives_a_reconnect(full: bool) {
    let Some(url) = url() else {
        return;
    };
    let room = room(if full { "restart" } else { "resume" });
    let robot = robot();
    let (report, mut latest) = watched(0);
    robot.on_action(move |action| report(action.timestamp_us));
    let (report, mut listed) = watched(0);
    robot.on_participants_changed(move |list| report(list.len()));
    robot.connect(&url, &token(&room, "robot")).await.unwrap();
    let op = Operator::new(Options::default()).unwrap();
    let (report, mut robot_seen) = watched(false);
    op.on_robot_changed(move |robot| report(robot.is_some()));
    op.connect(&url, &token(&room, "op")).await.unwrap();
    op.find_robot_participant(WAIT).await.unwrap();
    op.set_active_operator(Some("op".into())).await.unwrap();

    let action = values(&[("j1_cmd", 1.0f32.into()), ("j2_cmd", 2.0f32.into())]);
    let drive = || drop(op.send_action(&action));
    repeat_until("the robot to take actions", &mut latest, |ts| *ts > 0, drive).await;

    for (who, peer) in [("robot", &*robot), ("operator", &**op)] {
        peer.simulate_reconnect(full).await.unwrap();
        let since = robot.get_time_us();
        let what = format!("actions after the {who} reconnected");
        repeat_until(&what, &mut latest, |ts| *ts > since, drive).await;
        assert!(robot.get_action("arm").is_some_and(|a| a.timestamp_us > since));
        until(&format!("the operator listed after the {who} reconnected"), &mut listed, |n| {
            *n == 1
        })
        .await;
        until(&format!("the robot seen after the {who} reconnected"), &mut robot_seen, |seen| {
            *seen
        })
        .await;
    }

    op.disconnect().await.unwrap();
    robot.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_survives_a_resumed_connection() {
    control_survives_a_reconnect(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_survives_a_restarted_connection() {
    control_survives_a_reconnect(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_the_server_removes_can_connect_again() {
    let Some(url) = url() else {
        return;
    };
    let room = room("removed");
    let robot = robot();
    robot.connect(&url, &token(&room, "robot")).await.unwrap();
    let op = Arc::new(Operator::new(Options::default()).unwrap());
    let (report, mut reason) = watched(None);
    op.on_disconnected(move |why| report(Some(why.to_string())));
    let (report, mut robot_seen) = watched(None);
    op.on_robot_changed(move |robot| report(robot.map(|r| r.identity().to_string())));
    op.connect(&url, &token(&room, "op")).await.unwrap();
    op.find_robot_participant(WAIT).await.unwrap();

    let waiting = op.clone();
    let pending = tokio::spawn(async move { waiting.find_participant("nobody", WAIT).await });
    let removed = lk()
        .args(["--url", &url.replacen("ws", "http", 1)])
        .args(["room", "participants", "remove", "--room", &room, "--identity", "op"])
        .output()
        .expect("the lk CLI removes the participant");
    assert!(removed.status.success(), "{}", String::from_utf8_lossy(&removed.stderr));
    let kicked = |why: &Option<String>| why.as_deref() == Some("PARTICIPANT_REMOVED");
    until("the server to remove the operator", &mut reason, kicked).await;
    let ended = pending.await.unwrap();
    assert!(matches!(ended, Err(PortalError::NotConnected)), "{ended:?}");
    assert!(op.get_robot_participant().is_none());
    let before = op.find_robot_participant(WAIT).await;
    assert!(matches!(before, Err(PortalError::NotConnected)), "{before:?}");

    op.connect(&url, &token(&room, "op")).await.unwrap();
    op.find_robot_participant(WAIT).await.unwrap();
    assert_eq!(op.perform_rpc(home("back")).await.unwrap(), "homed:back");

    // Dropped without `disconnect`: it still leaves the room.
    drop(robot);
    until("the dropped robot to leave", &mut robot_seen, Option::is_none).await;
    op.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn frames_flow_for_every_codec_and_encoder_option() {
    let Some(url) = url() else {
        return;
    };
    let cameras = [
        ("h264", "codec: h264"),
        ("h265", "codec: h265"),
        ("vp8", "codec: vp8"),
        ("vp9", "codec: vp9"),
        ("av1", "codec: av1"),
        ("bitrate", "codec: h264, max_bitrate_kbps: 300"),
        ("simulcast", "codec: h264, simulcast: true"),
    ];
    let (width, height) = (64u32, 48u32);
    let videos: String = cameras
        .iter()
        .map(|(name, options)| {
            format!(
                "  - {{ name: {name}, {options}, rate: 30, width: {width}, height: {height} }}\n"
            )
        })
        .collect();
    let schema = format!("version: 2\nvideos:\n{videos}views: []\n");
    let room = room("codecs");
    let robot = Robot::new(&schema, Options::default()).unwrap();
    robot.connect(&url, &token(&room, "robot")).await.unwrap();
    let op = Operator::new(Options::default()).unwrap();
    op.connect(&url, &token(&room, "op")).await.unwrap();
    op.find_robot_participant(WAIT).await.unwrap();

    // Per camera: frames decoded, and the last one's size and mean pixel.
    type Seen = HashMap<String, (u32, (u32, u32), f64)>;
    let (tx, mut seen) = watch::channel(Seen::new());
    let tx = Arc::new(tx);
    for (name, _) in cameras {
        let tx = tx.clone();
        op.on_video_frame(name, move |frame| {
            let rgb = frame.pixels.rgb();
            let mean = rgb.iter().map(|&b| b as f64).sum::<f64>() / rgb.len() as f64;
            tx.send_modify(|seen| {
                let entry = seen.entry(name.to_string()).or_insert((0, (0, 0), 0.0));
                *entry = (entry.0 + 1, (frame.width, frame.height), mean);
            });
        });
    }
    let picture = vec![200u8; (width * height * 3) as usize];
    let send = || {
        for (video, _) in cameras {
            let frame = SendVideoFrame { video, rgb: &picture, width, height, timestamp_us: None };
            robot.send_video_frame(frame).unwrap();
        }
    };
    let every = |seen: &Seen| seen.len() == cameras.len() && seen.values().all(|(n, ..)| *n >= 3);
    repeat_until("frames of every camera", &mut seen, every, send).await;
    for (name, (_, size, mean)) in seen.borrow().iter() {
        assert_eq!(*size, (width, height), "{name}");
        // Lossy compression and a colour-space round trip: close, not equal.
        assert!((mean - 200.0).abs() < 12.0, "{name}: mean pixel {mean}");
    }

    op.disconnect().await.unwrap();
    robot.disconnect().await.unwrap();
}
