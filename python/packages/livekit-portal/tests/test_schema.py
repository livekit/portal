# Copyright 2026 LiveKit, Inc.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

from __future__ import annotations

import json
import pathlib

import pytest

from livekit.portal import (
    ActionSubscription,
    Observer,
    Operator,
    ParticipantSchema,
    PortalError,
    Robot,
    RobotParticipant,
    RobotSchema,
    View,
)
from livekit.portal import livekit_portal_ffi as ffi

REPO = pathlib.Path(__file__).resolve().parents[4]
VECTOR = REPO / "livekit-portal-wire" / "vectors" / "robot.yaml"

YAML = """
version: 2
state:
  - group: arm
    rate: 50
    fields:
      - { name: j1, dtype: f32 }   # shoulder
      - { name: grip, dtype: bool }
action:
  - { name: j1_cmd, dtype: f32 }
"""
AS_DICT = {
    "version": 2,
    "state": [
        {
            "group": "arm",
            "rate": 50,
            "fields": [{"name": "j1", "dtype": "f32"}, {"name": "grip", "dtype": "bool"}],
        }
    ],
    "action": [{"name": "j1_cmd", "dtype": "f32"}],
}


def _with(**sections) -> dict:
    return {"version": 2, "state": [{"name": "j", "dtype": "f32"}], **sections}


def test_path_text_and_dict_give_the_same_schema(tmp_path):
    path = tmp_path / "robot.yaml"
    path.write_text(YAML)
    schemas = [Robot(src).get_schema() for src in (YAML, str(path), path, AS_DICT)]
    assert all(s == schemas[0] for s in schemas)
    assert list(schemas[0].state["arm"].fields) == ["j1", "grip"]


def test_raw_schema_is_the_text_as_written(tmp_path):
    path = tmp_path / "robot.yaml"
    path.write_text(YAML)
    assert Robot(YAML).get_raw_schema() == YAML
    assert "# shoulder" in Robot(path).get_raw_schema()
    raw = Robot(AS_DICT).get_raw_schema()
    assert raw.splitlines()[0] == '"version": 2'
    assert RobotSchema.parse(raw) == Robot(YAML).get_schema()


def test_a_missing_file_and_a_wrong_type_fail_plainly(tmp_path):
    with pytest.raises(FileNotFoundError):
        Robot(str(tmp_path / "nope.yaml"))
    with pytest.raises(TypeError, match="a path, yaml text or a dict"):
        Robot(42)  # type: ignore[arg-type]
    with pytest.raises(TypeError):
        Robot()  # type: ignore[call-arg]


def test_operators_and_observers_need_no_schema():
    for peer in (Operator(), Observer()):
        assert peer.get_robot_participant() is None
        assert peer.get_views() == []


def test_role_in_a_robot_schema_is_an_unknown_field():
    with pytest.raises(PortalError.Schema, match="unknown field `role`"):
        Robot(YAML.replace("version: 2\n", "version: 2\nrole: robot\n"))
    with pytest.raises(PortalError.Schema, match="unknown field `role`"):
        RobotSchema.parse({**AS_DICT, "role": "robot"})
    assert "role" not in json.loads(ffi.schema_to_json(YAML))


def test_operators_and_observers_describe_themselves_with_meta():
    meta = {"description": "Pi0 policy", "skills": ["pick", "place"]}
    for peer in (Operator(meta=meta), Observer(meta=meta)):
        assert peer.get_schema() == ParticipantSchema(meta=meta, rpcs={})
        assert "meta: " + json.dumps(meta, separators=(",", ":")) in peer.get_raw_schema()
    for peer in (Operator(), Observer(), Operator(meta=None)):
        assert peer.get_schema() == ParticipantSchema(meta={}, rpcs={})
        assert "meta: {}" in peer.get_raw_schema()


def test_meta_must_be_a_json_object():
    with pytest.raises(PortalError.Schema, match="`meta` must be a JSON object"):
        Operator(meta=[1, 2])  # type: ignore[arg-type]


@pytest.mark.parametrize("kwarg", ["schema", "robot_schema"])
def test_operators_and_observers_take_no_schema(kwarg):
    for role in (Operator, Observer):
        with pytest.raises(TypeError):
            role(**{kwarg: YAML})


def test_the_full_example_parses():
    schema = RobotSchema.parse(VECTOR)
    assert schema.meta == {"description": "Golden vector robot"}
    assert list(schema.state) == ["arm.left", "base", "io"]

    arm = schema.state["arm.left"]
    assert (arm.rate, arm.stall_behavior) == (30.0, "drop")
    assert arm.max_age_ms == pytest.approx(2000 / 30, abs=0.01), "two periods by default"
    assert arm.fields["j1"].meta == {"unit": "rad"}
    base = schema.state["base"]
    assert (base.rate, base.max_age_ms, base.stall_behavior) == (10.0, 300.0, "hold")
    assert [f.dtype for f in schema.state["io"].fields.values()] == [
        "bool", "u8", "i8", "u16", "i32", "u32", "i16", "f32",
    ]

    assert schema.action["arm.left"].max_age_ms == 100.0
    assert list(schema.action_fields()) == ["j1_cmd", "j2_cmd"]
    assert list(schema.state_fields())[:4] == ["j1", "j2", "vx", "wz"]

    front = schema.videos["front"]
    assert (front.codec, front.rate, front.width, front.simulcast) == ("h264", 30.0, None, False)
    assert schema.views == {"policy": View("policy", 10.0, ["arm.left", "front"])}
    rpc = schema.rpcs["move_to"]
    assert rpc.params["properties"] == {"x": {"type": "number"}}
    assert (rpc.description, rpc.timeout) == ("Move the end effector to x, in metres.", 10)


