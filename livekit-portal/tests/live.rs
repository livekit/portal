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

use std::collections::HashMap;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use livekit_portal::{
    DEFAULT_RPC_TIMEOUT, Observer, Operator, Options, ParticipantSchema, PortalError, Robot, Role,
    RpcHandler, RpcMethod, Source, TypedValue, Values,
};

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

const WAIT: Duration = Duration::from_secs(10);

fn url() -> Option<String> {
    std::env::var("PORTAL_LIVE_URL").ok()
}

fn token(room: &str, identity: &str) -> String {
    let env = |name: &str, default: &str| std::env::var(name).unwrap_or(default.to_string());
    let out = Command::new("lk")
        .args(["token", "create", "--join", "--valid-for", "10m"])
        .args(["--api-key", &env("LIVEKIT_API_KEY", "devkey")])
        .args(["--api-secret", &env("LIVEKIT_API_SECRET", "secret")])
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

async fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < WAIT, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn run_robot(robot: &Robot, duration: Duration) {
    let frame = vec![128u8; 320 * 240 * 3];
    let start = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    let mut i = 0u32;
    while start.elapsed() < duration {
        tick.tick().await;
        i += 1;
        let state =
            values(&[("j1", (i as f32).into()), ("j2", 0.5f32.into()), ("vx", (i as f64).into())]);
        robot.send_state(&state, None, None).unwrap();
        robot.send_video_frame("front", &frame, 320, 240, None).unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_session_end_to_end() {
    let Some(url) = url() else {
        return;
    };
    let room = room("session");
    let robot = robot();
    robot.connect(&url, &token(&room, "robot")).await.unwrap();

    let op = Operator::new(Options::default()).unwrap();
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
    observer.connect(&url, &token(&room, "observer")).await.unwrap();
    observer.find_robot_participant(WAIT).await.unwrap();

    op.set_active_operator(Some("op".into())).await.unwrap();
    until("the robot to name the operator", || {
        robot.get_active_operator().as_deref() == Some("op")
    })
    .await;

    let op = Arc::new(op);
    let replier = op.clone();
    op.on_observation(Some("policy"), move |obs| {
        let action = values(&[("j1_cmd", 1.0f32.into()), ("j2_cmd", 2.0f32.into())]);
        replier.send_action(&action, None, None, Some(obs.timestamp_us)).unwrap();
    });

    run_robot(&robot, Duration::from_secs(2)).await;

    let obs = op.get_observation(Some("policy")).expect("a policy observation");
    assert_eq!(obs.groups.keys().collect::<std::collections::BTreeSet<_>>().len(), 2);
    assert_eq!(obs.groups["arm"].source, Source::Live);
    assert_eq!(obs.groups["arm"].values["j2"], TypedValue::F32(0.5));
    assert!(obs.groups["arm"].timestamp_us <= obs.timestamp_us);
    assert!(obs.groups["base"].timestamp_us <= obs.timestamp_us);
    let frame = &obs.frames["front"];
    assert!(frame.timestamp_us <= obs.timestamp_us);
    assert_eq!((frame.width, frame.height), (320, 240));
    assert!(op.get_observation(None).is_some(), "the first view is the default");

    let action = robot.get_action();
    let arm = action.get("arm").expect("an arm action");
    assert_eq!(arm.values["j2_cmd"], TypedValue::F32(2.0));
    assert_eq!(arm.sender, "op");
    assert!(arm.in_reply_to_ts_us.is_some());

    let reply = op.perform_rpc(None, "home", "now".into(), None).await.unwrap();
    assert_eq!(reply, "homed:now");
    robot.send_telemetry(&values(&[("battery", 0.9f32.into())]), None).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;
    robot.send_telemetry(&values(&[("battery", 0.8f32.into())]), None).unwrap();
    until("telemetry", || observer.get_telemetry("robot").is_some()).await;

    let metrics = op.get_metrics();
    println!("operator metrics: {metrics:?}");

    robot.disconnect().await.unwrap();
    until("the robot to be gone", || op.get_robot_participant().is_none()).await;
    robot.connect(&url, &token(&room, "robot")).await.unwrap();
    until("the robot to be back", || op.get_robot_participant().is_some()).await;
    let reply = op.perform_rpc(None, "home", "again".into(), None).await.unwrap();
    assert_eq!(reply, "homed:again", "its RPCs are served again");

    op.disconnect().await.unwrap();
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
    let lists: Arc<parking_lot::Mutex<Vec<Vec<String>>>> = Arc::default();
    let seen = lists.clone();
    robot.on_participants_changed(move |list| {
        seen.lock().push(list.iter().map(|p| p.identity().to_string()).collect());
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
    until("the operator to be gone", || robot.get_participants().len() == 1).await;
    let lists = lists.lock().clone();
    assert_eq!(lists.last().unwrap(), &["obs"], "{lists:?}");
    assert!(lists.iter().any(|l| l.len() == 2), "{lists:?}");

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
    let nap: RpcHandler = Arc::new(|_| {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok("awake".into())
        })
    });
    robot.register_rpc(RpcMethod { timeout: Duration::from_secs(1), ..rpc("nap", nap) }).unwrap();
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
    assert_eq!(names, ["robot_home", "robot_nap"]);
    assert_eq!(tools[1]["parameters"]["type"], "object");

    // Declared 1 s, the handler takes 3 s: the default 10 s would wait for it.
    let napped = found.call("nap", serde_json::json!({})).await;
    assert!(
        matches!(&napped, Err(PortalError::Rpc(e)) if e.to_string().contains("timeout")),
        "{napped:?}"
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
    robot.connect(&url, &token(&room, "robot")).await.unwrap();
    let op = Operator::new(Options::default()).unwrap();
    op.connect(&url, &token(&room, "op")).await.unwrap();
    op.find_robot_participant(WAIT).await.unwrap();
    op.set_active_operator(Some("op".into())).await.unwrap();

    let action = values(&[("j1_cmd", 1.0f32.into()), ("j2_cmd", 2.0f32.into())]);
    let drive = || {
        let _ = op.send_action(&action, None, None, None);
        !robot.get_action().is_empty()
    };
    until("the robot to take actions", drive).await;

    for (who, peer) in [("robot", &*robot), ("operator", &**op)] {
        peer.simulate_reconnect(full).await.unwrap();
        let since = robot.get_time_us();
        let fresh = || {
            drive();
            robot.get_action().get("arm").is_some_and(|a| a.timestamp_us > since)
        };
        until(&format!("actions after the {who} reconnected"), fresh).await;
        assert_eq!(robot.get_participants().len(), 1, "after the {who} reconnected");
        assert!(op.get_robot_participant().is_some(), "after the {who} reconnected");
        op.set_active_operator(Some("op".into())).await.unwrap();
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
async fn nothing_from_before_a_disconnect_is_read_after_it() {
    let Some(url) = url() else {
        return;
    };
    let room = room("stale");
    let robot = robot();
    robot.connect(&url, &token(&room, "robot")).await.unwrap();
    let op = Operator::new(Options::default()).unwrap();
    // A callback still running when the disconnect finishes.
    let entered = Arc::new(AtomicU64::new(0));
    let seen = entered.clone();
    op.on_state(move |_| {
        if seen.fetch_add(1, Ordering::SeqCst) == 0 {
            std::thread::sleep(Duration::from_millis(500));
        }
    });
    op.connect(&url, &token(&room, "op")).await.unwrap();
    op.find_robot_participant(WAIT).await.unwrap();
    let streaming = tokio::spawn(async move {
        run_robot(&robot, Duration::from_secs(3)).await;
        robot
    });
    until("the first state", || entered.load(Ordering::SeqCst) > 0).await;
    op.disconnect().await.unwrap();
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(op.get_state("arm").is_none() && op.get_state("base").is_none());

    streaming.await.unwrap().disconnect().await.unwrap();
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
    let seen: Arc<parking_lot::Mutex<Seen>> = Arc::default();
    for (name, _) in cameras {
        let seen = seen.clone();
        op.on_video_frame(name, move |frame| {
            let mean = frame.data.iter().map(|&b| b as f64).sum::<f64>() / frame.data.len() as f64;
            let mut seen = seen.lock();
            let entry = seen.entry(name.to_string()).or_insert((0, (0, 0), 0.0));
            *entry = (entry.0 + 1, (frame.width, frame.height), mean);
        });
    }
    let picture = vec![200u8; (width * height * 3) as usize];
    let start = Instant::now();
    while seen.lock().len() < cameras.len() || seen.lock().values().any(|(n, ..)| *n < 3) {
        assert!(start.elapsed() < Duration::from_secs(30), "frames: {:?}", seen.lock());
        for (name, _) in cameras {
            robot.send_video_frame(name, &picture, width, height, None).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    for (name, (_, size, mean)) in seen.lock().iter() {
        assert_eq!(*size, (width, height), "{name}");
        // Lossy compression and a colour-space round trip: close, not equal.
        assert!((mean - 200.0).abs() < 12.0, "{name}: mean pixel {mean}");
    }

    op.disconnect().await.unwrap();
    robot.disconnect().await.unwrap();
}
