#!/bin/bash
# ROS 2 action client -> bridge (rcl_action_server + DRM RPC client) -> DRM RPC
# action server. Real Jazzy Fibonacci client, DRM goal/result server.
set +u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
source /opt/ros/jazzy/setup.bash >/dev/null 2>&1
export ROS_DOMAIN_ID=54
export LD_LIBRARY_PATH="$ROOT/target/release:${LD_LIBRARY_PATH:-}"

BASE_DEP=tests/ros2_bridge/.drm/deploy/deployment.json
DEP=/tmp/drm-ract-deploy.json
python3 - "$BASE_DEP" "$DEP" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1]))
sample = next(iter(d['topics'].values()))
for i, name in enumerate(['bridge/req', 'bridge/cancel', 'bridge/event']):
    e = dict(sample); e['slot'] = 10 + i; d['topics'][name] = e
json.dump(d, open(sys.argv[2], 'w'))
EOF
ID=$(python3 -c "import json;print(json.load(open('$DEP'))['deployment_id'])")
SCHEMA=335486d6659ba456dfde687646f45dde
LAYOUT=f93b232c3f35db0e0f0b1ec8994e613b
ALIGN=$(python3 -c "import json;print(json.load(open('$DEP'))['topics']['bridge/req']['slot_align'])")
CAP=$(python3 -c "import json;print(json.load(open('$DEP'))['topics']['bridge/req']['payload_capacity'])")
DEPTH=$(python3 -c "import json;print(json.load(open('$DEP'))['topics']['bridge/req']['history_depth'])")
POOL=$(python3 -c "import json;print(json.load(open('$DEP'))['topics']['bridge/req']['pool_size'])")
LOCKS=/tmp/drm-ract-locks
rm -rf "$LOCKS"; mkdir -p "$LOCKS"
rm -f /dev/shm/drm."$ID".*

cc -O2 -I bindings/c/include tests/ros2_bridge/drm_rpc_server.c \
  -L target/release -ldrm_ffi -Wl,-rpath,"$ROOT/target/release" -o /tmp/drm_rpc_server \
  || exit 1

/tmp/drm_rpc_server "$LOCKS" "$ID" "$SCHEMA" "$LAYOUT" "$CAP" "$DEPTH" "$POOL" "$ALIGN" 0 8000 action \
  > /tmp/drm_ract_server.log 2>&1 &
SRV=$!
sleep 1
./bindings/cpp/ros2-bridge/build/drm_bridge_ros2 "$DEP" "$LOCKS" \
  'ract:ros:/drm_fib@example_interfaces/action/Fibonacci=drm:bridge/req,bridge/cancel,bridge/event;client=0' \
  --duration 8 > /tmp/drm_ract_bridge.log 2>&1 &
BR=$!
sleep 2

cat > /tmp/drm_ros_action_client.py <<'EOF'
import sys
import rclpy
from rclpy.action import ActionClient
from rclpy.node import Node
from example_interfaces.action import Fibonacci

class C(Node):
    def __init__(self):
        super().__init__('drm_fib_client')
        self.ac = ActionClient(self, Fibonacci, '/drm_fib')
        self.feedback = []

def main():
    rclpy.init()
    node = C()
    if not node.ac.wait_for_server(timeout_sec=5.0):
        print("NO_SERVER", flush=True)
        return 1
    goal = Fibonacci.Goal()
    goal.order = 5
    def feedback_cb(msg):
        node.feedback.append(list(msg.feedback.sequence))

    fut = node.ac.send_goal_async(goal, feedback_callback=feedback_cb)
    rclpy.spin_until_future_complete(node, fut, timeout_sec=5.0)
    if not fut.done() or not fut.result().accepted:
        print("NOT_ACCEPTED", flush=True)
        return 1
    gh = fut.result()
    rfut = gh.get_result_async()
    rclpy.spin_until_future_complete(node, rfut, timeout_sec=5.0)
    if not rfut.done():
        print("NO_RESULT", flush=True)
        return 1
    seq = list(rfut.result().result.sequence)
    print("RESULT", seq, "FEEDBACK", node.feedback, flush=True)
    return 0 if seq == [42] and [7] in node.feedback else 1

sys.exit(main())
EOF
/usr/bin/python3 /tmp/drm_ros_action_client.py > /tmp/drm_ros_action_client.log 2>&1
RC=$?
echo "client rc=$RC"; cat /tmp/drm_ros_action_client.log
kill $BR $SRV 2>/dev/null; wait $BR 2>/dev/null; wait $SRV 2>/dev/null
echo "--- bridge"; cat /tmp/drm_ract_bridge.log
echo "--- drm server"; cat /tmp/drm_ract_server.log
if [ "$RC" -eq 0 ]; then
  echo "ROS_RPC_ACTION_PASS"
  exit 0
else
  echo "ROS_RPC_ACTION_FAIL"
  exit 1
fi
