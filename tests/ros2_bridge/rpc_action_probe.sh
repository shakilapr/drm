#!/bin/bash
# DRM action client -> bridge (DRM RPC action server + rclcpp_action generic
# client) -> real ROS 2 Fibonacci action server.
set +u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
source /opt/ros/jazzy/setup.bash >/dev/null 2>&1
export ROS_DOMAIN_ID=53
export LD_LIBRARY_PATH="$ROOT/target/release:${LD_LIBRARY_PATH:-}"

BASE_DEP=tests/ros2_bridge/.drm/deploy/deployment.json
DEP=/tmp/drm-act-deploy.json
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
LOCKS=/tmp/drm-act-locks
rm -rf "$LOCKS"; mkdir -p "$LOCKS"
rm -f /dev/shm/drm."$ID".*

cat > /tmp/drm_ros_action_server.py <<'EOF'
import rclpy
from rclpy.action import ActionServer
from rclpy.node import Node
from example_interfaces.action import Fibonacci

class S(Node):
    def __init__(self):
        super().__init__('drm_fib_server')
        self.server = ActionServer(self, Fibonacci, '/drm_fib', self.execute)

    def execute(self, goal_handle):
        fb = Fibonacci.Feedback()
        fb.sequence = [7]
        goal_handle.publish_feedback(fb)
        goal_handle.succeed()
        result = Fibonacci.Result()
        result.sequence = [42]
        return result

rclpy.init()
node = S()
print("ACTION_SERVER_READY", flush=True)
rclpy.spin(node)
EOF

/usr/bin/python3 /tmp/drm_ros_action_server.py > /tmp/drm_ros_action_server.log 2>&1 &
SRV=$!
sleep 2

./bindings/cpp/ros2-bridge/build/drm_bridge_ros2 "$DEP" "$LOCKS" \
  'act:ros:/drm_fib@example_interfaces/action/Fibonacci=drm:bridge/req,bridge/cancel,bridge/event;client=0' \
  --duration 10 > /tmp/drm_act_bridge.log 2>&1 &
BR=$!
sleep 1

cc -O2 -I bindings/c/include tests/ros2_bridge/drm_rpc_client.c \
  -L target/release -ldrm_ffi -Wl,-rpath,"$ROOT/target/release" -o /tmp/drm_rpc_client \
  || exit 1

# Fibonacci Goal {order: 5}: CDR header + int32 5.
OUT=$(/tmp/drm_rpc_client "$LOCKS" "$ID" "$SCHEMA" "$LAYOUT" "$CAP" "$DEPTH" "$POOL" "$ALIGN" 0 0001000005000000 progress 2>/tmp/act_client.err)
RC=$?
echo "client rc=$RC out=$OUT"
if [ -s /tmp/act_client.err ]; then cat /tmp/act_client.err; fi
wait $BR 2>/dev/null
kill $SRV 2>/dev/null; wait $SRV 2>/dev/null
echo "--- bridge"; cat /tmp/drm_act_bridge.log
echo "--- action server"; head -5 /tmp/drm_ros_action_server.log
if [ "$RC" -eq 0 ] && printf '%s\n' "$OUT" | grep -q '^PROGRESS:000100000100000007000000$' && printf '%s\n' "$OUT" | grep -q '^RESP:00010000010000002a000000$'; then
  echo "RPC_ACTION_PASS"
  exit 0
else
  echo "RPC_ACTION_FAIL"
  exit 1
fi
