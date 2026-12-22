#!/bin/bash
# ROS 2 action over RMW_IMPLEMENTATION=rmw_drm_cpp: Fibonacci goal/result/feedback
# and cancel through rcl action services/topics carried by DRM attached topics.
set +u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT" || exit 1
source /opt/ros/jazzy/setup.bash >/dev/null 2>&1
(cd bindings/cpp/ros2-rmw && mkdir -p build && cd build && cmake .. > /tmp/rmw_cmake.log 2>&1 && make -j4 > /tmp/rmw_make.log 2>&1) || {
  echo "RMW_BUILD_FAIL"; tail -20 /tmp/rmw_make.log; exit 1;
}
DEP=/tmp/rmw-act-deploy.json
python3 - tests/ros2_bridge/.drm/deploy/deployment.json "$DEP" <<'EOF'
import json, sys
d = json.load(open(sys.argv[1]))
sample = next(iter(d['topics'].values()))
d['topics'] = {}
slots = 40
for svc in ['send_goal', 'get_result', 'cancel_goal']:
    for suffix in ['request', 'response']:
        e = dict(sample); e['slot'] = slots; slots += 1
        d['topics'][f'ros/svc/drm_fib/_action/{svc}/{suffix}'] = e
for topic in ['feedback', 'status']:
    e = dict(sample); e['slot'] = slots; slots += 1
    d['topics'][f'ros/drm_fib/_action/{topic}'] = e
json.dump(d, open(sys.argv[2], 'w'))
EOF
ID=$(python3 -c "import json;print(json.load(open('$DEP'))['deployment_id'])")
export DRM_RMW_DEPLOYMENT="$DEP" DRM_RMW_LOCK_DIR=/tmp/rmw-locks
mkdir -p "$DRM_RMW_LOCK_DIR"
export LD_LIBRARY_PATH="$ROOT/bindings/cpp/ros2-rmw/build:$ROOT/target/release:${LD_LIBRARY_PATH:-}"
export RMW_IMPLEMENTATION=rmw_drm_cpp

cat > /tmp/rmw_action_server.py <<'PY'
import rclpy
from rclpy.action import ActionServer
from rclpy.node import Node
from example_interfaces.action import Fibonacci

class S(Node):
    def __init__(self):
        super().__init__('drm_fib_server')
        self.server = ActionServer(self, Fibonacci, '/drm_fib', self.execute)
    def execute(self, goal_handle):
        fb = Fibonacci.Feedback(); fb.sequence = [7]; goal_handle.publish_feedback(fb)
        goal_handle.succeed()
        r = Fibonacci.Result(); r.sequence = [42]
        return r

rclpy.init(); node = S(); print('ACTION_SERVER_READY', flush=True); rclpy.spin(node)
PY
cat > /tmp/rmw_action_client.py <<'PY'
import sys, rclpy
from rclpy.action import ActionClient
from rclpy.node import Node
from example_interfaces.action import Fibonacci

class C(Node):
    def __init__(self):
        super().__init__('drm_fib_client')
        self.ac = ActionClient(self, Fibonacci, '/drm_fib'); self.fb = []

def main():
    rclpy.init(); node = C()
    if not node.ac.wait_for_server(timeout_sec=5.0):
        print('NO_SERVER'); return 1
    g = Fibonacci.Goal(); g.order = 5
    fut = node.ac.send_goal_async(g, feedback_callback=lambda m: node.fb.append(list(m.feedback.sequence)))
    rclpy.spin_until_future_complete(node, fut, timeout_sec=5.0)
    if not fut.done() or not fut.result().accepted:
        print('NOT_ACCEPTED'); return 1
    rfut = fut.result().get_result_async()
    rclpy.spin_until_future_complete(node, rfut, timeout_sec=5.0)
    if not rfut.done():
        print('NO_RESULT'); return 1
    res = list(rfut.result().result.sequence)
    print('RESULT', res, 'FB', node.fb, flush=True)
    return 0 if res == [42] and [7] in node.fb else 1

