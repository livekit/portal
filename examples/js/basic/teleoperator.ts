// The browser teleoperator for examples/python/basic: takes control of the
// robot, shows its camera and state, and sends actions back.
// Open with ?url=<livekit url>&token=<token> (see README.md).
import { Operator } from '@livekit/portal';

const params = new URLSearchParams(location.search);
const status = document.getElementById('status')!;

// No yaml here: the robot's schema comes from the room.
const op = new Operator();

// Your teleop device or policy goes here. This one mirrors the arm back.
op.onObservation((obs) => {
  const arm = obs.groups.arm!.values;
  op.sendAction(arm, { group: 'arm', inReplyToTsUs: obs.timestampUs });
  const cam = obs.frames.cam1!;
  status.textContent = `${cam.width}x${cam.height} frame, arm ${JSON.stringify(arm)}\n${JSON.stringify(op.getMetrics()?.policy)}`;
}, 'teleop');

await op.connect(params.get('url')!, params.get('token')!);
const robot = await op.findRobotParticipant();
op.videoTrack('cam1')?.attach(document.getElementById('cam1') as HTMLVideoElement);

// The robot ignores everyone until someone takes control.
await op.setActiveOperator(op.identity!);
await robot.call('say', { text: 'hello from the browser' });
