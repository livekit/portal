"""The observer: records the session to a Rerun archive and marks each take
with keypoints. It sees everything and never drives."""
import asyncio

from livekit.portal import Observer
from livekit.portal.recording import RrdSink
from _common import Settings


async def main() -> None:
    settings = Settings.from_env()
    observer = Observer(action_subscription="active")

    observer.on_keypoint(lambda kp: print(f"[observer] {kp.type} {kp.payload}"))

    await observer.connect(settings.url, settings.token("observer"))
    await observer.find_robot_participant()

    sink = RrdSink(settings.recording_dir)
    observer.record_to(sink)

    for take in range(int(settings.duration // settings.take_seconds)):
        await observer.send_keypoint("recording", {"task_description": f"take {take}"})
        await asyncio.sleep(settings.take_seconds)
        await observer.send_keypoint("idle")

    await observer.disconnect()
    print(f"[observer] open it with: rerun {sink.path}")


if __name__ == "__main__":
    asyncio.run(main())
