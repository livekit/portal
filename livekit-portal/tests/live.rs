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
    RpcHandler, RpcMethod, Source, TypedValue, Values, View,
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
    let base_states = Arc::new(AtomicU64::new(0));
    let counter = base_states.clone();
    observer.on_state(move |state| {
        if state.group == "base" {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    });

    op.add_view(View { name: "mine".into(), rate: 5.0, include: vec!["base".into()], tick: None })
        .unwrap();
    assert!(matches!(
        op.add_view(View {
            name: "bad".into(),
            rate: 5.0,
            include: vec!["nope".into()],
            tick: None
        }),
        Err(PortalError::InvalidView(_))
    ));

    let counts: Arc<parking_lot::Mutex<HashMap<String, u64>>> = Arc::default();
    let seen = counts.clone();
    op.on_observation(None, move |obs| {
        *seen.lock().entry(obs.view.clone()).or_default() += 1;
    });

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

    let seconds = 4;
    run_robot(&robot, Duration::from_secs(seconds)).await;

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

    // Thinning lets a stream run up to a quarter above its rate, and the
    // first second is startup.
    let counts = counts.lock().clone();
    let rate = |view: &str| counts.get(view).copied().unwrap_or(0) as f64 / seconds as f64;
    println!("observations per second: {counts:?} over {seconds}s");
    assert!((35.0..=63.0).contains(&rate("fast")), "fast at {}", rate("fast"));
    assert!((6.0..=12.6).contains(&rate("policy")), "policy at {}", rate("policy"));
    assert!((3.0..=6.3).contains(&rate("mine")), "mine at {}", rate("mine"));

    let base_rate = base_states.load(Ordering::Relaxed) as f64 / seconds as f64;
    assert!((6.0..=12.6).contains(&base_rate), "base at {base_rate}");

    let action = robot.get_action();
    let arm = action.get("arm").expect("an arm action");
    assert_eq!(arm.values["j2_cmd"], TypedValue::F32(2.0));
    assert_eq!(arm.sender, "op");
    assert!(arm.in_reply_to_ts_us.is_some());
    // The last observations wait up to two view periods for samples that
    // never come, and are answered then: leave room for those answers.
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert!(robot.get_action().is_empty(), "older than max_age");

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

    op.disconnect().await.unwrap();
    observer.disconnect().await.unwrap();
    robot.disconnect().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_operator_takes_robots_with_different_schemas() {
    let Some(url) = url() else {
        return;
    };
    let room = room("any-robot");
    let op = Operator::new(Options::default()).unwrap();
    let changes = Arc::new(AtomicU64::new(0));
    let counted = changes.clone();
    op.on_robot_changed(move |robot| {
        if robot.is_some() {
            counted.fetch_add(1, Ordering::SeqCst);
        }
    });
    op.connect(&url, &token(&room, "op")).await.unwrap();

    let other = SCHEMA.replace("{ name: j1, dtype: f32 }", "{ name: j1, dtype: f64 }");
    for (i, schema) in [SCHEMA, other.as_str()].into_iter().enumerate() {
        let robot = Robot::new(schema, Options::default()).unwrap();
        robot.connect(&url, &token(&room, "robot")).await.unwrap();
        let found = op.find_robot_participant(WAIT).await.unwrap();
        assert_eq!(found.get_raw_schema(), schema);
        let action = values(&[("j1_cmd", 1.0f32.into()), ("j2_cmd", 2.0f32.into())]);
        op.send_action(&action, None, None, None).unwrap();
        robot.disconnect().await.unwrap();
        until("the robot to be gone", || op.get_robot_participant().is_none()).await;
        assert_eq!(changes.load(Ordering::SeqCst), i as u64 + 1);
    }
    op.disconnect().await.unwrap();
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
    robot.register_rpc(rpc("whoami", whoami)).unwrap();
    robot.connect(&url, &token(&room, "robot")).await.unwrap();
    let late: RpcHandler = Arc::new(|_| Box::pin(async move { Ok(String::new()) }));
    let refused = robot.register_rpc(rpc("late", late));
    assert!(matches!(refused, Err(PortalError::RpcAfterConnect)));
    assert_eq!(robot.get_rpcs().len(), 2);

    let op = Operator::new(Options::default()).unwrap();
    let echo: RpcHandler = Arc::new(|data| Box::pin(async move { Ok(data.payload) }));
    op.register_rpc(rpc("echo", echo)).unwrap();
    op.connect(&url, &token(&room, "op")).await.unwrap();
    let found = op.find_robot_participant(WAIT).await.unwrap();
    assert_eq!(found.call("whoami", serde_json::json!({})).await.unwrap(), "op");
    let tools = found.get_rpc_tool_schemas("robot_");
    let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names, ["robot_home", "robot_whoami"]);
    assert_eq!(tools[1]["parameters"]["type"], "object");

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
        // Past the reconnect and the action's max age, so only actions sent after count.
        tokio::time::sleep(Duration::from_secs(4)).await;
        until(&format!("actions after the {who} reconnected"), drive).await;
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
