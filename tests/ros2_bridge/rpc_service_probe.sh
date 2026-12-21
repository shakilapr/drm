#!/bin/bash
# Service bridge probe: DRM RPC client -> bridge (drm_rpc_server) -> ROS service
# server (rclcpp::GenericClient) -> back to DRM client.
set +u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
source /opt/ros/jazzy/setup.bash >/dev/null 2>&1
export ROS_DOMAIN_ID=51
export LD_LIBRARY_PATH="$ROOT/target/release:${LD_LIBRARY_PATH:-}"

BASE_DEP=tests/ros2_bridge/.drm/deploy/deployment.json
DEP=/tmp/drm-rpc-deploy.json
python3 - "$BASE_DEP" "$DEP" <<'EOF'
import json, sys
base, out = sys.argv[1], sys.argv[2]
d = json.load(open(base))
sample = next(iter(d['topics'].values()))
for i, name in enumerate(['bridge/req', 'bridge/cancel', 'bridge/event']):
    e = dict(sample)
    e['slot'] = 10 + i
    d['topics'][name] = e
json.dump(d, open(out, 'w'))
EOF
ID=$(python3 -c "import json;print(json.load(open('$DEP'))['deployment_id'])")
SCHEMA=335486d6659ba456dfde687646f45dde
LAYOUT=f93b232c3f35db0e0f0b1ec8994e613b
ALIGN=$(python3 -c "import json;print(json.load(open('$DEP'))['topics']['bridge/req']['slot_align'])")
CAP=$(python3 -c "import json;print(json.load(open('$DEP'))['topics']['bridge/req']['payload_capacity'])")
DEPTH=$(python3 -c "import json;print(json.load(open('$DEP'))['topics']['bridge/req']['history_depth'])")
POOL=$(python3 -c "import json;print(json.load(open('$DEP'))['topics']['bridge/req']['pool_size'])")
LOCKS=/tmp/drm-rpc-locks
rm -rf "$LOCKS"; mkdir -p "$LOCKS"
rm -f /dev/shm/drm."$ID".*

cat > /tmp/drm_srv_test.py <<'EOF'
import rclpy
from rclpy.node import Node
from std_srvs.srv import SetBool

class S(Node):
    def __init__(self):
        super().__init__('drm_srv_test')
        self.create_service(SetBool, '/drm_srv_test', self.cb)

    def cb(self, req, resp):
        resp.success = bool(req.data)
        resp.message = f"hello {str(bool(req.data)).lower()}"
        return resp

rclpy.init()
node = S()
print("SERVER_READY", flush=True)
rclpy.spin(node)
EOF

/usr/bin/python3 /tmp/drm_srv_test.py > /tmp/drm_srv_test.log 2>&1 &
SRV=$!
sleep 2

./bindings/cpp/ros2-bridge/build/drm_bridge_ros2 "$DEP" "$LOCKS" \
  'rpc:ros:/drm_srv_test@std_srvs/srv/SetBool=drm:bridge/req,bridge/cancel,bridge/event' \
  --duration 8 > /tmp/drm_rpc_bridge.log 2>&1 &
BR=$!
sleep 2

cc -O2 -I bindings/c/include tests/ros2_bridge/drm_rpc_client.c \
  -L target/release -ldrm_ffi -Wl,-rpath,"$ROOT/target/release" -o /tmp/drm_rpc_client \
  || exit 1

# CDR SetBool request {data: true}: encapsulation header + bool 1.
OUT=$(/tmp/drm_rpc_client "$LOCKS" "$ID" "$SCHEMA" "$LAYOUT" "$CAP" "$DEPTH" "$POOL" "$ALIGN" 0 0001000001 2>/tmp/rpc_client.err)
RC=$?
echo "client rc=$RC out=$OUT"
if [ -s /tmp/rpc_client.err ]; then cat /tmp/rpc_client.err; fi
wait $BR 2>/dev/null
kill $SRV 2>/dev/null; wait $SRV 2>/dev/null
echo "--- bridge"; cat /tmp/drm_rpc_bridge.log
echo "--- server"; head -5 /tmp/drm_srv_test.log
if [ "$RC" -eq 0 ] && echo "$OUT" | grep -q '^RESP:'; then
  HEX=${OUT#RESP:}
  /usr/bin/python3 - "$HEX" <<'EOF'
import struct, sys
b = bytes.fromhex(sys.argv[1])
assert b[:4] == b'\x00\x01\x00\x00', b.hex()
assert b[4] == 1, b.hex()
n = struct.unpack_from('<I', b, 8)[0]
msg = b[12:12+n-1].decode()
assert msg == 'hello true', (msg, b.hex())
print("RPC_SERVICE_PASS:", b.hex())
EOF
  exit $?
else
  echo "RPC_SERVICE_FAIL"
  exit 1
fi
