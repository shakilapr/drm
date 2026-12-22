// Minimal declared-only ROS 2 RMW backend over DRM attached topics.
// Contract: docs/algorithms/bindings/ros2-rmw.md, ADR 0011.
// REQ: REQ-BIND-029, REQ-BIND-030, REQ-BIND-031.
#include <rmw/rmw.h>
#include <rmw/dynamic_message_type_support.h>
#include <rmw/event.h>
#include <rmw/qos_profiles.h>
#include <rmw/features.h>
#include <rmw/get_node_info_and_types.h>
#include <rmw/get_service_names_and_types.h>
#include <rmw/get_topic_endpoint_info.h>
#include <rmw/get_topic_names_and_types.h>
#include <rmw/get_network_flow_endpoints.h>
#include <rcutils/strdup.h>
#include <rmw/init.h>
#include <rmw/init_options.h>
#include <rmw/names_and_types.h>
#include <rmw/serialized_message.h>
#include <rmw/types.h>
#include <rmw/validate_full_topic_name.h>

#include <drm/drm.h>

#include <fastcdr/Cdr.h>
#include <fastcdr/FastBuffer.h>
#include <nlohmann/json.hpp>
#include <rosidl_runtime_c/message_type_support_struct.h>
#include <rosidl_typesupport_fastrtps_cpp/message_type_support.h>

#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <map>
#include <memory>
#include <mutex>
#include <string>
#include <thread>
#include <vector>

