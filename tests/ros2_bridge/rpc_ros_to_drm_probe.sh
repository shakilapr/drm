#!/bin/bash
# ROS -> DRM service bridge probe: ROS service client -> bridge (rcl service +
# drm_rpc_client) -> DRM RPC service server (drm_rpc_server in C).
set +u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
source /opt/ros/jazzy/setup.bash >/dev/null 2>&1
export ROS_DOMAIN_ID=52
export LD_LIBRARY_PATH="$ROOT/target/release:${LD_LIBRARY_PATH:-}"

BASE_DEP=tests/ros2_bridge/.drm/deploy/deployment.json
DEP=/tmp/drm-rpc-srv-deploy.json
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
LOCKS=/tmp/drm-rpc-srv-locks
rm -rf "$LOCKS"; mkdir -p "$LOCKS"
rm -f /dev/shm/drm."$ID".*

cc -O2 -I bindings/c/include tests/ros2_bridge/drm_rpc_server.c \
  -L target/release -ldrm_ffi -Wl,-rpath,"$ROOT/target/release" -o /tmp/drm_rpc_server \
  || exit 1

./bindings/cpp/ros2-bridge/build/drm_bridge_ros2 "$DEP" "$LOCKS" \
  'srv:ros:/drm_srv_target@std_srvs/srv/SetBool=drm:bridge/req,bridge/cancel,bridge/event;client=7' \
  --duration 10 > /tmp/drm_rpc_srv_bridge.log 2>&1 &
BR=$!
sleep 1
/tmp/drm_rpc_server "$LOCKS" "$ID" "$SCHEMA" "$LAYOUT" "$CAP" "$DEPTH" "$POOL" "$ALIGN" 7 8000 \
  > /tmp/drm_rpc_server.log 2>&1 &
SRV=$!
sleep 1

cat > /tmp/drm_ros_srv_client.py <<'EOF'
import sys
import rclpy
from rclpy.node import Node
from std_srvs.srv import SetBool

rclpy.init()
node = Node('drm_ros_srv_client')
client = node.create_client(SetBool, '/drm_srv_target')
if not client.wait_for_service(timeout_sec=5.0):
    print("NO_SERVICE", flush=True)
    sys.exit(1)
req = SetBool.Request()
req.data = True
fut = client.call_async(req)
rclpy.spin_until_future_complete(node, fut, timeout_sec=5.0)
resp = fut.result()
if resp is None:
    print("NO_RESPONSE", flush=True)
    sys.exit(1)
if not resp.success or resp.message != 'drm says true':
    print(f"BAD_RESPONSE success={resp.success} message={resp.message!r}", flush=True)
    sys.exit(1)
print("ROS_TO_DRM_SERVICE_PASS", flush=True)
EOF
OUT=$(/usr/bin/python3 /tmp/drm_ros_srv_client.py 2>/tmp/ros_srv_client.err)
RC=$?
echo "$OUT"
if [ -s /tmp/ros_srv_client.err ]; then head -10 /tmp/ros_srv_client.err; fi
if [ -s /tmp/drm_rpc_server.log ]; then echo "--- drm server"; cat /tmp/drm_rpc_server.log; fi
wait $SRV 2>/dev/null
wait $BR 2>/dev/null
echo "--- bridge"; cat /tmp/drm_rpc_srv_bridge.log
if [ "$RC" -eq 0 ] && echo "$OUT" | grep -q ROS_TO_DRM_SERVICE_PASS; then
  exit 0
else
  echo ROS_TO_DRM_SERVICE_FAIL
  exit 1
fi
