#!/bin/bash
# Real ROS 2 nodes using RMW_IMPLEMENTATION=rmw_drm_cpp over declared DRM topics.
set +u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
source /opt/ros/jazzy/setup.bash >/dev/null 2>&1

(cd bindings/cpp/ros2-rmw && mkdir -p build && cd build && cmake .. > /tmp/rmw_cmake.log 2>&1 && make -j4 > /tmp/rmw_make.log 2>&1) || {
  echo "RMW_BUILD_FAIL"; tail -20 /tmp/rmw_make.log; exit 1;
}
if [ ! -f target/release/libdrm_ffi.so ]; then
  cargo build --release -p drm-ffi > /tmp/rmw_ffi.log 2>&1 || { echo "FFI_BUILD_FAIL"; exit 1; }
fi

DEP=/tmp/rmw-deploy.json
python3 - tests/ros2_bridge/.drm/deploy/deployment.json "$DEP" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1]))
sample = next(iter(d['topics'].values()))
e = dict(sample); e['slot'] = 20
d['topics'] = {'ros/chatter': e}
json.dump(d, open(sys.argv[2], 'w'))
EOF
ID=$(python3 -c "import json;print(json.load(open('$DEP'))['deployment_id'])")
export DRM_RMW_DEPLOYMENT="$DEP"
export DRM_RMW_LOCK_DIR=/tmp/rmw-locks
mkdir -p "$DRM_RMW_LOCK_DIR"
export LD_LIBRARY_PATH="$ROOT/bindings/cpp/ros2-rmw/build:$ROOT/target/release:${LD_LIBRARY_PATH:-}"
export RMW_IMPLEMENTATION=rmw_drm_cpp
rm -f /dev/shm/drm."$ID".*

# 1. Unmodified talker/listener, listener first, over the declared topic.
(timeout 5 ros2 run demo_nodes_cpp listener > /tmp/rmw_listener.log 2>&1 &)
sleep 1
(timeout 4 ros2 run demo_nodes_cpp talker > /tmp/rmw_talker.log 2>&1 &)
sleep 5.5
OK=1
grep -q "I heard: \[Hello World: 1\]" /tmp/rmw_listener.log || OK=0
grep -q "I heard: \[Hello World: 2\]" /tmp/rmw_listener.log || OK=0
timeout 3 ros2 topic list --no-daemon 2>/dev/null | grep -q '^/chatter' || OK=0
echo "talker: $(tail -1 /tmp/rmw_talker.log)"
echo "listener: $(grep -c 'I heard' /tmp/rmw_listener.log) message(s)"
grep -q "undeclared publisher topic: /undeclared" <(timeout 3 ros2 run demo_nodes_cpp talker --ros-args -r chatter:=/undeclared 2>&1) || OK=0
rm -f /dev/shm/drm."$ID".*
(timeout 4 ros2 run demo_nodes_cpp talker > /tmp/rmw_t1.log 2>&1 &)
sleep 1
DUP=$(timeout 3 ros2 run demo_nodes_cpp talker 2>&1 || true)
printf '%s\n' "$DUP" | grep -Eq "publisher attach failed for /chatter|single-writer violation on /chatter" || OK=0
if [ "$OK" -eq 1 ]; then
  echo "RMW_DRM_PASS"
  exit 0
else
  echo "RMW_DRM_FAIL"
  tail -10 /tmp/rmw_listener.log
  echo "$DUP" | tail -5
  exit 1
fi