sys.exit(main())
PY
cat > /tmp/rmw_cancel_server.py <<'PY'
import time, rclpy
from rclpy.action import ActionServer, CancelResponse
from rclpy.callback_groups import ReentrantCallbackGroup
from rclpy.executors import MultiThreadedExecutor
from rclpy.node import Node
from example_interfaces.action import Fibonacci

class S(Node):
    def __init__(self):
        super().__init__('drm_fib_cancel_server')
        self.server = ActionServer(self, Fibonacci, '/drm_fib', self.execute,
                                   cancel_callback=self.on_cancel,
                                   callback_group=ReentrantCallbackGroup())
    def on_cancel(self, goal_handle):
        print('CANCELED', flush=True)
        return CancelResponse.ACCEPT
    def execute(self, goal_handle):
        time.sleep(0.8)
        if goal_handle.is_cancel_requested:
            goal_handle.canceled()
        else:
            goal_handle.succeed()
        r = Fibonacci.Result(); r.sequence = [42]
        return r

rclpy.init(); node = S(); print('ACTION_SERVER_READY', flush=True)
ex = MultiThreadedExecutor(); ex.add_node(node); ex.spin()
PY
cat > /tmp/rmw_cancel_client.py <<'PY'
import sys, rclpy
from rclpy.action import ActionClient
from rclpy.node import Node
from example_interfaces.action import Fibonacci

class C(Node):
    def __init__(self):
        super().__init__('drm_fib_cancel_client')
        self.ac = ActionClient(self, Fibonacci, '/drm_fib')

def main():
    rclpy.init(); node = C()
    if not node.ac.wait_for_server(timeout_sec=5.0):
        print('NO_SERVER'); return 1
    g = Fibonacci.Goal(); g.order = 5
    fut = node.ac.send_goal_async(g)
    rclpy.spin_until_future_complete(node, fut, timeout_sec=5.0)
    if not fut.done() or not fut.result().accepted:
        print('NOT_ACCEPTED'); return 1
    gh = fut.result()
    cfut = gh.cancel_goal_async()
    rclpy.spin_until_future_complete(node, cfut, timeout_sec=5.0)
    if not cfut.done():
        print('NO_CANCEL_RESPONSE'); return 1
    rfut = gh.get_result_async()
    rclpy.spin_until_future_complete(node, rfut, timeout_sec=5.0)
    if not rfut.done():
        print('NO_RESULT'); return 1
    status = rfut.result().status
    print('STATUS', status, flush=True)
    return 0 if status == 5 else 1

sys.exit(main())
PY

OK=1
rm -f /dev/shm/drm."$ID".*
/usr/bin/python3 /tmp/rmw_action_server.py > /tmp/rmw_action_server.log 2>&1 & SRV=$!
sleep 2
timeout 8 /usr/bin/python3 /tmp/rmw_action_client.py > /tmp/rmw_action_client.log 2>&1 || OK=0
grep -q 'RESULT \[42\] FB \[\[7\]\]' /tmp/rmw_action_client.log || OK=0
kill $SRV 2>/dev/null; wait $SRV 2>/dev/null

rm -f /dev/shm/drm."$ID".*
/usr/bin/python3 /tmp/rmw_cancel_server.py > /tmp/rmw_cancel_server.log 2>&1 & SRV=$!
sleep 2
timeout 8 /usr/bin/python3 /tmp/rmw_cancel_client.py > /tmp/rmw_cancel_client.log 2>&1 || OK=0
grep -q 'STATUS 5' /tmp/rmw_cancel_client.log || OK=0
grep -q 'CANCELED' /tmp/rmw_cancel_server.log || OK=0
kill $SRV 2>/dev/null; wait $SRV 2>/dev/null

if [ "$OK" -eq 1 ]; then
  echo "RMW_ACTION_PASS"
  exit 0
else
  echo "RMW_ACTION_FAIL"
  tail -10 /tmp/rmw_action_client.log /tmp/rmw_cancel_client.log /tmp/rmw_cancel_server.log
  exit 1
fi
