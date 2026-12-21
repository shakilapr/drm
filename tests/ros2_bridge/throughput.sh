#!/bin/bash
# ROS 2 boundary throughput probe (Phase 8).
#
# Measures the serialized boundary separately from the local DRM path:
#   ROS publisher -> bridge -> DRM consumer (copy in) and
#   DRM publisher -> bridge -> ROS subscriber (copy out).
# Prints samples/second; no timing threshold is asserted (host-dependent), but
# the sample counts are exact and every run is bounded.
set +u
cd /root/projects/drm || exit 1
source /opt/ros/jazzy/setup.bash >/dev/null 2>&1
export ROS_DOMAIN_ID=49
export LD_LIBRARY_PATH="/root/projects/drm/target/release:${LD_LIBRARY_PATH:-}"
DEP=tests/ros2_bridge/.drm/deploy/deployment.json
LOCKS=/tmp/drm-bridge-throughput-locks
BRIDGE=./bindings/cpp/ros2-bridge/build/drm_bridge_ros2
ID=$(python3 -c "import json;print(json.load(open('$DEP'))['deployment_id'])")
ALIGN=$(python3 -c "import json;d=json.load(open('$DEP'));print(next(iter(d['topics'].values()))['slot_align'])")
H1=335486d6659ba456dfde687646f45dde
H2=f93b232c3f35db0e0f0b1ec8994e613b
seg() { printf '/drm.%s.%016x' "$ID" "$1"; }
reset() { rm -f /dev/shm/drm."$ID".* 2>/dev/null; mkdir -p "$LOCKS"; rm -f "$LOCKS"/* 2>/dev/null; }
now_ns() { date +%s%N; }

COUNT=${1:-1000}
RATE=${2:-200}

echo "== ROS -> DRM: $COUNT samples at ${RATE} Hz =="
reset
"$BRIDGE" "$DEP" "$LOCKS" 'drm:bridge/from_ros=ros:/drm_thr_in@std_msgs/msg/String' \
  --duration 30 > /tmp/thr_bridge_in.log 2>&1 &
BR=$!
sleep 2
/tmp/drm_peer_sub sub "$(seg 0)" bridge/from_ros "$LOCKS" "$H1" "$H2" 0 4100 8 16 "$COUNT" - "$ALIGN" \
  > /tmp/thr_sub.log 2>&1 &
SUB=$!
sleep 1
START=$(now_ns)
timeout 20 ros2 topic pub -r "$RATE" /drm_thr_in std_msgs/msg/String "{data: 'throughput'}" \
  > /tmp/thr_pub.log 2>&1 &
PUB=$!
wait $SUB 2>/dev/null
END=$(now_ns)
kill $PUB 2>/dev/null; wait $PUB 2>/dev/null
wait $BR 2>/dev/null
MS=$(( (END - START) / 1000000 ))
RCV=$(grep -o 'received=[0-9]*' /tmp/thr_sub.log | head -1 | cut -d= -f2)
RCV=${RCV:-0}
if [ "$RCV" -gt 0 ] && [ "$MS" -gt 0 ]; then
  echo "ROS->DRM: received=$RCV in ${MS}ms = $((RCV * 1000 / MS)) msg/s"
else
  echo "ROS->DRM: FAIL ($(cat /tmp/thr_sub.log))"
fi

echo
echo "== DRM -> ROS: 200 samples at 20 Hz (the peer's fixed rate) =="
reset
/tmp/drm_peer_pub pub "$(seg 1)" bridge/to_ros "$LOCKS" "$H1" "$H2" 1 4100 8 16 200 "$ALIGN" \
  > /tmp/thr_pub_drm.log 2>&1 &
PUBD=$!
sleep 1
"$BRIDGE" "$DEP" "$LOCKS" 'ros:/drm_thr_out@std_msgs/msg/String=drm:bridge/to_ros' \
  --duration 20 > /tmp/thr_bridge_out.log 2>&1 &
BR2=$!
sleep 2
START=$(now_ns)
timeout 15 ros2 topic echo /drm_thr_out --field data > /tmp/thr_echo.log 2>&1
END=$(now_ns)
MS=$(( (END - START) / 1000000 ))
GOT=$(wc -l < /tmp/thr_echo.log)
wait $BR2 2>/dev/null
wait $PUBD 2>/dev/null
if [ "$GOT" -gt 0 ] && [ "$MS" -gt 0 ]; then
  echo "DRM->ROS: observed=$GOT lines in ${MS}ms = $((GOT * 1000 / MS)) msg/s"
else
  echo "DRM->ROS: no ROS output (see /tmp/thr_echo.log)"
fi
