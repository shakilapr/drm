#!/bin/bash
# Real tf2 package over RMW_IMPLEMENTATION=rmw_drm_cpp: static transform publisher
# -> /tf_static DRM topic -> tf2_echo lookup.
set +u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
source /opt/ros/jazzy/setup.bash >/dev/null 2>&1
(cd bindings/cpp/ros2-rmw && mkdir -p build && cd build && cmake .. > /tmp/rmw_cmake.log 2>&1 && make -j4 > /tmp/rmw_make.log 2>&1) || {
  echo "RMW_BUILD_FAIL"; tail -20 /tmp/rmw_make.log; exit 1;
}
DEP=/tmp/rmw-tf-deploy.json
python3 - tests/ros2_bridge/.drm/deploy/deployment.json "$DEP" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1]))
sample = next(iter(d['topics'].values()))
d['topics'] = {}
for i, name in enumerate(['tf', 'tf_static']):
    e = dict(sample); e['slot'] = 60 + i; e['ros_type'] = 'tf2_msgs/msg/TFMessage'
    e['payload_capacity'] = 4100; e['history_depth'] = 8
    d['topics']['ros/' + name] = e
json.dump(d, open(sys.argv[2], 'w'))
EOF
ID=$(python3 -c "import json;print(json.load(open('$DEP'))['deployment_id'])")
export DRM_RMW_DEPLOYMENT="$DEP" DRM_RMW_LOCK_DIR=/tmp/rmw-locks
mkdir -p "$DRM_RMW_LOCK_DIR"
export LD_LIBRARY_PATH="$ROOT/bindings/cpp/ros2-rmw/build:$ROOT/target/release:${LD_LIBRARY_PATH:-}"
export RMW_IMPLEMENTATION=rmw_drm_cpp
rm -f /dev/shm/drm."$ID".*
timeout 7 ros2 run tf2_ros static_transform_publisher 0 0 0 0 0 0 world child \
  > /tmp/rmw_tf_pub.log 2>&1 &
PUB=$!
sleep 1
timeout 3 ros2 run tf2_ros tf2_echo world child > /tmp/rmw_tf_echo.log 2>&1
kill $PUB 2>/dev/null; wait $PUB 2>/dev/null
if grep -q 'Translation: \[0.000, 0.000, 0.000\]' /tmp/rmw_tf_echo.log &&
   grep -q 'Rotation: in Quaternion (xyzw) \[0.000, 0.000, 0.000, 1.000\]' /tmp/rmw_tf_echo.log; then
  echo "RMW_TF_PASS"
  exit 0
else
  echo "RMW_TF_FAIL"
  tail -15 /tmp/rmw_tf_echo.log
  tail -10 /tmp/rmw_tf_pub.log
  exit 1
fi