def test_an_empty_views_list_means_no_views():
    assert RobotSchema.parse(_with(views=[])).views == {}


def test_video_options_are_read_back():
    video = {
        "name": "front", "codec": "av1", "rate": 15, "width": 640, "height": 480,
        "max_bitrate_kbps": 800, "simulcast": True,
        "max_age_ms": 500, "stall_behavior": "omit", "meta": {"mount": "head"},
    }
    front = RobotSchema.parse(_with(videos=[video])).videos["front"]
    assert (front.codec, front.rate, front.width, front.height) == ("av1", 15.0, 640, 480)
    assert (front.max_bitrate_kbps, front.simulcast) == (800, True)
    assert (front.max_age_ms, front.stall_behavior, front.meta) == (500.0, "omit", {"mount": "head"})


def test_meta_is_kept_wherever_it_is_written():
    schema = RobotSchema.parse(
        {
            "version": 2,
            "meta": {"robot": "so101"},
            "state": [
                {
                    "group": "arm",
                    "meta": {"side": "left"},
                    "fields": [{"name": "j", "dtype": "f32", "meta": {"unit": "rad"}}],
                }
            ],
            "telemetry": [{"name": "battery", "dtype": "f32", "meta": {"unit": "V"}}],
        }
    )
    assert schema.meta == {"robot": "so101"}
    assert schema.state["arm"].meta == {"side": "left"}
    assert schema.state["arm"].fields["j"].meta == {"unit": "rad"}
    assert schema.telemetry["battery"].meta == {"unit": "V"}


INVALID = {
    "unknown dtype": (_with(state=[{"name": "j", "dtype": "f16"}]), "unknown variant `f16`"),
    "screencast": (
        _with(videos=[{"name": "front", "codec": "vp8", "rate": 30, "screencast": True}]),
        "unknown field `screencast`",
    ),
    "view of nothing known": (
        _with(views=[{"name": "v", "rate": 5, "include": ["nope"]}]),
        "'nope' is neither a state group nor a camera",
    ),
}


@pytest.mark.parametrize("case", INVALID, ids=str)
def test_invalid_schemas_are_refused_with_the_reason(case):
    schema, reason = INVALID[case]
    with pytest.raises(PortalError.Schema, match=reason):
        RobotSchema.parse(schema)
    with pytest.raises(PortalError.Schema, match=reason):
        Robot(schema)


def test_other_schema_versions_are_refused():
    with pytest.raises(PortalError.Schema, match="unsupported schema version 3"):
        Robot({**AS_DICT, "version": 3})


def test_a_schema_needs_a_version_and_valid_yaml():
    with pytest.raises(PortalError.Schema, match="version"):
        Robot("state:\n  - { name: j, dtype: f32 }\n")
    with pytest.raises(PortalError.Schema, match="yaml parse error"):
        Robot("version: 2\nstate: [unclosed\n")


def test_the_schema_name_is_a_hash_of_the_text():
    name = ffi.schema_name(YAML)
    assert name.startswith("portal/") and len(name) == len("portal/") + 16
    assert ffi.schema_name(YAML) == name
    assert ffi.schema_name(YAML.replace("# shoulder", "# elbow")) != name


# As stored: Portal writes `rpcs` from the RPCs declared in code.
TOOLS = _with(
    rpcs=[
        {
            "name": "move_to",
            "description": "Move the arm.",
            "params": {"type": "object", "properties": {"x": {"type": "number"}}},
            "timeout": 2,
        },
        {"name": "home"},
    ]
)


def _participant(schema: dict) -> RobotParticipant:
    text = json.dumps(schema)
    info = ffi.RobotInfo(
        identity="robot",
        yaml=text,
        schema_json=ffi.schema_to_json(text),
    )
    return RobotParticipant(info, Operator())


def test_every_declared_rpc_becomes_a_tool_schema():
    robot = _participant(TOOLS)
    assert robot.get_rpc_tool_schemas() == [
        {
            "name": "move_to",
            "description": "Move the arm.",
            "parameters": {"type": "object", "properties": {"x": {"type": "number"}}},
        },
        {"name": "home", "description": "", "parameters": {"type": "object", "properties": {}}},
    ]
    assert list(robot.get_schema().rpcs) == ["move_to", "home"]
    assert robot.get_schema().rpcs["move_to"].timeout == 2
    assert robot.get_schema().rpcs["home"].timeout == 10


def test_rpc_tools_need_livekit_agents(monkeypatch):
    import sys

    monkeypatch.setitem(sys.modules, "livekit.agents", None)
    with pytest.raises(ImportError, match="install `livekit-agents`"):
        _participant(TOOLS).get_rpc_tools()


def test_options_take_enum_members_or_their_names():
    Operator(action_subscription="all", time_sync_source="system")
    Operator(action_subscription=ActionSubscription.ACTIVE)
    Observer(action_subscription="ACTIVE", e2ee_key=b"k" * 32)
    Robot(YAML, time_sync_source="system", e2ee_key=b"k" * 32)


@pytest.mark.parametrize(
    "kwargs",
    [{"action_subscription": True}, {"action_subscription": "some"}, {"time_sync_source": "gps"}],
    ids=str,
)
def test_unknown_option_values_are_refused(kwargs):
    with pytest.raises(ValueError, match="is not one of"):
        Operator(**kwargs)


def test_a_robot_takes_no_action_subscription():
    with pytest.raises(TypeError):
        Robot(YAML, action_subscription="all")  # type: ignore[call-arg]