namespace {

constexpr const char * kImpl = "rmw_drm_cpp";
constexpr uint32_t kRmwDrmMagic = 0xD4D40001U;

struct TopicCfg {
  std::string drm_name;
  uint8_t schema[16] = {};
  uint8_t layout[16] = {};
  uint32_t slot = 0;
  uint64_t sample_max = 0;
  uint64_t depth = 0;
  uint64_t pool = 0;
  uint64_t slot_align = 8;
  uint8_t overflow = 0;
  std::string segment;
};

struct Entity {
  std::string name;
  std::string type;
  std::string node_name;
  std::string ns;
  int kind = 0;  // 0 publisher, 1 subscription, 2 service, 3 client
};

struct DrmNodeData;
struct DrmContextImpl {
  std::string deployment_id;
  std::string lock_dir;
  std::map<std::string, TopicCfg> topics;
  std::vector<std::pair<std::string, std::string>> declared_topics;
  std::vector<std::pair<std::string, std::string>> declared_services;
  std::mutex mu;
  std::vector<Entity> entities;
  std::vector<DrmNodeData *> nodes;
  std::atomic<bool> shutdown{false};
};

struct GuardData {
  std::atomic<bool> triggered{false};
};

struct DrmNodeData {
  DrmContextImpl *ctx = nullptr;
  std::string name;
  std::string ns;
  rmw_guard_condition_t *graph_gc = nullptr;
};

struct DrmPublisher {
  DrmContextImpl *ctx = nullptr;
  TopicCfg cfg;
  drm_attached *attached = nullptr;
  rmw_qos_profile_t qos{};
  std::mutex mu;
  uint64_t gid = 0;
  std::string ros_topic;
  std::string type;
  std::string node_name;
  std::string node_ns;
  const rosidl_message_type_support_t *ts = nullptr;
  bool sink = false;
};

struct DrmSubscription {
  DrmContextImpl *ctx = nullptr;
  TopicCfg cfg;
  drm_attached *attached = nullptr;
  rmw_qos_profile_t qos{};
  std::mutex mu;
  std::vector<uint8_t> pending;
  bool has_pending = false;
  uint64_t seq = 0;
  uint64_t gid = 0;
  std::string ros_topic;
  std::string type;
  std::string node_name;
  std::string node_ns;
  const rosidl_message_type_support_t *ts = nullptr;
  bool sink = false;
};

struct DrmService {
  DrmContextImpl *ctx = nullptr;
  std::string name;
  std::string node_name;
  std::string node_ns;
  const rosidl_service_type_support_t *ts = nullptr;
  bool shell = false;
  TopicCfg req_cfg;
  TopicCfg resp_cfg;
  drm_attached *req_consumer = nullptr;
  drm_attached *resp_pub = nullptr;
  std::mutex mu;
  std::vector<uint8_t> pending;
  bool has_pending = false;
  uint64_t seq = 0;
};

struct DrmClient {
  DrmContextImpl *ctx = nullptr;
  std::string name;
  std::string node_name;
  std::string node_ns;
  const rosidl_service_type_support_t *ts = nullptr;
  bool shell = false;
  TopicCfg req_cfg;
  TopicCfg resp_cfg;
  drm_attached *req_pub = nullptr;
  drm_attached *resp_consumer = nullptr;
  std::mutex mu;
  std::vector<uint8_t> pending;
  bool has_pending = false;
  int64_t next_seq = 1;
  int64_t last_seq = 0;
};

struct DrmWaitSet {
  DrmContextImpl *ctx = nullptr;
};

std::atomic<uint64_t> g_next_gid{1};

uint64_t now_ns() {
  return static_cast<uint64_t>(std::chrono::duration_cast<std::chrono::nanoseconds>(
      std::chrono::steady_clock::now().time_since_epoch()).count());
}

void set_error(const char *msg) {
  fprintf(stderr, "[rmw_drm_cpp] %s\n", msg);
}

bool hex16(const std::string &hex, uint8_t out[16]) {
  if (hex.size() != 32) return false;
  for (size_t i = 0; i < 16; ++i) {
    unsigned int v = 0;
    if (sscanf(hex.c_str() + i * 2, "%2x", &v) != 1) return false;
    out[i] = static_cast<uint8_t>(v);
  }
  return true;
}

std::string segment_name(const std::string &deployment_id, uint32_t slot) {
  char buf[128];
  snprintf(buf, sizeof buf, "/drm.%s.%016llx", deployment_id.c_str(),
           static_cast<unsigned long long>(slot));
  return buf;
}

std::string deployment_path() {
  const char *p = getenv("DRM_RMW_DEPLOYMENT");
  return p ? p : "";
}

std::string lock_dir_from_env() {
  const char *p = getenv("DRM_RMW_LOCK_DIR");
  return p ? p : "/tmp/drm-rmw-locks";
}

bool ends_with_local(const std::string &s, const std::string &suffix) {
  return s.size() >= suffix.size() &&
         s.compare(s.size() - suffix.size(), suffix.size(), suffix) == 0;
}

DrmContextImpl *load_context() {
  const std::string path = deployment_path();
  if (path.empty()) {
    set_error("DRM_RMW_DEPLOYMENT is not set");
    return nullptr;
  }
  std::ifstream in(path);
  if (!in) {
    set_error("cannot open DRM_RMW_DEPLOYMENT");
    return nullptr;
  }
  nlohmann::json j;
  try {
    in >> j;
  } catch (const std::exception &e) {
    fprintf(stderr, "[rmw_drm_cpp] deployment parse: %s\n", e.what());
    return nullptr;
  }
  auto *ctx = new DrmContextImpl();
  try {
    ctx->deployment_id = j.at("deployment_id").get<std::string>();
    ctx->lock_dir = lock_dir_from_env();
    for (const auto &it : j.at("topics").items()) {
      TopicCfg c;
      c.drm_name = it.key();
      const auto &v = it.value();
      if (!hex16(v.at("schema_hash").get<std::string>(), c.schema) ||
          !hex16(v.at("layout_hash").get<std::string>(), c.layout)) {
        delete ctx;
        return nullptr;
      }
      c.slot = v.at("slot").get<uint32_t>();
      c.sample_max = v.at("payload_capacity").get<uint64_t>();
      c.depth = v.at("history_depth").get<uint64_t>();
      c.pool = v.at("pool_size").get<uint64_t>();
      c.slot_align = v.value("slot_align", uint64_t{8});
      c.overflow = v.value("overflow", std::string("overwrite")) == "reject" ? 1 : 0;
      c.segment = segment_name(ctx->deployment_id, c.slot);
      ctx->topics.emplace(c.drm_name, std::move(c));
    }
    for (const auto &it : j.at("topics").items()) {
      const std::string &key = it.key();
      const std::string type = it.value().value("ros_type", "");
      if (key.rfind("ros/", 0) != 0) continue;
      const std::string rest = key.substr(4);
      const std::string svc_prefix = "svc/";
      if (rest.rfind(svc_prefix, 0) == 0) {
        const std::string body = rest.substr(svc_prefix.size());
        const std::string req_suffix = "/request";
        const std::string resp_suffix = "/response";
        std::string svc;
        if (ends_with_local(body, req_suffix))
          svc = body.substr(0, body.size() - req_suffix.size());
        else if (ends_with_local(body, resp_suffix))
          svc = body.substr(0, body.size() - resp_suffix.size());
        if (!svc.empty()) {
          const std::string name = "/" + svc;
          bool seen = false;
          for (const auto &e : ctx->declared_services)
            if (e.first == name) seen = true;
          if (!seen) ctx->declared_services.emplace_back(name, type.empty() ? "ros2/srv" : type);
        }
      } else {
        ctx->declared_topics.emplace_back("/" + rest, type.empty() ? "ros2/msg" : type);
      }
    }
  } catch (const std::exception &e) {
    fprintf(stderr, "[rmw_drm_cpp] deployment shape: %s\n", e.what());
    delete ctx;
    return nullptr;
  }
  return ctx;
}

const TopicCfg *find_topic(const DrmContextImpl *ctx, const std::string &ros_topic) {
  std::string key = ros_topic;
  if (!key.empty() && key[0] == '/') key.erase(0, 1);
  auto it = ctx->topics.find("ros/" + key);
  if (it != ctx->topics.end()) return &it->second;
  it = ctx->topics.find(key);
  if (it != ctx->topics.end()) return &it->second;
  return nullptr;
}

bool ends_with(const std::string &s, const char *suffix) {
  const size_t n = std::strlen(suffix);
  return s.size() >= n && s.compare(s.size() - n, n, suffix) == 0;
}

bool is_parameter_service(const std::string &name) {
  return ends_with(name, "/get_parameters") || ends_with(name, "/get_parameter_types") ||
         ends_with(name, "/set_parameters") || ends_with(name, "/set_parameters_atomically") ||
         ends_with(name, "/list_parameters") || ends_with(name, "/describe_parameters") ||
         ends_with(name, "/get_type_description") ||
         ends_with(name, "/get_type_description_sources");
}

const TopicCfg *find_service_topic(const DrmContextImpl *ctx, const std::string &service_name,
                                   const char *suffix) {
  std::string key = service_name;
  if (!key.empty() && key[0] == '/') key.erase(0, 1);
  auto it = ctx->topics.find("ros/svc/" + key + "/" + suffix);
  if (it != ctx->topics.end()) return &it->second;
  return nullptr;
}

void trigger_graph(DrmContextImpl *ctx) {
  if (ctx == nullptr) return;
  for (auto *n : ctx->nodes) {
    if (n->graph_gc != nullptr && n->graph_gc->data != nullptr) {
      static_cast<GuardData *>(n->graph_gc->data)->triggered.store(true);
    }
  }
}

rmw_qos_profile_t resolve_qos(rmw_qos_profile_t q) {
  if (q.history == RMW_QOS_POLICY_HISTORY_SYSTEM_DEFAULT)
    q.history = RMW_QOS_POLICY_HISTORY_KEEP_LAST;
  if (q.depth == 0) q.depth = 10;
  if (q.reliability == RMW_QOS_POLICY_RELIABILITY_SYSTEM_DEFAULT)
    q.reliability = RMW_QOS_POLICY_RELIABILITY_RELIABLE;
  if (q.durability == RMW_QOS_POLICY_DURABILITY_SYSTEM_DEFAULT)
    q.durability = RMW_QOS_POLICY_DURABILITY_VOLATILE;
  if (q.liveliness == RMW_QOS_POLICY_LIVELINESS_SYSTEM_DEFAULT)
    q.liveliness = RMW_QOS_POLICY_LIVELINESS_AUTOMATIC;
  return q;
}

const message_type_support_callbacks_t *fastrtps_callbacks(
    const rosidl_message_type_support_t *ts) {
  if (ts == nullptr) return nullptr;
  const auto *fast = get_message_typesupport_handle(ts, "rosidl_typesupport_fastrtps_cpp");
  if (fast == nullptr) fast = get_message_typesupport_handle(ts, "rosidl_typesupport_fastrtps_c");
  if (fast == nullptr || fast->data == nullptr) return nullptr;
  return static_cast<const message_type_support_callbacks_t *>(fast->data);
}

bool serialize_message(const rosidl_message_type_support_t *ts, const void *msg,
                       std::vector<uint8_t> &out, uint64_t limit) {
  const auto *cb = fastrtps_callbacks(ts);
  if (cb == nullptr || cb->cdr_serialize == nullptr || cb->get_serialized_size == nullptr)
    return false;
  try {
    const size_t est = static_cast<size_t>(cb->get_serialized_size(msg)) + 32;
    const size_t cap = limit > 0 ? std::min<uint64_t>(limit, est + 32) : est;
    out.assign(cap, 0);
    eprosima::fastcdr::FastBuffer fb(reinterpret_cast<char *>(out.data()), out.size());
    eprosima::fastcdr::Cdr cdr(fb, eprosima::fastcdr::Cdr::LITTLE_ENDIANNESS,
                               eprosima::fastcdr::CdrVersion::DDS_CDR);
    cdr.serialize_encapsulation();
    if (!cb->cdr_serialize(msg, cdr)) return false;
    const size_t used = static_cast<size_t>(cdr.get_current_position() -
                                             reinterpret_cast<char *>(out.data()));
    if (limit > 0 && used > limit) return false;
    out.resize(used);
    return true;
  } catch (...) {
    return false;
  }
}

bool deserialize_message(const rosidl_message_type_support_t *ts, const uint8_t *data,
                         size_t len, void *msg) {
  const auto *cb = fastrtps_callbacks(ts);
  if (cb == nullptr || cb->cdr_deserialize == nullptr) return false;
  try {
    eprosima::fastcdr::FastBuffer fb(const_cast<char *>(reinterpret_cast<const char *>(data)),
                                     len);
    eprosima::fastcdr::Cdr cdr(fb, eprosima::fastcdr::Cdr::LITTLE_ENDIANNESS,
                               eprosima::fastcdr::CdrVersion::DDS_CDR);
    cdr.read_encapsulation();
    return cb->cdr_deserialize(cdr, msg);
  } catch (...) {
    return false;
  }
}

std::string type_name_from_ts(const rosidl_message_type_support_t *ts) {
  if (ts == nullptr || ts->get_type_description_func == nullptr) return "ros2/msg";
  try {
    const auto *desc = ts->get_type_description_func(ts);
    if (desc != nullptr && desc->type_description.type_name.data != nullptr)
      return std::string(desc->type_description.type_name.data,
                         desc->type_description.type_name.size);
  } catch (...) {
  }
  return "ros2/msg";
}

rmw_guard_condition_t *alloc_gc(rmw_context_t *context) {
  auto *gc = static_cast<rmw_guard_condition_t *>(calloc(1, sizeof(rmw_guard_condition_t)));
  auto *gd = new GuardData();
  gc->implementation_identifier = kImpl;
  gc->data = gd;
  gc->context = context;
  return gc;
}

bool open_attached(const TopicCfg &cfg, const std::string &lock_dir, uint8_t mode,
                   uint64_t timeout_ms, drm_attached **out) {
  return drm_attached_open_aligned(cfg.segment.c_str(), cfg.drm_name.c_str(),
                                   lock_dir.c_str(), cfg.schema, cfg.layout, cfg.slot,
                                   cfg.sample_max, cfg.depth, cfg.pool, cfg.overflow, mode,
                                   timeout_ms, cfg.slot_align, out) == DRM_OK;
}

bool poll_subscription(DrmSubscription *s) {
  if (s == nullptr || s->sink || s->attached == nullptr) return false;
  if (s->has_pending) return true;
  uint64_t missed = 0;
  for (int attempt = 0; attempt < 2; ++attempt) {
    drm_borrow_view view{};
    const drm_status st = drm_attached_borrow_next(s->attached, &view, &missed);
    if (st == DRM_OK) {
      if (view.data != nullptr && view.len > 0) {
        const auto *p = static_cast<const uint8_t *>(view.data);
        s->pending.assign(p, p + view.len);
      } else {
        s->pending.clear();
      }
      (void)drm_attached_borrow_release(s->attached, view.token);
      s->has_pending = true;
      return true;
    }
    if (st != DRM_ERR_GAP) return false;
  }
  return false;
}
bool poll_consumer(drm_attached *&handle, const TopicCfg &cfg, DrmContextImpl *ctx,
                   std::vector<uint8_t> &pending, bool &has_pending) {
  if (has_pending) return true;
  if (handle == nullptr) {
    drm_attached *h = nullptr;
    if (open_attached(cfg, ctx->lock_dir, DRM_ATTACHED_CONSUMER, 1, &h)) handle = h;
    else return false;
  }
  uint64_t missed = 0;
  for (int attempt = 0; attempt < 2; ++attempt) {
    drm_borrow_view view{};
    const drm_status st = drm_attached_borrow_next(handle, &view, &missed);
    if (st == DRM_OK) {
      if (view.data != nullptr && view.len > 0) {
        const auto *p = static_cast<const uint8_t *>(view.data);
        pending.assign(p, p + view.len);
      } else {
        pending.clear();
      }
      (void)drm_attached_borrow_release(handle, view.token);
      has_pending = true;
      return true;
    }
    if (st != DRM_ERR_GAP) return false;
  }
  return false;
}

void ensure_subscription_open(DrmSubscription *s) {
  if (s->attached != nullptr) return;
  drm_attached *h = nullptr;
  if (open_attached(s->cfg, s->ctx->lock_dir, DRM_ATTACHED_CONSUMER, 1, &h)) {
    s->attached = h;
  }
}

void register_entity(DrmContextImpl *ctx, const Entity &e) {
  std::lock_guard<std::mutex> lk(ctx->mu);
  ctx->entities.push_back(e);
  trigger_graph(ctx);
}

void unregister_entity(DrmContextImpl *ctx, const std::string &name, int kind) {
  std::lock_guard<std::mutex> lk(ctx->mu);
  for (auto it = ctx->entities.begin(); it != ctx->entities.end(); ++it) {
    if (it->name == name && it->kind == kind) {
      ctx->entities.erase(it);
      break;
    }
  }
  trigger_graph(ctx);
}

void fill_names_and_types(rmw_names_and_types_t *out, const std::vector<std::pair<std::string, std::string>> &items,
                          rcutils_allocator_t *allocator) {
  out->names = rcutils_get_zero_initialized_string_array();
  out->types = nullptr;
  if (rmw_names_and_types_init(out, items.size(), allocator) != RMW_RET_OK) return;
  for (size_t i = 0; i < items.size(); ++i) {
    out->names.data[i] = rcutils_strdup(items[i].first.c_str(), *allocator);
    if (rcutils_string_array_init(&out->types[i], 1, allocator) == RCUTILS_RET_OK)
      out->types[i].data[0] = rcutils_strdup(items[i].second.c_str(), *allocator);
  }
}

}  // namespace

