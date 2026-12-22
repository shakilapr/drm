#!/bin/bash
# ROS 2 service over RMW_IMPLEMENTATION=rmw_drm_cpp: demo add_two_ints server/client.
set +u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
source /opt/ros/jazzy/setup.bash >/dev/null 2>&1
(cd bindings/cpp/ros2-rmw && mkdir -p build && cd build && cmake .. > /tmp/rmw_cmake.log 2>&1 && make -j4 > /tmp/rmw_make.log 2>&1) || {
  echo "RMW_BUILD_FAIL"; tail -20 /tmp/rmw_make.log; exit 1;
}
DEP=/tmp/rmw-svc-deploy.json
python3 - tests/ros2_bridge/.drm/deploy/deployment.json "$DEP" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1]))
sample = next(iter(d['topics'].values()))
d['topics'] = {}
for i, suffix in enumerate(['request', 'response']):
    e = dict(sample); e['slot'] = 30 + i
    d['topics']['ros/svc/add_two_ints/' + suffix] = e
json.dump(d, open(sys.argv[2], 'w'))
EOF
ID=$(python3 -c "import json;print(json.load(open('$DEP'))['deployment_id'])")
export DRM_RMW_DEPLOYMENT="$DEP" DRM_RMW_LOCK_DIR=/tmp/rmw-locks
mkdir -p "$DRM_RMW_LOCK_DIR"
export LD_LIBRARY_PATH="$ROOT/bindings/cpp/ros2-rmw/build:$ROOT/target/release:${LD_LIBRARY_PATH:-}"
export RMW_IMPLEMENTATION=rmw_drm_cpp
rm -f /dev/shm/drm."$ID".*
(timeout 5 ros2 run demo_nodes_cpp add_two_ints_server > /tmp/rmw_svc_server.log 2>&1 &)
sleep 1
timeout 4 ros2 run demo_nodes_cpp add_two_ints_client > /tmp/rmw_svc_client.log 2>&1
RC=$?
sleep 0.5
OK=1
[ "$RC" -eq 0 ] || OK=0
grep -q "Result of add_two_ints: 5" /tmp/rmw_svc_client.log || OK=0
timeout 3 ros2 service list --no-daemon -t 2>/dev/null | grep -q '^/add_two_ints' || OK=0
if [ "$OK" -eq 1 ]; then
  echo "RMW_SERVICE_PASS"
  exit 0
else
  echo "RMW_SERVICE_FAIL rc=$RC"
  tail -10 /tmp/rmw_svc_client.log; tail -10 /tmp/rmw_svc_server.log
  exit 1
fi