extern "C" {

const char *rmw_get_implementation_identifier(void) { return kImpl; }

const char *rmw_get_serialization_format(void) { return "cdr"; }

rmw_ret_t rmw_init_options_init(rmw_init_options_t *init_options,
                                rcutils_allocator_t allocator) {
  if (init_options == nullptr) return RMW_RET_INVALID_ARGUMENT;
  memset(init_options, 0, sizeof(*init_options));
  init_options->implementation_identifier = kImpl;
  init_options->allocator = allocator;
  return RMW_RET_OK;
}

rmw_ret_t rmw_init_options_copy(const rmw_init_options_t *src, rmw_init_options_t *dst) {
  if (src == nullptr || dst == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *dst = *src;
  dst->enclave = nullptr;
  if (src->enclave != nullptr) dst->enclave = strdup(src->enclave);
  dst->implementation_identifier = kImpl;
  return RMW_RET_OK;
}

rmw_ret_t rmw_init_options_fini(rmw_init_options_t *init_options) {
  if (init_options == nullptr) return RMW_RET_INVALID_ARGUMENT;
  free(init_options->enclave);
  init_options->enclave = nullptr;
  init_options->implementation_identifier = nullptr;
  return RMW_RET_OK;
}

rmw_ret_t rmw_init(const rmw_init_options_t *options, rmw_context_t *context) {
  if (options == nullptr || context == nullptr) return RMW_RET_INVALID_ARGUMENT;
  context->implementation_identifier = kImpl;
  context->options = *options;
  context->options.enclave = options->enclave ? strdup(options->enclave) : nullptr;
  context->instance_id = options->instance_id;
  context->actual_domain_id = options->domain_id;
  auto *ctx = load_context();
  if (ctx == nullptr) return RMW_RET_ERROR;
  context->impl = reinterpret_cast<rmw_context_impl_t *>(ctx);
  return RMW_RET_OK;
}

rmw_ret_t rmw_shutdown(rmw_context_t *context) {
  if (context == nullptr || context->impl == nullptr) return RMW_RET_INVALID_ARGUMENT;
  auto *ctx = reinterpret_cast<DrmContextImpl *>(context->impl);
  ctx->shutdown.store(true);
  trigger_graph(ctx);
  return RMW_RET_OK;
}

rmw_ret_t rmw_context_fini(rmw_context_t *context) {
  if (context == nullptr) return RMW_RET_INVALID_ARGUMENT;
  if (context->impl != nullptr) {
    auto *ctx = reinterpret_cast<DrmContextImpl *>(context->impl);
    delete ctx;
    context->impl = nullptr;
  }
  free(context->options.enclave);
  context->options.enclave = nullptr;
  context->implementation_identifier = nullptr;
  return RMW_RET_OK;
}

rmw_node_t *rmw_create_node(rmw_context_t *context, const char *name, const char *namespace_) {
  if (context == nullptr || context->impl == nullptr || name == nullptr || namespace_ == nullptr)
    return nullptr;
  auto *node = static_cast<rmw_node_t *>(calloc(1, sizeof(rmw_node_t)));
  auto *nd = new DrmNodeData();
  nd->ctx = reinterpret_cast<DrmContextImpl *>(context->impl);
  nd->name = name;
  nd->ns = namespace_;
  nd->graph_gc = alloc_gc(context);
  node->implementation_identifier = kImpl;
  node->data = nd;
  node->name = strdup(name);
  node->namespace_ = strdup(namespace_);
  node->context = context;
  {
    std::lock_guard<std::mutex> lk(nd->ctx->mu);
    nd->ctx->nodes.push_back(nd);
  }
  trigger_graph(nd->ctx);
  return node;
}

rmw_ret_t rmw_destroy_node(rmw_node_t *node) {
  if (node == nullptr) return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  if (nd != nullptr) {
    {
      std::lock_guard<std::mutex> lk(nd->ctx->mu);
      auto &v = nd->ctx->nodes;
      for (auto it = v.begin(); it != v.end(); ++it) {
        if (*it == nd) {
          v.erase(it);
          break;
        }
      }
    }
    if (nd->graph_gc != nullptr) {
      delete static_cast<GuardData *>(nd->graph_gc->data);
      free(nd->graph_gc);
    }
    trigger_graph(nd->ctx);
    delete nd;
  }
  free(const_cast<char *>(node->name));
  free(const_cast<char *>(node->namespace_));
  free(node);
  return RMW_RET_OK;
}

const rmw_guard_condition_t *rmw_node_get_graph_guard_condition(const rmw_node_t *node) {
  if (node == nullptr || node->data == nullptr) return nullptr;
  return static_cast<DrmNodeData *>(node->data)->graph_gc;
}

rmw_guard_condition_t *rmw_create_guard_condition(rmw_context_t *context) {
  if (context == nullptr) return nullptr;
  return alloc_gc(context);
}

rmw_ret_t rmw_destroy_guard_condition(rmw_guard_condition_t *guard_condition) {
  if (guard_condition == nullptr) return RMW_RET_INVALID_ARGUMENT;
  delete static_cast<GuardData *>(guard_condition->data);
  free(guard_condition);
  return RMW_RET_OK;
}

rmw_ret_t rmw_trigger_guard_condition(const rmw_guard_condition_t *guard_condition) {
  if (guard_condition == nullptr || guard_condition->data == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  static_cast<GuardData *>(guard_condition->data)->triggered.store(true);
  return RMW_RET_OK;
}

rmw_ret_t rmw_init_publisher_allocation(const rosidl_message_type_support_t *type_support,
                                        const rosidl_runtime_c__Sequence__bound *bounds,
                                        rmw_publisher_allocation_t *allocation) {
  (void)type_support;
  (void)bounds;
  if (allocation == nullptr) return RMW_RET_INVALID_ARGUMENT;
  allocation->implementation_identifier = kImpl;
  allocation->data = nullptr;
  return RMW_RET_OK;
}

rmw_ret_t rmw_fini_publisher_allocation(rmw_publisher_allocation_t *allocation) {
  (void)allocation;
  return RMW_RET_OK;
}

rmw_ret_t rmw_init_subscription_allocation(const rosidl_message_type_support_t *type_support,
                                           const rosidl_runtime_c__Sequence__bound *bounds,
                                           rmw_subscription_allocation_t *allocation) {
  (void)type_support;
  (void)bounds;
  if (allocation == nullptr) return RMW_RET_INVALID_ARGUMENT;
  allocation->implementation_identifier = kImpl;
  allocation->data = nullptr;
  return RMW_RET_OK;
}

rmw_ret_t rmw_fini_subscription_allocation(rmw_subscription_allocation_t *allocation) {
  (void)allocation;
  return RMW_RET_OK;
}

rmw_publisher_t *rmw_create_publisher(const rmw_node_t *node,
                                      const rosidl_message_type_support_t *type_support,
                                      const char *topic_name,
                                      const rmw_qos_profile_t *qos_profile,
                                      const rmw_publisher_options_t *publisher_options) {
  if (node == nullptr || node->data == nullptr || type_support == nullptr ||
      topic_name == nullptr || qos_profile == nullptr || publisher_options == nullptr)
    return nullptr;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  DrmContextImpl *ctx = nd->ctx;
  const bool sink = std::strcmp(topic_name, "/rosout") == 0 ||
                    std::strcmp(topic_name, "/parameter_events") == 0;
  const TopicCfg *cfg = sink ? nullptr : find_topic(ctx, topic_name);
  if (!sink && cfg == nullptr) {
    fprintf(stderr, "[rmw_drm_cpp] undeclared publisher topic: %s\n", topic_name);
    return nullptr;
  }
  if (!sink) {
    std::lock_guard<std::mutex> lk(ctx->mu);
    for (const auto &e : ctx->entities) {
      if (e.kind == 0 && e.name == topic_name) {
        fprintf(stderr, "[rmw_drm_cpp] single-writer violation on %s\n", topic_name);
        return nullptr;
      }
    }
  }
  drm_attached *attached = nullptr;
  if (!sink && !open_attached(*cfg, ctx->lock_dir, DRM_ATTACHED_PUBLISHER, 5000, &attached)) {
    fprintf(stderr, "[rmw_drm_cpp] publisher attach failed for %s\n", topic_name);
    return nullptr;
  }
  auto *p = new DrmPublisher();
  p->ctx = ctx;
  if (cfg != nullptr) p->cfg = *cfg;
  p->attached = attached;
  p->sink = sink;
  p->qos = resolve_qos(*qos_profile);
  p->gid = g_next_gid.fetch_add(1);
  p->ros_topic = topic_name;
  p->type = type_name_from_ts(type_support);
  p->node_name = nd->name;
  p->node_ns = nd->ns;
  p->ts = type_support;
  auto *pub = static_cast<rmw_publisher_t *>(calloc(1, sizeof(rmw_publisher_t)));
  pub->implementation_identifier = kImpl;
  pub->data = p;
  pub->topic_name = strdup(topic_name);
  pub->options = *publisher_options;
  pub->can_loan_messages = false;
  if (!sink) register_entity(ctx, Entity{topic_name, p->type, nd->name, nd->ns, 0});
  return pub;
}

rmw_ret_t rmw_destroy_publisher(rmw_node_t *node, rmw_publisher_t *publisher) {
  if (node == nullptr || publisher == nullptr) return RMW_RET_INVALID_ARGUMENT;
  auto *p = static_cast<DrmPublisher *>(publisher->data);
  if (p != nullptr) {
    unregister_entity(p->ctx, p->ros_topic, 0);
    if (p->attached != nullptr) drm_attached_close(p->attached);
    delete p;
  }
  free(const_cast<char *>(publisher->topic_name));
  free(publisher);
  return RMW_RET_OK;
}

rmw_ret_t rmw_publish_serialized_message(const rmw_publisher_t *publisher,
                                         const rmw_serialized_message_t *serialized_message,
                                         rmw_publisher_allocation_t *allocation) {
  (void)allocation;
  if (publisher == nullptr || publisher->data == nullptr || serialized_message == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *p = static_cast<DrmPublisher *>(publisher->data);
  if (p->sink) return RMW_RET_OK;
  if (serialized_message->buffer_length > p->cfg.sample_max)
    return RMW_RET_INVALID_ARGUMENT;
  std::lock_guard<std::mutex> lk(p->mu);
  if (p->attached == nullptr) return RMW_RET_ERROR;
  const drm_status st = drm_attached_publish(
      p->attached, serialized_message->buffer, serialized_message->buffer_length, nullptr);
  return st == DRM_OK ? RMW_RET_OK : RMW_RET_ERROR;
}

rmw_ret_t rmw_publish(const rmw_publisher_t *publisher, const void *ros_message,
                      rmw_publisher_allocation_t *allocation) {
  if (publisher == nullptr || publisher->data == nullptr || ros_message == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *p = static_cast<DrmPublisher *>(publisher->data);
  if (p->sink) return RMW_RET_OK;
  std::vector<uint8_t> bytes;
  if (!serialize_message(p->ts, ros_message, bytes, p->cfg.sample_max))
    return RMW_RET_INVALID_ARGUMENT;
  std::lock_guard<std::mutex> lk(p->mu);
  if (p->attached == nullptr) return RMW_RET_ERROR;
  const drm_status st = drm_attached_publish(p->attached, bytes.data(), bytes.size(), nullptr);
  return st == DRM_OK ? RMW_RET_OK : RMW_RET_ERROR;
}

rmw_ret_t rmw_publish_loaned_message(const rmw_publisher_t *publisher, void *ros_message,
                                     rmw_publisher_allocation_t *allocation) {
  (void)publisher;
  (void)ros_message;
  (void)allocation;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_borrow_loaned_message(const rmw_publisher_t *publisher,
                                    const rosidl_message_type_support_t *type_support,
                                    void **ros_message) {
  (void)publisher;
  (void)type_support;
  (void)ros_message;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_return_loaned_message_from_publisher(const rmw_publisher_t *publisher,
                                                   void *loaned_message) {
  (void)publisher;
  (void)loaned_message;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_return_loaned_message_from_subscription(const rmw_subscription_t *subscription,
                                                      void *loaned_message) {
  (void)subscription;
  (void)loaned_message;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_publisher_count_matched_subscriptions(const rmw_publisher_t *publisher,
                                                     size_t *subscription_count) {
  if (subscription_count == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *subscription_count = 0;
  if (publisher != nullptr && publisher->data != nullptr) {
    auto *p = static_cast<DrmPublisher *>(publisher->data);
    if (!p->sink && p->cfg.sample_max > 0) *subscription_count = 1;
  }
  return RMW_RET_OK;
}

rmw_ret_t rmw_publisher_get_actual_qos(const rmw_publisher_t *publisher, rmw_qos_profile_t *qos) {
  if (publisher == nullptr || qos == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *qos = static_cast<DrmPublisher *>(publisher->data)->qos;
  return RMW_RET_OK;
}

rmw_ret_t rmw_publisher_assert_liveliness(const rmw_publisher_t *publisher) {
  (void)publisher;
  return RMW_RET_OK;
}

rmw_ret_t rmw_publisher_wait_for_all_acked(const rmw_publisher_t *publisher,
                                           rmw_time_t wait_timeout) {
  (void)publisher;
  (void)wait_timeout;
  return RMW_RET_OK;
}

rmw_ret_t rmw_get_serialized_message_size(const rosidl_message_type_support_t *type_support,
                                          const rosidl_runtime_c__Sequence__bound *message_bounds,
                                          size_t *size) {
  (void)type_support;
  (void)message_bounds;
  if (size == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *size = 0;
  return RMW_RET_OK;
}

rmw_ret_t rmw_serialize(const void *ros_message, const rosidl_message_type_support_t *type_support,
                        rmw_serialized_message_t *serialized_message) {
  if (ros_message == nullptr || type_support == nullptr || serialized_message == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  std::vector<uint8_t> bytes;
  if (!serialize_message(type_support, ros_message, bytes, 0)) return RMW_RET_ERROR;
  if (rmw_serialized_message_resize(serialized_message, bytes.size()) != RCUTILS_RET_OK)
    return RMW_RET_BAD_ALLOC;
  if (!bytes.empty()) memcpy(serialized_message->buffer, bytes.data(), bytes.size());
  serialized_message->buffer_length = bytes.size();
  return RMW_RET_OK;
}

rmw_ret_t rmw_deserialize(const rmw_serialized_message_t *serialized_message,
                          const rosidl_message_type_support_t *type_support, void *ros_message) {
  if (serialized_message == nullptr || type_support == nullptr || ros_message == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  if (!deserialize_message(type_support, serialized_message->buffer,
                           serialized_message->buffer_length, ros_message))
    return RMW_RET_ERROR;
  return RMW_RET_OK;
}

rmw_subscription_t *rmw_create_subscription(const rmw_node_t *node,
                                            const rosidl_message_type_support_t *type_support,
                                            const char *topic_name,
                                            const rmw_qos_profile_t *qos_profile,
                                            const rmw_subscription_options_t *subscription_options) {
  if (node == nullptr || node->data == nullptr || type_support == nullptr ||
      topic_name == nullptr || qos_profile == nullptr || subscription_options == nullptr)
    return nullptr;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  DrmContextImpl *ctx = nd->ctx;
  const bool sink = std::strcmp(topic_name, "/rosout") == 0 ||
                    std::strcmp(topic_name, "/parameter_events") == 0;
  const TopicCfg *cfg = sink ? nullptr : find_topic(ctx, topic_name);
  if (!sink && cfg == nullptr) {
    fprintf(stderr, "[rmw_drm_cpp] undeclared subscription topic: %s\n", topic_name);
    return nullptr;
  }
  auto *s = new DrmSubscription();
  s->ctx = ctx;
  if (cfg != nullptr) s->cfg = *cfg;
  s->sink = sink;
  s->qos = resolve_qos(*qos_profile);
  s->gid = g_next_gid.fetch_add(1);
  s->ros_topic = topic_name;
  s->type = type_name_from_ts(type_support);
  s->node_name = nd->name;
  s->node_ns = nd->ns;
  s->ts = type_support;
  if (!sink) ensure_subscription_open(s);
  auto *sub = static_cast<rmw_subscription_t *>(calloc(1, sizeof(rmw_subscription_t)));
  sub->implementation_identifier = kImpl;
  sub->data = s;
  sub->topic_name = strdup(topic_name);
  sub->options = *subscription_options;
  sub->can_loan_messages = false;
  if (!sink) register_entity(ctx, Entity{topic_name, s->type, nd->name, nd->ns, 1});
  return sub;
}

rmw_ret_t rmw_destroy_subscription(rmw_node_t *node, rmw_subscription_t *subscription) {
  if (node == nullptr || subscription == nullptr) return RMW_RET_INVALID_ARGUMENT;
  auto *s = static_cast<DrmSubscription *>(subscription->data);
  if (s != nullptr) {
    unregister_entity(s->ctx, s->ros_topic, 1);
    if (s->attached != nullptr) drm_attached_close(s->attached);
    delete s;
  }
  free(const_cast<char *>(subscription->topic_name));
  free(subscription);
  return RMW_RET_OK;
}

rmw_ret_t rmw_subscription_count_matched_publishers(const rmw_subscription_t *subscription,
                                                    size_t *publisher_count) {
  if (publisher_count == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *publisher_count = 0;
  if (subscription != nullptr && subscription->data != nullptr) {
    auto *s = static_cast<DrmSubscription *>(subscription->data);
    if (!s->sink && s->cfg.sample_max > 0) *publisher_count = 1;
  }
  return RMW_RET_OK;
}

rmw_ret_t rmw_subscription_get_actual_qos(const rmw_subscription_t *subscription,
                                          rmw_qos_profile_t *qos) {
  if (subscription == nullptr || qos == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *qos = static_cast<DrmSubscription *>(subscription->data)->qos;
  return RMW_RET_OK;
}

rmw_ret_t rmw_take_with_info(const rmw_subscription_t *subscription, void *ros_message,
                             bool *taken, rmw_message_info_t *message_info,
                             rmw_subscription_allocation_t *allocation) {
  (void)allocation;
  if (subscription == nullptr || subscription->data == nullptr || ros_message == nullptr ||
      taken == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *s = static_cast<DrmSubscription *>(subscription->data);
  std::lock_guard<std::mutex> lk(s->mu);
  if (s->attached == nullptr) ensure_subscription_open(s);
  if (!poll_subscription(s)) {
    *taken = false;
    return RMW_RET_OK;
  }
  if (!deserialize_message(s->ts, s->pending.data(), s->pending.size(), ros_message)) {
    s->has_pending = false;
    return RMW_RET_ERROR;
  }
  s->has_pending = false;
  *taken = true;
  if (message_info != nullptr) {
    memset(message_info, 0, sizeof(*message_info));
    message_info->source_timestamp = static_cast<int64_t>(now_ns());
    message_info->received_timestamp = static_cast<int64_t>(now_ns());
    message_info->publication_sequence_number = ++s->seq;
  }
  return RMW_RET_OK;
}

rmw_ret_t rmw_take(const rmw_subscription_t *subscription, void *ros_message, bool *taken,
                   rmw_subscription_allocation_t *allocation) {
  rmw_message_info_t info{};
  return rmw_take_with_info(subscription, ros_message, taken, &info, allocation);
}

rmw_ret_t rmw_take_serialized_message_with_info(const rmw_subscription_t *subscription,
                                                rmw_serialized_message_t *serialized_message,
                                                bool *taken, rmw_message_info_t *message_info,
                                                rmw_subscription_allocation_t *allocation) {
  (void)allocation;
  if (subscription == nullptr || subscription->data == nullptr ||
      serialized_message == nullptr || taken == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *s = static_cast<DrmSubscription *>(subscription->data);
  std::lock_guard<std::mutex> lk(s->mu);
  if (s->attached == nullptr) ensure_subscription_open(s);
  if (!poll_subscription(s)) {
    *taken = false;
    return RMW_RET_OK;
  }
  if (rmw_serialized_message_resize(serialized_message, s->pending.size()) != RCUTILS_RET_OK)
    return RMW_RET_BAD_ALLOC;
  if (!s->pending.empty())
    memcpy(serialized_message->buffer, s->pending.data(), s->pending.size());
  serialized_message->buffer_length = s->pending.size();
  s->has_pending = false;
  *taken = true;
  if (message_info != nullptr) {
    memset(message_info, 0, sizeof(*message_info));
    message_info->source_timestamp = static_cast<int64_t>(now_ns());
    message_info->received_timestamp = static_cast<int64_t>(now_ns());
    message_info->publication_sequence_number = ++s->seq;
  }
  return RMW_RET_OK;
}

rmw_ret_t rmw_take_serialized_message(const rmw_subscription_t *subscription,
                                      rmw_serialized_message_t *serialized_message, bool *taken,
                                      rmw_subscription_allocation_t *allocation) {
  rmw_message_info_t info{};
  return rmw_take_serialized_message_with_info(subscription, serialized_message, taken, &info,
                                               allocation);
}

rmw_ret_t rmw_take_sequence(const rmw_subscription_t *subscription, size_t count,
                            rmw_message_sequence_t *message_sequence,
                            rmw_message_info_sequence_t *message_info_sequence, size_t *taken,
                            rmw_subscription_allocation_t *allocation) {
  (void)subscription;
  (void)count;
  (void)message_sequence;
  (void)message_info_sequence;
  (void)allocation;
  if (taken == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *taken = 0;
  return RMW_RET_OK;
}

rmw_ret_t rmw_take_loaned_message(const rmw_subscription_t *subscription,
                                  void **loaned_message, bool *taken,
                                  rmw_subscription_allocation_t *allocation) {
  (void)subscription;
  (void)loaned_message;
  (void)allocation;
  if (taken == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *taken = false;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_take_loaned_message_with_info(const rmw_subscription_t *subscription,
                                            void **loaned_message, bool *taken,
                                            rmw_message_info_t *message_info,
                                            rmw_subscription_allocation_t *allocation) {
  (void)message_info;
  return rmw_take_loaned_message(subscription, loaned_message, taken, allocation);
}

rmw_ret_t rmw_subscription_set_on_new_message_callback(rmw_subscription_t *subscription,
                                                       rmw_event_callback_t callback,
                                                       const void *user_data) {
  (void)subscription;
  (void)callback;
  (void)user_data;
  return RMW_RET_OK;
}

rmw_ret_t rmw_subscription_set_content_filter(rmw_subscription_t *subscription,
                                              const rmw_subscription_content_filter_options_t *options) {
  (void)subscription;
  (void)options;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_subscription_get_content_filter(const rmw_subscription_t *subscription,
                                              rcutils_allocator_t *allocator,
                                              rmw_subscription_content_filter_options_t *options) {
  (void)subscription;
  (void)allocator;
  (void)options;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_subscription_get_network_flow_endpoints(
    const rmw_subscription_t *subscription, rcutils_allocator_t *allocator,
    rmw_network_flow_endpoint_array_t *network_flow_endpoint_array) {
  (void)subscription;
  (void)allocator;
  (void)network_flow_endpoint_array;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_publisher_get_network_flow_endpoints(
    const rmw_publisher_t *publisher, rcutils_allocator_t *allocator,
    rmw_network_flow_endpoint_array_t *network_flow_endpoint_array) {
  (void)publisher;
  (void)allocator;
  (void)network_flow_endpoint_array;
  return RMW_RET_UNSUPPORTED;
}

rmw_wait_set_t *rmw_create_wait_set(rmw_context_t *context, size_t max_conditions) {
  (void)max_conditions;
  if (context == nullptr || context->impl == nullptr) return nullptr;
  auto *ws = static_cast<rmw_wait_set_t *>(calloc(1, sizeof(rmw_wait_set_t)));
  auto *d = new DrmWaitSet();
  d->ctx = reinterpret_cast<DrmContextImpl *>(context->impl);
  ws->implementation_identifier = kImpl;
  ws->data = d;
  return ws;
}

rmw_ret_t rmw_destroy_wait_set(rmw_wait_set_t *wait_set) {
  if (wait_set == nullptr) return RMW_RET_INVALID_ARGUMENT;
  delete static_cast<DrmWaitSet *>(wait_set->data);
  free(wait_set);
  return RMW_RET_OK;
}

rmw_ret_t rmw_wait(rmw_subscriptions_t *subscriptions, rmw_guard_conditions_t *guard_conditions,
                   rmw_services_t *services, rmw_clients_t *clients, rmw_events_t *events,
                   rmw_wait_set_t *wait_set, const rmw_time_t *wait_timeout) {
  if (wait_set == nullptr || wait_set->data == nullptr) return RMW_RET_INVALID_ARGUMENT;
  auto *ws = static_cast<DrmWaitSet *>(wait_set->data);
  std::vector<void *> sub_ptrs;
  std::vector<void *> gc_ptrs;
  std::vector<void *> svc_ptrs;
  std::vector<void *> cli_ptrs;
  if (subscriptions != nullptr)
    sub_ptrs.assign(subscriptions->subscribers,
                    subscriptions->subscribers + subscriptions->subscriber_count);
  if (guard_conditions != nullptr)
    gc_ptrs.assign(guard_conditions->guard_conditions,
                   guard_conditions->guard_conditions + guard_conditions->guard_condition_count);
  if (services != nullptr)
    svc_ptrs.assign(services->services, services->services + services->service_count);
  if (clients != nullptr)
    cli_ptrs.assign(clients->clients, clients->clients + clients->client_count);
  const uint64_t start = now_ns();
  uint64_t deadline = 0;
  const bool infinite = wait_timeout == nullptr;
  if (!infinite) deadline = start + wait_timeout->sec * 1000000000ULL + wait_timeout->nsec;
  for (;;) {
    bool ready = false;
    for (size_t i = 0; i < sub_ptrs.size(); ++i) {
      auto *s = static_cast<DrmSubscription *>(sub_ptrs[i]);
      bool r = false;
      if (s != nullptr) {
        std::lock_guard<std::mutex> lk(s->mu);
        if (s->attached == nullptr) ensure_subscription_open(s);
        r = poll_subscription(s);
      }
      if (r) ready = true;
    }
    for (size_t i = 0; i < svc_ptrs.size(); ++i) {
      auto *s = static_cast<DrmService *>(svc_ptrs[i]);
      bool r = false;
      if (s != nullptr && !s->shell) {
        std::lock_guard<std::mutex> lk(s->mu);
        r = poll_consumer(s->req_consumer, s->req_cfg, s->ctx, s->pending, s->has_pending);
      }
      if (r) ready = true;
    }
    for (size_t i = 0; i < cli_ptrs.size(); ++i) {
      auto *c = static_cast<DrmClient *>(cli_ptrs[i]);
      bool r = false;
      if (c != nullptr && !c->shell) {
        std::lock_guard<std::mutex> lk(c->mu);
        r = poll_consumer(c->resp_consumer, c->resp_cfg, c->ctx, c->pending, c->has_pending);
      }
      if (r) ready = true;
    }
    for (size_t i = 0; i < gc_ptrs.size(); ++i) {
      auto *g = static_cast<GuardData *>(gc_ptrs[i]);
      if (g != nullptr && g->triggered.exchange(false)) ready = true;
    }
    if (ready || (!infinite && now_ns() >= deadline) || ws->ctx->shutdown.load()) {
      if (subscriptions != nullptr) {
        for (size_t i = 0; i < sub_ptrs.size(); ++i) {
          auto *s = static_cast<DrmSubscription *>(sub_ptrs[i]);
          bool r = false;
          if (s != nullptr) {
            std::lock_guard<std::mutex> lk(s->mu);
            r = s->has_pending;
          }
          subscriptions->subscribers[i] = r ? sub_ptrs[i] : nullptr;
        }
      }
      if (services != nullptr) {
        for (size_t i = 0; i < svc_ptrs.size(); ++i) {
          auto *s = static_cast<DrmService *>(svc_ptrs[i]);
          bool r = false;
          if (s != nullptr) {
            std::lock_guard<std::mutex> lk(s->mu);
            r = s->has_pending;
          }
          services->services[i] = r ? svc_ptrs[i] : nullptr;
        }
      }
      if (clients != nullptr) {
        for (size_t i = 0; i < cli_ptrs.size(); ++i) {
          auto *c = static_cast<DrmClient *>(cli_ptrs[i]);
          bool r = false;
          if (c != nullptr) {
            std::lock_guard<std::mutex> lk(c->mu);
            r = c->has_pending;
          }
          clients->clients[i] = r ? cli_ptrs[i] : nullptr;
        }
      }
      if (guard_conditions != nullptr)
        for (size_t i = 0; i < gc_ptrs.size(); ++i)
          guard_conditions->guard_conditions[i] = nullptr;
      if (events != nullptr)
        for (size_t i = 0; i < events->event_count; ++i) events->events[i] = nullptr;
      if (!ready) return RMW_RET_TIMEOUT;
      return RMW_RET_OK;
    }
    std::this_thread::sleep_for(std::chrono::milliseconds(1));
  }
}

rmw_service_t *rmw_create_service(const rmw_node_t *node,
                                  const rosidl_service_type_support_t *type_support,
                                  const char *service_name,
                                  const rmw_qos_profile_t *qos_policies) {
  (void)qos_policies;
  if (node == nullptr || node->data == nullptr || type_support == nullptr ||
      service_name == nullptr)
    return nullptr;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  DrmContextImpl *ctx = nd->ctx;
  auto *s = new DrmService();
  s->ctx = ctx;
  s->name = service_name;
  s->node_name = nd->name;
  s->node_ns = nd->ns;
  s->ts = type_support;
  const TopicCfg *rq = find_service_topic(ctx, service_name, "request");
  const TopicCfg *rs = find_service_topic(ctx, service_name, "response");
  if (rq == nullptr || rs == nullptr) {
    if (!is_parameter_service(service_name)) {
      fprintf(stderr, "[rmw_drm_cpp] undeclared service: %s\n", service_name);
      delete s;
      return nullptr;
    }
    s->shell = true;
  } else {
    s->req_cfg = *rq;
    s->resp_cfg = *rs;
    if (!open_attached(s->resp_cfg, ctx->lock_dir, DRM_ATTACHED_PUBLISHER, 5000, &s->resp_pub)) {
      fprintf(stderr, "[rmw_drm_cpp] service response attach failed for %s\n", service_name);
      delete s;
      return nullptr;
    }
    drm_attached *h = nullptr;
    if (open_attached(s->req_cfg, ctx->lock_dir, DRM_ATTACHED_CONSUMER, 1, &h))
      s->req_consumer = h;
  }
  auto *svc = static_cast<rmw_service_t *>(calloc(1, sizeof(rmw_service_t)));
  svc->implementation_identifier = kImpl;
  svc->data = s;
  svc->service_name = strdup(service_name);
  if (!s->shell) register_entity(ctx, Entity{service_name, "ros2/srv", nd->name, nd->ns, 2});
  return svc;
}
rmw_ret_t rmw_destroy_service(rmw_node_t *node, rmw_service_t *service) {
  if (node == nullptr || service == nullptr) return RMW_RET_INVALID_ARGUMENT;
  auto *s = static_cast<DrmService *>(service->data);
  if (s != nullptr) {
    if (!s->shell) unregister_entity(s->ctx, s->name, 2);
    if (s->resp_pub != nullptr) drm_attached_close(s->resp_pub);
    if (s->req_consumer != nullptr) drm_attached_close(s->req_consumer);
    delete s;
  }
  free(const_cast<char *>(service->service_name));
  free(service);
  return RMW_RET_OK;
}
rmw_ret_t rmw_take_request(const rmw_service_t *service, rmw_service_info_t *request_header,
                           void *ros_request, bool *taken) {
  if (service == nullptr || service->data == nullptr || request_header == nullptr ||
      ros_request == nullptr || taken == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *s = static_cast<DrmService *>(service->data);
  if (s->shell) {
    *taken = false;
    return RMW_RET_OK;
  }
  std::lock_guard<std::mutex> lk(s->mu);
  if (!poll_consumer(s->req_consumer, s->req_cfg, s->ctx, s->pending, s->has_pending)) {
    *taken = false;
    return RMW_RET_OK;
  }
  if (!deserialize_message(s->ts->request_typesupport, s->pending.data(), s->pending.size(),
                           ros_request)) {
    s->has_pending = false;
    return RMW_RET_ERROR;
  }
  s->has_pending = false;
  *taken = true;
  memset(request_header, 0, sizeof(*request_header));
  request_header->request_id.sequence_number = static_cast<int64_t>(++s->seq);
  request_header->source_timestamp = static_cast<int64_t>(now_ns());
  request_header->received_timestamp = static_cast<int64_t>(now_ns());
  return RMW_RET_OK;
}
rmw_ret_t rmw_send_response(const rmw_service_t *service, rmw_request_id_t *response_header,
                            void *ros_response) {
  (void)response_header;
  if (service == nullptr || service->data == nullptr || ros_response == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *s = static_cast<DrmService *>(service->data);
  if (s->shell) return RMW_RET_OK;
  std::vector<uint8_t> bytes;
  if (!serialize_message(s->ts->response_typesupport, ros_response, bytes,
                         s->resp_cfg.sample_max))
    return RMW_RET_INVALID_ARGUMENT;
  std::lock_guard<std::mutex> lk(s->mu);
  if (s->resp_pub == nullptr) return RMW_RET_ERROR;
  const drm_status st = drm_attached_publish(s->resp_pub, bytes.data(), bytes.size(), nullptr);
  return st == DRM_OK ? RMW_RET_OK : RMW_RET_ERROR;
}
rmw_ret_t rmw_service_set_on_new_request_callback(rmw_service_t *service,
                                                  rmw_event_callback_t callback,
                                                  const void *user_data) {
  (void)service;
  (void)callback;
  (void)user_data;
  return RMW_RET_OK;
}

rmw_client_t *rmw_create_client(const rmw_node_t *node,
                                const rosidl_service_type_support_t *type_support,
                                const char *service_name,
                                const rmw_qos_profile_t *qos_policies) {
  (void)qos_policies;
  if (node == nullptr || node->data == nullptr || type_support == nullptr ||
      service_name == nullptr)
    return nullptr;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  DrmContextImpl *ctx = nd->ctx;
  auto *c = new DrmClient();
  c->ctx = ctx;
  c->name = service_name;
  c->node_name = nd->name;
  c->node_ns = nd->ns;
  c->ts = type_support;
  const TopicCfg *rq = find_service_topic(ctx, service_name, "request");
  const TopicCfg *rs = find_service_topic(ctx, service_name, "response");
  if (rq == nullptr || rs == nullptr) {
    if (!is_parameter_service(service_name)) {
      fprintf(stderr, "[rmw_drm_cpp] undeclared service client: %s\n", service_name);
      delete c;
      return nullptr;
    }
    c->shell = true;
  } else {
    c->req_cfg = *rq;
    c->resp_cfg = *rs;
    if (!open_attached(c->req_cfg, ctx->lock_dir, DRM_ATTACHED_PUBLISHER, 5000, &c->req_pub)) {
      fprintf(stderr, "[rmw_drm_cpp] service request attach failed for %s\n", service_name);
      delete c;
      return nullptr;
    }
    drm_attached *h = nullptr;
    if (open_attached(c->resp_cfg, ctx->lock_dir, DRM_ATTACHED_CONSUMER, 1, &h))
      c->resp_consumer = h;
  }
  auto *cli = static_cast<rmw_client_t *>(calloc(1, sizeof(rmw_client_t)));
  cli->implementation_identifier = kImpl;
  cli->data = c;
  cli->service_name = strdup(service_name);
  if (!c->shell) register_entity(ctx, Entity{service_name, "ros2/srv", nd->name, nd->ns, 3});
  return cli;
}
rmw_ret_t rmw_destroy_client(rmw_node_t *node, rmw_client_t *client) {
  if (node == nullptr || client == nullptr) return RMW_RET_INVALID_ARGUMENT;
  auto *c = static_cast<DrmClient *>(client->data);
  if (c != nullptr) {
    if (!c->shell) unregister_entity(c->ctx, c->name, 3);
    if (c->req_pub != nullptr) drm_attached_close(c->req_pub);
    if (c->resp_consumer != nullptr) drm_attached_close(c->resp_consumer);
    delete c;
  }
  free(const_cast<char *>(client->service_name));
  free(client);
  return RMW_RET_OK;
}
rmw_ret_t rmw_send_request(const rmw_client_t *client, const void *ros_request,
                           int64_t *sequence_id) {
  if (client == nullptr || client->data == nullptr || ros_request == nullptr ||
      sequence_id == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *c = static_cast<DrmClient *>(client->data);
  *sequence_id = 0;
  if (c->shell) return RMW_RET_UNSUPPORTED;
  std::vector<uint8_t> bytes;
  if (!serialize_message(c->ts->request_typesupport, ros_request, bytes, c->req_cfg.sample_max))
    return RMW_RET_INVALID_ARGUMENT;
  std::lock_guard<std::mutex> lk(c->mu);
  if (c->req_pub == nullptr) return RMW_RET_ERROR;
  const drm_status st = drm_attached_publish(c->req_pub, bytes.data(), bytes.size(), nullptr);
  if (st != DRM_OK) return RMW_RET_ERROR;
  c->last_seq = c->next_seq++;
  *sequence_id = c->last_seq;
  return RMW_RET_OK;
}
rmw_ret_t rmw_take_response(const rmw_client_t *client, rmw_service_info_t *request_header,
                            void *ros_response, bool *taken) {
  if (client == nullptr || client->data == nullptr || request_header == nullptr ||
      ros_response == nullptr || taken == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *c = static_cast<DrmClient *>(client->data);
  if (c->shell) {
    *taken = false;
    return RMW_RET_OK;
  }
  std::lock_guard<std::mutex> lk(c->mu);
  if (!poll_consumer(c->resp_consumer, c->resp_cfg, c->ctx, c->pending, c->has_pending)) {
    *taken = false;
    return RMW_RET_OK;
  }
  if (!deserialize_message(c->ts->response_typesupport, c->pending.data(), c->pending.size(),
                           ros_response)) {
    c->has_pending = false;
    return RMW_RET_ERROR;
  }
  c->has_pending = false;
  *taken = true;
  memset(request_header, 0, sizeof(*request_header));
  request_header->request_id.sequence_number = c->last_seq;
  request_header->source_timestamp = static_cast<int64_t>(now_ns());
  request_header->received_timestamp = static_cast<int64_t>(now_ns());
  return RMW_RET_OK;
}
rmw_ret_t rmw_client_set_on_new_response_callback(rmw_client_t *client,
                                                  rmw_event_callback_t callback,
                                                  const void *user_data) {
  (void)client;
  (void)callback;
  (void)user_data;
  return RMW_RET_OK;
}

rmw_ret_t rmw_service_server_is_available(const rmw_node_t *node,
                                          const rmw_client_t *client, bool *is_available) {
  (void)node;
  if (client == nullptr || client->data == nullptr || is_available == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *c = static_cast<DrmClient *>(client->data);
  *is_available = !c->shell;
  return RMW_RET_OK;
}
rmw_ret_t rmw_get_gid_for_publisher(const rmw_publisher_t *publisher, rmw_gid_t *gid) {
  if (publisher == nullptr || gid == nullptr) return RMW_RET_INVALID_ARGUMENT;
  memset(gid, 0, sizeof(*gid));
  gid->implementation_identifier = kImpl;
  const uint64_t v = static_cast<DrmPublisher *>(publisher->data)->gid;
  memcpy(gid->data, &v, sizeof(v));
  return RMW_RET_OK;
}

rmw_ret_t rmw_get_gid_for_client(const rmw_client_t *client, rmw_gid_t *gid) {
  if (client == nullptr || gid == nullptr) return RMW_RET_INVALID_ARGUMENT;
  memset(gid, 0, sizeof(*gid));
  gid->implementation_identifier = kImpl;
  return RMW_RET_OK;
}

rmw_ret_t rmw_compare_gids_equal(const rmw_gid_t *gid1, const rmw_gid_t *gid2, bool *result) {
  if (gid1 == nullptr || gid2 == nullptr || result == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *result = memcmp(gid1->data, gid2->data, sizeof(gid1->data)) == 0;
  return RMW_RET_OK;
}

bool rmw_feature_supported(rmw_feature_t feature) {
  (void)feature;
  return false;
}

rmw_ret_t rmw_set_log_severity(rmw_log_severity_t severity) {
  (void)severity;
  return RMW_RET_OK;
}

rmw_ret_t rmw_publisher_event_init(rmw_event_t *rmw_event, const rmw_publisher_t *publisher,
                                   rmw_event_type_t event_type) {
  (void)publisher;
  (void)event_type;
  if (rmw_event == nullptr) return RMW_RET_INVALID_ARGUMENT;
  memset(rmw_event, 0, sizeof(*rmw_event));
  rmw_event->implementation_identifier = kImpl;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_subscription_event_init(rmw_event_t *rmw_event,
                                      const rmw_subscription_t *subscription,
                                      rmw_event_type_t event_type) {
  (void)subscription;
  (void)event_type;
  if (rmw_event == nullptr) return RMW_RET_INVALID_ARGUMENT;
  memset(rmw_event, 0, sizeof(*rmw_event));
  rmw_event->implementation_identifier = kImpl;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_take_event(const rmw_event_t *event_handle, void *event_info, bool *taken) {
  (void)event_handle;
  (void)event_info;
  if (taken == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *taken = false;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_event_set_callback(rmw_event_t *event, rmw_event_callback_t callback,
                                 const void *user_data) {
  (void)event;
  (void)callback;
  (void)user_data;
  return RMW_RET_UNSUPPORTED;
}

bool rmw_event_type_is_supported(rmw_event_type_t event_type) {
  (void)event_type;
  return false;
}

rmw_ret_t rmw_get_node_names(const rmw_node_t *node, rcutils_string_array_t *node_names,
                             rcutils_string_array_t *node_namespaces) {
  if (node == nullptr || node_names == nullptr || node_namespaces == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  std::lock_guard<std::mutex> lk(nd->ctx->mu);
  rcutils_allocator_t alloc = rcutils_get_default_allocator();
  const size_t n = nd->ctx->nodes.size();
  if (rcutils_string_array_init(node_names, n, &alloc) != RCUTILS_RET_OK ||
      rcutils_string_array_init(node_namespaces, n, &alloc) != RCUTILS_RET_OK)
    return RMW_RET_ERROR;
  for (size_t i = 0; i < n; ++i) {
    node_names->data[i] = rcutils_strdup(nd->ctx->nodes[i]->name.c_str(), alloc);
    node_namespaces->data[i] = rcutils_strdup(nd->ctx->nodes[i]->ns.c_str(), alloc);
  }
  return RMW_RET_OK;
}

rmw_ret_t rmw_get_node_names_with_enclaves(const rmw_node_t *node,
                                           rcutils_string_array_t *node_names,
                                           rcutils_string_array_t *node_namespaces,
                                           rcutils_string_array_t *enclaves) {
  (void)enclaves;
  return rmw_get_node_names(node, node_names, node_namespaces);
}

rmw_ret_t rmw_get_topic_names_and_types(const rmw_node_t *node, rcutils_allocator_t *allocator,
                                        bool no_demangle,
                                        rmw_names_and_types_t *topic_names_and_types) {
  (void)no_demangle;
  if (node == nullptr || allocator == nullptr || topic_names_and_types == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  std::vector<std::pair<std::string, std::string>> items = nd->ctx->declared_topics;
  {
    std::lock_guard<std::mutex> lk(nd->ctx->mu);
    for (const auto &e : nd->ctx->entities) {
      if (e.kind != 0 && e.kind != 1) continue;
      bool found = false;
      for (auto &i : items) {
        if (i.first == e.name) {
          if (e.type != "ros2/msg") i.second = e.type;
          found = true;
          break;
        }
      }
      if (!found) items.emplace_back(e.name, e.type);
    }
  }
  fill_names_and_types(topic_names_and_types, items, allocator);
  return RMW_RET_OK;
}
rmw_ret_t rmw_get_service_names_and_types(const rmw_node_t *node, rcutils_allocator_t *allocator,
                                          rmw_names_and_types_t *service_names_and_types) {
  if (node == nullptr || allocator == nullptr || service_names_and_types == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  std::vector<std::pair<std::string, std::string>> items = nd->ctx->declared_services;
  fill_names_and_types(service_names_and_types, items, allocator);
  return RMW_RET_OK;
}
rmw_ret_t rmw_get_publisher_names_and_types_by_node(const rmw_node_t *node,
                                                    rcutils_allocator_t *allocator,
                                                    const char *node_name,
                                                    const char *node_namespace,
                                                    bool no_demangle,
                                                    rmw_names_and_types_t *out) {
  (void)no_demangle;
  if (node == nullptr || allocator == nullptr || out == nullptr) return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  std::vector<std::pair<std::string, std::string>> items;
  {
    std::lock_guard<std::mutex> lk(nd->ctx->mu);
    for (const auto &e : nd->ctx->entities) {
      if (e.kind != 0) continue;
      if (node_name != nullptr && e.node_name != node_name) continue;
      if (node_namespace != nullptr && e.ns != node_namespace) continue;
      items.emplace_back(e.name, e.type);
    }
  }
  fill_names_and_types(out, items, allocator);
  return RMW_RET_OK;
}

rmw_ret_t rmw_get_subscriber_names_and_types_by_node(const rmw_node_t *node,
                                                     rcutils_allocator_t *allocator,
                                                     const char *node_name,
                                                     const char *node_namespace,
                                                     bool no_demangle,
                                                     rmw_names_and_types_t *out) {
  (void)no_demangle;
  if (node == nullptr || allocator == nullptr || out == nullptr) return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  std::vector<std::pair<std::string, std::string>> items;
  {
    std::lock_guard<std::mutex> lk(nd->ctx->mu);
    for (const auto &e : nd->ctx->entities) {
      if (e.kind != 1) continue;
      if (node_name != nullptr && e.node_name != node_name) continue;
      if (node_namespace != nullptr && e.ns != node_namespace) continue;
      items.emplace_back(e.name, e.type);
    }
  }
  fill_names_and_types(out, items, allocator);
  return RMW_RET_OK;
}
rmw_ret_t rmw_get_service_names_and_types_by_node(const rmw_node_t *node,
                                                  rcutils_allocator_t *allocator,
                                                  const char *node_name,
                                                  const char *node_namespace,
                                                  rmw_names_and_types_t *out) {
  (void)node;
  (void)node_name;
  (void)node_namespace;
  if (allocator == nullptr || out == nullptr) return RMW_RET_INVALID_ARGUMENT;
  fill_names_and_types(out, {}, allocator);
  return RMW_RET_OK;
}

rmw_ret_t rmw_get_client_names_and_types_by_node(const rmw_node_t *node,
                                                 rcutils_allocator_t *allocator,
                                                 const char *node_name,
                                                 const char *node_namespace,
                                                 rmw_names_and_types_t *out) {
  return rmw_get_service_names_and_types_by_node(node, allocator, node_name, node_namespace,
                                                 out);
}

rmw_ret_t rmw_count_publishers(const rmw_node_t *node, const char *topic_name, size_t *count) {
  if (node == nullptr || topic_name == nullptr || count == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  std::lock_guard<std::mutex> lk(nd->ctx->mu);
  *count = 0;
  for (const auto &e : nd->ctx->entities)
    if (e.kind == 0 && e.name == topic_name) ++*count;
  if (*count == 0)
    for (const auto &e : nd->ctx->declared_topics)
      if (e.first == topic_name) { *count = 1; break; }
  return RMW_RET_OK;
}

rmw_ret_t rmw_count_subscribers(const rmw_node_t *node, const char *topic_name, size_t *count) {
  if (node == nullptr || topic_name == nullptr || count == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  std::lock_guard<std::mutex> lk(nd->ctx->mu);
  *count = 0;
  for (const auto &e : nd->ctx->entities)
    if (e.kind == 1 && e.name == topic_name) ++*count;
  if (*count == 0)
    for (const auto &e : nd->ctx->declared_topics)
      if (e.first == topic_name) { *count = 1; break; }
  return RMW_RET_OK;
}

rmw_ret_t rmw_count_clients(const rmw_node_t *node, const char *service_name, size_t *count) {
  if (node == nullptr || service_name == nullptr || count == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  std::lock_guard<std::mutex> lk(nd->ctx->mu);
  *count = 0;
  for (const auto &e : nd->ctx->entities)
    if (e.kind == 3 && e.name == service_name) ++*count;
  if (*count == 0)
    for (const auto &e : nd->ctx->declared_services)
      if (e.first == service_name) { *count = 1; break; }
  return RMW_RET_OK;
}

rmw_ret_t rmw_count_services(const rmw_node_t *node, const char *service_name, size_t *count) {
  if (node == nullptr || service_name == nullptr || count == nullptr)
    return RMW_RET_INVALID_ARGUMENT;
  auto *nd = static_cast<DrmNodeData *>(node->data);
  std::lock_guard<std::mutex> lk(nd->ctx->mu);
  *count = 0;
  for (const auto &e : nd->ctx->entities)
    if (e.kind == 2 && e.name == service_name) ++*count;
  if (*count == 0)
    for (const auto &e : nd->ctx->declared_services)
      if (e.first == service_name) { *count = 1; break; }
  return RMW_RET_OK;
}

rmw_ret_t rmw_get_publishers_info_by_topic(const rmw_node_t *node,
                                           rcutils_allocator_t *allocator,
                                           const char *topic_name, bool no_mangle,
                                           rmw_topic_endpoint_info_array_t *publishers_info) {
  (void)node;
  (void)allocator;
  (void)topic_name;
  (void)no_mangle;
  if (publishers_info == nullptr) return RMW_RET_INVALID_ARGUMENT;
  publishers_info->size = 0;
  publishers_info->info_array = nullptr;
  return RMW_RET_OK;
}

rmw_ret_t rmw_get_subscriptions_info_by_topic(
    const rmw_node_t *node, rcutils_allocator_t *allocator, const char *topic_name,
    bool no_mangle, rmw_topic_endpoint_info_array_t *subscriptions_info) {
  return rmw_get_publishers_info_by_topic(node, allocator, topic_name, no_mangle,
                                          subscriptions_info);
}

rmw_ret_t rmw_client_request_publisher_get_actual_qos(const rmw_client_t *client,
                                                       rmw_qos_profile_t *qos) {
  (void)client;
  if (qos == nullptr) return RMW_RET_INVALID_ARGUMENT;
  rmw_qos_profile_t q{};
  q.reliability = RMW_QOS_POLICY_RELIABILITY_RELIABLE;
  q.durability = RMW_QOS_POLICY_DURABILITY_VOLATILE;
  q.history = RMW_QOS_POLICY_HISTORY_KEEP_LAST;
  q.depth = 10;
  *qos = q;
  return RMW_RET_OK;
}

rmw_ret_t rmw_client_response_subscription_get_actual_qos(const rmw_client_t *client,
                                                          rmw_qos_profile_t *qos) {
  return rmw_client_request_publisher_get_actual_qos(client, qos);
}

rmw_ret_t rmw_service_request_subscription_get_actual_qos(const rmw_service_t *service,
                                                          rmw_qos_profile_t *qos) {
  (void)service;
  if (qos == nullptr) return RMW_RET_INVALID_ARGUMENT;
  rmw_qos_profile_t q{};
  q.reliability = RMW_QOS_POLICY_RELIABILITY_RELIABLE;
  q.durability = RMW_QOS_POLICY_DURABILITY_VOLATILE;
  q.history = RMW_QOS_POLICY_HISTORY_KEEP_LAST;
  q.depth = 10;
  *qos = q;
  return RMW_RET_OK;
}

rmw_ret_t rmw_service_response_publisher_get_actual_qos(const rmw_service_t *service,
                                                        rmw_qos_profile_t *qos) {
  return rmw_service_request_subscription_get_actual_qos(service, qos);
}

rmw_ret_t rmw_take_dynamic_message(const rmw_subscription_t *subscription,
                                   rosidl_dynamic_typesupport_dynamic_data_t *dynamic_message,
                                   bool *taken,
                                   rmw_subscription_allocation_t *allocation) {
  (void)subscription;
  (void)dynamic_message;
  (void)allocation;
  if (taken == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *taken = false;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_take_dynamic_message_with_info(
    const rmw_subscription_t *subscription,
    rosidl_dynamic_typesupport_dynamic_data_t *dynamic_message, bool *taken,
    rmw_message_info_t *message_info, rmw_subscription_allocation_t *allocation) {
  (void)message_info;
  return rmw_take_dynamic_message(subscription, dynamic_message, taken, allocation);
}

rmw_ret_t rmw_serialization_support_init(
    const char *serialization_lib_name, rcutils_allocator_t *allocator,
    rosidl_dynamic_typesupport_serialization_support_t *serialization_support) {
  (void)serialization_lib_name;
  (void)allocator;
  (void)serialization_support;
  return RMW_RET_UNSUPPORTED;
}

rmw_ret_t rmw_qos_profile_check_compatible(const rmw_qos_profile_t publisher_profile,
                                           const rmw_qos_profile_t subscription_profile,
                                           rmw_qos_compatibility_type_t *compatibility,
                                           char *reason, size_t reason_size) {
  (void)publisher_profile;
  (void)subscription_profile;
  if (compatibility == nullptr) return RMW_RET_INVALID_ARGUMENT;
  *compatibility = RMW_QOS_COMPATIBILITY_OK;
  if (reason != nullptr && reason_size > 0) reason[0] = 0;
  return RMW_RET_OK;
}

}  // extern "C"
