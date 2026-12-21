// DRM <-> ROS 2 bridge (Phase 3 MVP, docs/architecture.md §External Middleware
// Bridges).
//
// One process, two sides:
//   - DRM side: the public attached C ABI (drm_attached_*), attaching to the
//     segment the generated deployment configuration names.
//   - ROS 2 side: rclcpp generic publisher/subscription, which carry serialized
//     messages without a compile-time message type.
//
// Every connection parameter comes from the generated deployment.json: this
// process hand-builds no identity, no hash, no capacity.
//
// REQ: REQ-TOOL-083, REQ-CORE-107, REQ-CORE-088, REQ-BRIDGE-001.
#include <rclcpp/create_generic_client.hpp>
#include <rclcpp/generic_publisher.hpp>
#include <rclcpp/generic_subscription.hpp>
#include <rclcpp/qos.hpp>
#include <rclcpp/rclcpp.hpp>
#include <rclcpp/serialized_message.hpp>
#include <rclcpp/typesupport_helpers.hpp>
#include <rclcpp_action/create_generic_client.hpp>
#include <rclcpp_action/generic_client.hpp>

#include <rcl/service.h>
#include <rcl_action/action_server.h>
#include <rcl_action/types.h>
#include <rmw/rmw.h>
#include <rcutils/allocator.h>
#include <rosidl_runtime_cpp/message_initialization.hpp>
#include <rosidl_typesupport_introspection_cpp/message_introspection.hpp>
#include <rosidl_typesupport_introspection_cpp/service_introspection.hpp>

#include <drm/drm.h>

#include <nlohmann/json.hpp>

#include <atomic>
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <fstream>
#include <iostream>
#include <map>
#include <array>
#include <deque>
#include <memory>
#include <sstream>
#include <string>
#include <thread>
#include <vector>

namespace {

// ---------------------------------------------------------------------------
// Generated deployment configuration (the only source of runtime identities).
// ---------------------------------------------------------------------------

struct TopicConnection {
    uint64_t slot = 0;
    std::string schema_hash;
    std::string layout_hash;
    uint64_t payload_capacity = 0;
    uint64_t slot_align = 0;
    uint64_t history_depth = 0;
    uint64_t pool_size = 0;
    std::string overflow;
};

struct DeploymentConfig {
    uint64_t format_version = 0;
    uint32_t abi_version = 0;
    std::string deployment_id;
    std::map<std::string, TopicConnection> topics;

    // Parses the artifact the toolchain emits with a real JSON parser: the shape is
    // ours to rely on, but hand-rolled scanning of it was the source of a real
    // defect (a topic block read as absent), so it is not repeated.
    static bool load(const std::string &path, DeploymentConfig *out) {
        std::ifstream in(path);
        if (!in) {
            std::cerr << "bridge: cannot read deployment config at " << path << "\n";
            return false;
        }
        nlohmann::json document;
        try {
            in >> document;
        } catch (const std::exception &e) {
            std::cerr << "bridge: deployment config is not valid JSON: " << e.what() << "\n";
            return false;
        }
        try {
            out->format_version = document.at("format_version").get<uint64_t>();
            out->abi_version = document.at("abi_version").get<uint32_t>();
            out->deployment_id = document.at("deployment_id").get<std::string>();
            for (const auto &[name, entry] : document.at("topics").items()) {
                TopicConnection connection;
                connection.slot = entry.at("slot").get<uint64_t>();
                connection.schema_hash = entry.at("schema_hash").get<std::string>();
                connection.layout_hash = entry.at("layout_hash").get<std::string>();
                connection.payload_capacity = entry.at("payload_capacity").get<uint64_t>();
                connection.slot_align = entry.at("slot_align").get<uint64_t>();
                connection.history_depth = entry.at("history_depth").get<uint64_t>();
                connection.pool_size = entry.at("pool_size").get<uint64_t>();
                connection.overflow = entry.at("overflow").get<std::string>();
                out->topics[name] = connection;
            }
        } catch (const std::exception &e) {
            std::cerr << "bridge: deployment config is missing a required field: " << e.what()
                      << "\n";
            return false;
        }
        if (out->format_version != 2) {
            std::cerr << "bridge: deployment config format_version " << out->format_version
                      << " is not understood (expected 2)\n";
            return false;
        }
        if (out->deployment_id.size() != 32) {
            std::cerr << "bridge: malformed deployment id\n";
            return false;
        }
        if (out->topics.empty()) {
            std::cerr << "bridge: deployment config declares no topics\n";
            return false;
        }
        return true;
    }
};

// ---------------------------------------------------------------------------
// One declared channel: a DRM topic <-> a ROS 2 topic, in one direction.
// ---------------------------------------------------------------------------

enum class Direction { ToDrm, ToRos };

struct Channel {
    std::string drm_topic;
    std::string ros_topic;
    std::string ros_type;
    Direction direction = Direction::ToDrm;
    TopicConnection connection;

    // Declared QoS (architecture §External Middleware Bridges: "QoS translation is
    // explicit"). A latched topic such as /tf_static must declare transient_local
    // or it will never see the retained sample.
    //
    // Reliability is direction-specific, because the two directions create
    // different ROS endpoints:
    //   ToDrm  -> a ROS *subscription* (consumes from a ROS publisher). Default
    //             BEST_EFFORT: a BEST_EFFORT subscription accepts both RELIABLE
    //             and BEST_EFFORT publishers, so it is never less compatible.
    //   ToRos  -> a ROS *publisher* (feeds ROS subscribers). Default RELIABLE:
    //             both RELIABLE and BEST_EFFORT subscribers accept it.
    // `best_effort_flag` / `reliable_flag` record an explicit mapping flag so the
    // startup report can distinguish "default" from "flag".
    bool transient_local = false;
    bool best_effort_flag = false;
    bool reliable_flag = false;

    // DRM side.
    drm_attached *attached = nullptr;
    std::vector<uint8_t> buffer;

    // ROS side.
    rclcpp::GenericPublisher::SharedPtr publisher;
    rclcpp::GenericSubscription::SharedPtr subscription;
};

/// Whether this channel's ROS endpoint ends up BEST_EFFORT.
///
/// Subscriptions (ToDrm) default to BEST_EFFORT; publishers (ToRos) default to
/// RELIABLE. An explicit flag overrides the direction default either way.
bool channel_is_best_effort(const Channel &channel) {
    if (channel.direction == Direction::ToDrm) {
        if (channel.reliable_flag)
            return false;
        if (channel.best_effort_flag)
            return true;
        // DDS latched delivery (TRANSIENT_LOCAL) is only meaningful over a
        // RELIABLE endpoint; a `;transient_local` subscription with the
        // subscription default (BEST_EFFORT) silently misses the retained
        // sample (e.g. `/tf_static`). Latched subscriptions default RELIABLE.
        return !channel.transient_local;
    }
    if (channel.best_effort_flag)
        return true;
    return false;
}

/// Human-readable provenance of the reliability choice, for the startup report.
std::string reliability_reason(const Channel &channel) {
    if (channel.direction == Direction::ToDrm) {
        if (channel.reliable_flag)
            return "flag `;reliable`";
        if (channel.best_effort_flag)
            return "flag `;best_effort`";
        if (channel.transient_local)
            return "default for a latched subscription";
        return "default for a subscription";
    }
    if (channel.best_effort_flag)
        return "flag `;best_effort`";
    if (channel.reliable_flag)
        return "flag `;reliable`";
    return "default for a publisher";
}

/// Builds the QoS a channel declared.
///
/// The same function serves both ROS endpoints; reliability is resolved
/// direction-aware by `channel_is_best_effort`.
rclcpp::QoS qos_for(const Channel &channel) {
    rclcpp::QoS qos(10);
    if (channel.transient_local) {
        qos.transient_local();
    } else {
        qos.durability_volatile();
    }
    if (channel_is_best_effort(channel)) {
        qos.best_effort();
    } else {
        qos.reliable();
    }
    return qos;
}

struct Bytes {
    std::vector<uint8_t> data;
};

// Parses `drm:<canonical>=ros:<name>@<type>` (to-DRM) or
// `ros:<name>@<type>=drm:<canonical>` (to-ROS). Undeclared topics are never
// bridged, so both endpoints must be named explicitly.
bool parse_mapping(const std::string &spec, Channel *out) {
    const size_t eq = spec.find('=');
    if (eq == std::string::npos)
        return false;
    const std::string left = spec.substr(0, eq);
    const std::string right = spec.substr(eq + 1);
    auto strip = [](const std::string &s, const std::string &prefix) {
        return s.rfind(prefix, 0) == 0 ? s.substr(prefix.size()) : std::string();
    };
    auto split_type = [](const std::string &s, std::string *name, std::string *type,
                         std::string *flags) {
        const size_t at = s.find('@');
        if (at == std::string::npos)
            return false;
        *name = s.substr(0, at);
        std::string rest = s.substr(at + 1);
        const size_t semi = rest.find(';');
        if (semi == std::string::npos) {
            *type = rest;
        } else {
            *type = rest.substr(0, semi);
            *flags = rest.substr(semi + 1);
        }
        return !name->empty() && !type->empty();
    };

    std::string drm_topic;
    std::string ros_part;
    std::string ros_name;
    std::string ros_type;
    std::string flags;
    if (!(drm_topic = strip(left, "drm:")).empty()) {
        out->direction = Direction::ToDrm;
        ros_part = strip(right, "ros:");
        if (ros_part.empty() || !split_type(ros_part, &ros_name, &ros_type, &flags))
            return false;
    } else if (!(ros_part = strip(left, "ros:")).empty()) {
        out->direction = Direction::ToRos;
        drm_topic = strip(right, "drm:");
        if (drm_topic.empty() || !split_type(ros_part, &ros_name, &ros_type, &flags))
            return false;
    } else {
        return false;
    }
    // Flags: `transient_local` (latched publishers such as /tf_static),
    // `best_effort` and `reliable`. Anything else is a configuration error, never
    // silently ignored.
    size_t start = 0;
    while (start <= flags.size() && !flags.empty()) {
        const size_t end = flags.find(';', start);
        const std::string flag =
            flags.substr(start, end == std::string::npos ? std::string::npos : end - start);
        if (!flag.empty()) {
            if (flag == "transient_local") {
                out->transient_local = true;
            } else if (flag == "best_effort") {
                out->best_effort_flag = true;
            } else if (flag == "reliable") {
                out->reliable_flag = true;
            } else if (flag != "volatile") {
                std::cerr << "bridge: unknown QoS flag `" << flag << "`\n";
                return false;
            }
        }
        if (end == std::string::npos)
            break;
        start = end + 1;
    }
    // Contradictory reliability flags are a configuration error, not a coin flip.
    if (out->best_effort_flag && out->reliable_flag) {
        std::cerr << "bridge: QoS flags `best_effort` and `reliable` are mutually exclusive\n";
        return false;
    }
    out->drm_topic = drm_topic;
    out->ros_topic = ros_name;
    out->ros_type = ros_type;
    return true;
}

// hex helpers: deployment.json carries digests as lowercase hex; the C ABI takes
// raw 16-byte arrays.
bool unhex(const std::string &hex, uint8_t out[16]) {
    if (hex.size() != 32)
        return false;
    for (size_t i = 0; i < 16; ++i) {
        const std::string byte = hex.substr(i * 2, 2);
        char *end = nullptr;
        const long value = std::strtol(byte.c_str(), &end, 16);
        if (end == nullptr || *end != '\0')
            return false;
        out[i] = static_cast<uint8_t>(value);
    }
    return true;
}

drm_status open_channel(Channel *channel, const std::string &segment, const std::string &lock_dir,
                        uint8_t mode, const std::string &deployment_id) {
    uint8_t schema[16];
    uint8_t layout[16];
    if (!unhex(channel->connection.schema_hash, schema) ||
        !unhex(channel->connection.layout_hash, layout)) {
        std::cerr << "bridge: " << channel->drm_topic << ": malformed contract digest\n";
        return DRM_ERR_INVALID_DATA;
    }
    const uint8_t overflow = channel->connection.overflow == "reject" ? 1 : 0;
    // Consumers never create a segment: until the publisher has created it, attach
    // is NOT_FOUND. A bridge process normally starts before or alongside the
    // publisher, so a bounded wait is part of starting up, not an error
    // (shm-backend.md I2; architecture §Segment Creation and Writer Authority).
    // Publishers are single-writer: a losing start is PERMISSION and is fatal.
    const bool waiting = mode == DRM_ATTACHED_CONSUMER;
    const int attempts = waiting ? 250 : 1;
    drm_status status = DRM_ERR_NOT_FOUND;
    for (int attempt = 0; attempt < attempts; ++attempt) {
        // The deployment's own slot alignment, not the ABI's fixed default: the
        // stride is part of the segment layout, so a bridge that assumed 8 would
        // create (or fail to validate) a segment the deployment never declared.
        status = drm_attached_open_aligned(
            segment.c_str(), channel->drm_topic.c_str(), lock_dir.c_str(), schema, layout,
            static_cast<uint32_t>(channel->connection.slot), channel->connection.payload_capacity,
            channel->connection.history_depth, channel->connection.pool_size, overflow, mode,
            /*timeout_ms=*/5000, channel->connection.slot_align, &channel->attached);
        if (status != DRM_ERR_NOT_FOUND)
            break;
        std::this_thread::sleep_for(std::chrono::milliseconds(20));
    }
    (void)deployment_id;
    if (status != DRM_OK) {
        std::cerr << "bridge: " << channel->drm_topic << ": drm_attached_open -> " << status
                  << (status == DRM_ERR_NOT_FOUND ? " (no publisher has created this segment yet)"
                                                  : "")
                  << "\n";
        return status;
    }
    channel->buffer.resize(channel->connection.payload_capacity);
    return DRM_OK;
}

// Builds the DRM segment name the runtime derives: /drm.<deployment-id>.<slot>.
std::string segment_name(const std::string &deployment_id, uint64_t slot) {
    char slot_hex[17];
    std::snprintf(slot_hex, sizeof(slot_hex), "%016llx", static_cast<unsigned long long>(slot));
    return "/drm." + deployment_id + "." + slot_hex;
}

// ---------------------------------------------------------------------------
// Service bridge: DRM RPC server (drm_rpc_server_*) <-> ROS 2 service client
// (rclcpp::GenericClient). DRM payloads are CDR service request/response bytes,
// the same serialized representation topic mappings carry.
// ---------------------------------------------------------------------------

struct ServiceChannel {
    std::string drm_request;
    std::string drm_cancel;
    std::string drm_event;
    std::string ros_service;
    std::string ros_type;
    uint32_t client_id = 0;

    std::string segment[3];
    uint8_t schema[3][16] = {};
    uint8_t layout[3][16] = {};
    drm_rpc_topic_config cfg[3] = {};
    drm_rpc_server *server = nullptr;
    std::unique_ptr<struct ServiceBridge> bridge;
};

// Parses `rpc:ros:<service>@<type>=drm:<req>,<cancel>,<event>[;client=N]`.
bool parse_service_mapping(const std::string &spec, ServiceChannel *out) {
    if (spec.rfind("rpc:", 0) != 0)
        return false;
    const std::string body = spec.substr(4);
    const size_t eq = body.find('=');
    if (eq == std::string::npos)
        return false;
    const std::string left = body.substr(0, eq);
    std::string right = body.substr(eq + 1);
    auto strip = [](const std::string &s, const std::string &prefix) {
        return s.rfind(prefix, 0) == 0 ? s.substr(prefix.size()) : std::string();
    };
    const std::string ros_part = strip(left, "ros:");
    const std::string drm_part = strip(right, "drm:");
    if (ros_part.empty() || drm_part.empty())
        return false;
    const size_t at = ros_part.find('@');
    if (at == std::string::npos)
        return false;
    out->ros_service = ros_part.substr(0, at);
    out->ros_type = ros_part.substr(at + 1);
    // Optional `;client=N` on the DRM side.
    uint32_t client = 0;
    const size_t semi = drm_part.find(';');
    std::string topics = drm_part;
    if (semi != std::string::npos) {
        topics = drm_part.substr(0, semi);
        const std::string flags = drm_part.substr(semi + 1);
        const size_t eqf = flags.find('=');
        if (eqf == std::string::npos || flags.substr(0, eqf) != "client")
            return false;
        client = static_cast<uint32_t>(std::strtoul(flags.substr(eqf + 1).c_str(), nullptr, 10));
    }
    std::vector<std::string> parts;
    size_t start = 0;
    while (start <= topics.size()) {
        const size_t comma = topics.find(',', start);
        parts.push_back(topics.substr(start, comma == std::string::npos ? std::string::npos
                                                                       : comma - start));
        if (comma == std::string::npos)
            break;
        start = comma + 1;
    }
    if (parts.size() != 3 || parts[0].empty() || parts[1].empty() || parts[2].empty() ||
        out->ros_service.empty() || out->ros_type.empty())
        return false;
    out->drm_request = parts[0];
    out->drm_cancel = parts[1];
    out->drm_event = parts[2];
    out->client_id = client;
    return true;
}

struct ServiceBridge {
    rclcpp::Node::SharedPtr node;
    rclcpp::GenericClient::SharedPtr client;
    std::shared_ptr<rcpputils::SharedLibrary> cpp_lib;
    std::shared_ptr<rcpputils::SharedLibrary> intro_lib;
    const rosidl_message_type_support_t *request_ts = nullptr;
    const rosidl_message_type_support_t *response_ts = nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *request_members = nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *response_members = nullptr;
    uint64_t timeout_ms = 2000;

    bool init(const rclcpp::Node::SharedPtr &n, const std::string &service,
              const std::string &type) {
        node = n;
        try {
            cpp_lib = rclcpp::get_typesupport_library(type, "rosidl_typesupport_cpp");
            const auto *svc_cpp =
                rclcpp::get_service_typesupport_handle(type, "rosidl_typesupport_cpp", *cpp_lib);
            request_ts = svc_cpp->request_typesupport;
            response_ts = svc_cpp->response_typesupport;
            intro_lib =
                rclcpp::get_typesupport_library(type, "rosidl_typesupport_introspection_cpp");
            const auto *svc_intro = rclcpp::get_service_typesupport_handle(
                type, "rosidl_typesupport_introspection_cpp", *intro_lib);
            const auto *members =
                static_cast<const rosidl_typesupport_introspection_cpp::ServiceMembers *>(
                    svc_intro->data);
            request_members = members->request_members_;
            response_members = members->response_members_;
            client = rclcpp::create_generic_client(node, service, type);
        } catch (const std::exception &e) {
            std::cerr << "bridge: service " << service << " @ " << type << ": " << e.what()
                      << "\n";
            return false;
        }
        return request_ts != nullptr && response_ts != nullptr && request_members != nullptr &&
               response_members != nullptr && client != nullptr;
    }

    drm_status call(const uint8_t *req, size_t req_len, uint8_t *resp, size_t cap,
                    size_t *out_len) {
        void *req_msg = ::operator new(request_members->size_of_);
        request_members->init_function(req_msg, rosidl_runtime_cpp::MessageInitialization::ALL);
        rmw_serialized_message_t in = rmw_get_zero_initialized_serialized_message();
        in.buffer = const_cast<uint8_t *>(req);
        in.buffer_length = req_len;
        in.buffer_capacity = req_len;
        auto cleanup_req = [&]() {
            request_members->fini_function(req_msg);
            ::operator delete(req_msg);
        };
        const rmw_ret_t dr = rmw_deserialize(&in, request_ts, req_msg);
        if (dr != RMW_RET_OK) {
            std::cerr << "bridge: service rmw_deserialize -> " << dr << " (id="
                      << (request_ts && request_ts->typesupport_identifier
                              ? request_ts->typesupport_identifier
                              : "null")
                      << ")\n";
            cleanup_req();
            return DRM_ERR_INVALID_DATA;
        }
        auto future = client->async_send_request(req_msg);
        const auto rc = rclcpp::spin_until_future_complete(
            node, future, std::chrono::milliseconds(timeout_ms));
        if (rc != rclcpp::FutureReturnCode::SUCCESS) {
            client->remove_pending_request(future.request_id);
            cleanup_req();
            return rc == rclcpp::FutureReturnCode::TIMEOUT ? DRM_ERR_RETRY : DRM_ERR_INVALID_DATA;
        }
        auto response = future.get();
        cleanup_req();
        if (!response) {
            return DRM_ERR_INVALID_DATA;
        }
        rmw_serialized_message_t out = rmw_get_zero_initialized_serialized_message();
        rcutils_allocator_t alloc = rcutils_get_default_allocator();
        if (rmw_serialized_message_init(&out, 0, &alloc) != RMW_RET_OK) {
            return DRM_ERR_INVALID_DATA;
        }
        const rmw_ret_t sr = rmw_serialize(response.get(), response_ts, &out);
        if (sr != RMW_RET_OK) {
            std::cerr << "bridge: service rmw_serialize -> " << sr << "\n";
            return DRM_ERR_INVALID_DATA;
        }
        drm_status status = DRM_OK;
        if (out.buffer_length > cap) {
            *out_len = out.buffer_length;
            status = DRM_ERR_INVALID_ARG;
        } else {
            if (out.buffer_length > 0)
                std::memcpy(resp, out.buffer, out.buffer_length);
            *out_len = out.buffer_length;
        }
        rmw_serialized_message_fini(&out);
        return status;
    }
};

extern "C" drm_status service_handler(void *user, const uint8_t *req, size_t req_len,
                                      uint8_t *resp, size_t resp_cap, size_t *out_len) {
    auto *bridge = static_cast<ServiceBridge *>(user);
    try {
        return bridge->call(req, req_len, resp, resp_cap, out_len);
    } catch (const std::exception &e) {
        std::cerr << "bridge: service call failed: " << e.what() << "\n";
        return DRM_ERR_INVALID_DATA;
    } catch (...) {
        std::cerr << "bridge: service call failed: unknown error\n";
        return DRM_ERR_INVALID_DATA;
    }
}

struct RosServiceChannel {
    std::string drm_request;
    std::string drm_cancel;
    std::string drm_event;
    std::string ros_service;
    std::string ros_type;
    uint32_t client_id = 0;

    std::string segment[3];
    uint8_t schema[3][16] = {};
    uint8_t layout[3][16] = {};
    drm_rpc_topic_config cfg[3] = {};
    drm_rpc_client *client = nullptr;

    std::shared_ptr<rcpputils::SharedLibrary> cpp_lib;
    std::shared_ptr<rcpputils::SharedLibrary> intro_lib;
    const rosidl_message_type_support_t *request_ts = nullptr;
    const rosidl_message_type_support_t *response_ts = nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *request_members = nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *response_members = nullptr;
    rclcpp::Node::SharedPtr node_owner;
    rcl_node_t *node_handle = nullptr;
    rcl_service_t service = rcl_get_zero_initialized_service();
    bool service_inited = false;
    uint64_t timeout_ms = 2000;

    bool init_ros(const rclcpp::Node::SharedPtr &node, const std::string &type,
                  const std::string &name) {
        try {
            cpp_lib = rclcpp::get_typesupport_library(type, "rosidl_typesupport_cpp");
            const auto *svc_cpp =
                rclcpp::get_service_typesupport_handle(type, "rosidl_typesupport_cpp", *cpp_lib);
            request_ts = svc_cpp->request_typesupport;
            response_ts = svc_cpp->response_typesupport;
            intro_lib =
                rclcpp::get_typesupport_library(type, "rosidl_typesupport_introspection_cpp");
            const auto *svc_intro = rclcpp::get_service_typesupport_handle(
                type, "rosidl_typesupport_introspection_cpp", *intro_lib);
            const auto *members =
                static_cast<const rosidl_typesupport_introspection_cpp::ServiceMembers *>(
                    svc_intro->data);
            request_members = members->request_members_;
            response_members = members->response_members_;
            node_owner = node;
            node_handle = node->get_node_base_interface()->get_rcl_node_handle();
            rcl_service_options_t opts = rcl_service_get_default_options();
            const rcl_ret_t rc = rcl_service_init(&service, node_handle, svc_cpp, name.c_str(),
                                                  &opts);
            if (rc != RCL_RET_OK) {
                std::cerr << "bridge: rcl_service_init(" << name << ") -> " << rc << "\n";
                return false;
            }
            service_inited = true;
        } catch (const std::exception &e) {
            std::cerr << "bridge: ROS service " << name << " @ " << type << ": " << e.what()
                      << "\n";
            return false;
        }
        return request_ts != nullptr && response_ts != nullptr && request_members != nullptr &&
               response_members != nullptr;
    }

    void fini_ros() {
        if (service_inited && node_handle != nullptr) {
            const rcl_ret_t rc = rcl_service_fini(&service, node_handle);
            (void)rc;
            service_inited = false;
        }
    }

    drm_status step(uint64_t now_ns) {
        void *req_msg = ::operator new(request_members->size_of_);
        request_members->init_function(req_msg, rosidl_runtime_cpp::MessageInitialization::ALL);
        auto cleanup_req = [&]() {
            request_members->fini_function(req_msg);
            ::operator delete(req_msg);
        };
        rmw_request_id_t header{};
        const rcl_ret_t take = rcl_take_request(&service, &header, req_msg);
        if (take != RCL_RET_OK) {
            cleanup_req();
            return DRM_ERR_NO_SAMPLE;
        }
        rcutils_allocator_t alloc = rcutils_get_default_allocator();
        rmw_serialized_message_t in = rmw_get_zero_initialized_serialized_message();
        if (rmw_serialized_message_init(&in, 0, &alloc) != RMW_RET_OK) {
            cleanup_req();
            return DRM_ERR_INVALID_DATA;
        }
        if (rmw_serialize(req_msg, request_ts, &in) != RMW_RET_OK) {
            rmw_serialized_message_fini(&in);
            cleanup_req();
            return DRM_ERR_INVALID_DATA;
        }
        cleanup_req();
        std::vector<uint8_t> resp(static_cast<size_t>(cfg[2].sample_max));
        size_t out_len = 0;
        const drm_status call =
            drm_rpc_call(client, nullptr, in.buffer, in.buffer_length, resp.data(), resp.size(),
                         &out_len, timeout_ms * 1000000ULL, now_ns, 200000);
        rmw_serialized_message_fini(&in);
        if (call != DRM_OK) {
            std::cerr << "bridge: ROS service " << ros_service
                      << ": DRM RPC call failed -> " << call << "\n";
            return call;
        }
        void *resp_msg = ::operator new(response_members->size_of_);
        response_members->init_function(resp_msg, rosidl_runtime_cpp::MessageInitialization::ALL);
        rmw_serialized_message_t out = rmw_get_zero_initialized_serialized_message();
        out.buffer = resp.data();
        out.buffer_length = out_len;
        out.buffer_capacity = out_len;
        const rmw_ret_t dr = rmw_deserialize(&out, response_ts, resp_msg);
        if (dr != RMW_RET_OK) {
            std::cerr << "bridge: ROS service " << ros_service
                      << ": rmw_deserialize(response) -> " << dr << "\n";
            response_members->fini_function(resp_msg);
            ::operator delete(resp_msg);
            return DRM_ERR_INVALID_DATA;
        }
        const rcl_ret_t sent = rcl_send_response(&service, &header, resp_msg);
        response_members->fini_function(resp_msg);
        ::operator delete(resp_msg);
        if (sent != RCL_RET_OK) {
            std::cerr << "bridge: ROS service " << ros_service
                      << ": rcl_send_response -> " << sent << "\n";
            return DRM_ERR_INVALID_DATA;
        }
        return DRM_OK;
    }
};

// ---------------------------------------------------------------------------
// Action bridge: DRM RPC action server (drm_rpc_server_open_action) <->
// ROS 2 action server (rclcpp_action::GenericClient). The DRM goal CDR becomes
// the ROS Goal message; the ROS Result is serialized back as the terminal
// payload. Feedback is not forwarded yet.
// ---------------------------------------------------------------------------

struct ActionChannel {
    std::string drm_request;
    std::string drm_cancel;
    std::string drm_event;
    std::string ros_action;
    std::string ros_type;
    uint32_t client_id = 0;

    std::string segment[3];
    uint8_t schema[3][16] = {};
    uint8_t layout[3][16] = {};
    drm_rpc_topic_config cfg[3] = {};
    drm_rpc_server *server = nullptr;
    std::unique_ptr<struct ActionBridge> bridge;
};

struct ActionBridge {
    using GoalUUID = std::array<uint8_t, 16>;
    struct Pending {
        rclcpp_action::GenericClientGoalHandle::SharedPtr handle;
        GoalUUID goal_id{};
        std::shared_future<rclcpp_action::GenericClientGoalHandle::WrappedResult> result;
    };
    rclcpp::Node::SharedPtr node;
    rclcpp_action::GenericClient::SharedPtr client;
    std::shared_ptr<rcpputils::SharedLibrary> cpp_lib;
    std::shared_ptr<rcpputils::SharedLibrary> intro_lib;
    const rosidl_message_type_support_t *goal_ts = nullptr;
    const rosidl_message_type_support_t *result_ts = nullptr;
    const rosidl_message_type_support_t *feedback_ts = nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *goal_members = nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *result_members = nullptr;
    std::map<uint64_t, Pending> pending;
    std::map<GoalUUID, std::deque<std::vector<uint8_t>>> feedback_by_goal;
    uint64_t next_id = 1;
    uint64_t active_id = 0;
    bool has_active = false;
    uint64_t timeout_ms = 10000;

    static const rosidl_message_type_support_t *load_ts(
        const std::string &lib_type, const std::string &symbol,
        const std::string &identifier, const std::shared_ptr<rcpputils::SharedLibrary> &lib) {
        (void)lib_type;
        (void)identifier;
        using GetFn = const rosidl_message_type_support_t *(*)();
        auto *fn = reinterpret_cast<GetFn>(lib->get_symbol(symbol));
        return fn();
    }

    bool init(const rclcpp::Node::SharedPtr &n, const std::string &action,
              const std::string &type) {
        node = n;
        try {
            const auto [pkg, middle, name] = rclcpp::extract_type_identifier(type);
            const std::string mod = middle.empty() ? "action" : middle;
            const std::string prefix = pkg + "__" + mod + "__" + name;
            cpp_lib = rclcpp::get_typesupport_library(type, "rosidl_typesupport_cpp");
            goal_ts = load_ts(
                type, "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix + "_Goal",
                "rosidl_typesupport_cpp", cpp_lib);
            result_ts = load_ts(
                type,
                "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix + "_Result",
                "rosidl_typesupport_cpp", cpp_lib);
            feedback_ts = load_ts(
                type,
                "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix + "_Feedback",
                "rosidl_typesupport_cpp", cpp_lib);
            intro_lib = rclcpp::get_typesupport_library(type, "rosidl_typesupport_introspection_cpp");
            const auto *goal_intro = load_ts(
                type,
                "rosidl_typesupport_introspection_cpp__get_message_type_support_handle__" + prefix +
                    "_Goal",
                "rosidl_typesupport_introspection_cpp", intro_lib);
            const auto *result_intro = load_ts(
                type,
                "rosidl_typesupport_introspection_cpp__get_message_type_support_handle__" + prefix +
                    "_Result",
                "rosidl_typesupport_introspection_cpp", intro_lib);
            goal_members =
                static_cast<const rosidl_typesupport_introspection_cpp::MessageMembers *>(
                    goal_intro->data);
            result_members =
                static_cast<const rosidl_typesupport_introspection_cpp::MessageMembers *>(
                    result_intro->data);
            client = rclcpp_action::create_generic_client(node, action, type);
        } catch (const std::exception &e) {
            std::cerr << "bridge: action " << action << " @ " << type << ": " << e.what()
                      << "\n";
            return false;
        }
        return client != nullptr && goal_ts != nullptr && result_ts != nullptr &&
               feedback_ts != nullptr && goal_members != nullptr && result_members != nullptr;
    }

    drm_status phase(uint32_t index, uint8_t *state, size_t *state_len, size_t cap) {
        if (index == 0) {
            void *goal_msg = ::operator new(goal_members->size_of_);
            goal_members->init_function(goal_msg, rosidl_runtime_cpp::MessageInitialization::ALL);
            rmw_serialized_message_t in = rmw_get_zero_initialized_serialized_message();
            in.buffer = state;
            in.buffer_length = *state_len;
            in.buffer_capacity = *state_len;
            const rmw_ret_t dr = rmw_deserialize(&in, goal_ts, goal_msg);
            if (dr != RMW_RET_OK) {
                std::cerr << "bridge: action goal rmw_deserialize -> " << dr << "\n";
                goal_members->fini_function(goal_msg);
                ::operator delete(goal_msg);
                return DRM_ERR_INVALID_DATA;
            }
            rclcpp_action::GenericClient::SendGoalOptions options;
            options.feedback_callback =
                [this](rclcpp_action::GenericClientGoalHandle::SharedPtr h, const void *fb) {
                    if (h == nullptr || fb == nullptr || feedback_ts == nullptr)
                        return;
                    rcutils_allocator_t a = rcutils_get_default_allocator();
                    rmw_serialized_message_t sm = rmw_get_zero_initialized_serialized_message();
                    if (rmw_serialized_message_init(&sm, 0, &a) != RMW_RET_OK)
                        return;
                    if (rmw_serialize(fb, feedback_ts, &sm) == RMW_RET_OK) {
                        std::vector<uint8_t> bytes(sm.buffer, sm.buffer + sm.buffer_length);
                        feedback_by_goal[h->get_goal_id()].push_back(std::move(bytes));
                    }
                    rmw_serialized_message_fini(&sm);
                };
            auto future = client->async_send_goal(goal_msg, goal_members->size_of_, options);
            goal_members->fini_function(goal_msg);
            ::operator delete(goal_msg);
            const auto rc = rclcpp::spin_until_future_complete(
                node, future, std::chrono::milliseconds(timeout_ms));
            if (rc != rclcpp::FutureReturnCode::SUCCESS) {
                return rc == rclcpp::FutureReturnCode::TIMEOUT ? DRM_ERR_RETRY
                                                               : DRM_ERR_INVALID_DATA;
            }
            auto handle = future.get();
            if (!handle) {
                return DRM_ERR_INVALID_DATA;
            }
            if (has_active) {
                client->stop_callbacks(handle);
                return DRM_ERR_BUSY;
            }
            const uint64_t id = next_id++;
            Pending p;
            p.handle = handle;
            p.goal_id = handle->get_goal_id();
            p.result = client->async_get_result(handle, nullptr);
            pending.emplace(id, std::move(p));
            active_id = id;
            has_active = true;
            *state_len = 0;
            return DRM_OK;
        }
        if (index == 1) {
            if (!has_active) {
                return DRM_ERR_INVALID_DATA;
            }
            auto it = pending.find(active_id);
            if (it == pending.end()) {
                return DRM_ERR_INVALID_DATA;
            }
            auto handle = it->second.handle;
            const GoalUUID goal_id = it->second.goal_id;
            auto &result_future = it->second.result;
            const auto deadline = std::chrono::steady_clock::now() +
                                  std::chrono::milliseconds(timeout_ms);
            for (;;) {
                auto fit = feedback_by_goal.find(goal_id);
                if (fit != feedback_by_goal.end() && !fit->second.empty()) {
                    auto fb = std::move(fit->second.front());
                    fit->second.pop_front();
                    if (fit->second.empty())
                        feedback_by_goal.erase(fit);
                    if (fb.size() > cap) {
                        *state_len = fb.size();
                        return DRM_ERR_INVALID_ARG;
                    }
                    if (!fb.empty())
                        std::memcpy(state, fb.data(), fb.size());
                    *state_len = fb.size();
                    return DRM_ERR_RETRY;
                }
                if (result_future.wait_for(std::chrono::seconds(0)) ==
                    std::future_status::ready) {
                    rclcpp::spin_some(node);
                    auto drained = feedback_by_goal.find(goal_id);
                    if (drained != feedback_by_goal.end() && !drained->second.empty()) {
                        continue;
                    }
                    break;
                }
                if (std::chrono::steady_clock::now() >= deadline) {
                    pending.erase(it);
                    has_active = false;
                    active_id = 0;
                    client->stop_callbacks(handle);
                    return DRM_ERR_RETRY;
                }
                const auto sr = rclcpp::spin_until_future_complete(
                    node, result_future, std::chrono::milliseconds(10));
                if (sr == rclcpp::FutureReturnCode::SUCCESS) {
                    rclcpp::spin_some(node);
                    auto drained = feedback_by_goal.find(goal_id);
                    if (drained != feedback_by_goal.end() && !drained->second.empty()) {
                        continue;
                    }
                    break;
                }
                if (sr == rclcpp::FutureReturnCode::INTERRUPTED) {
                    pending.erase(it);
                    has_active = false;
                    active_id = 0;
                    client->stop_callbacks(handle);
                    return DRM_ERR_INVALID_DATA;
                }
            }
            const auto wrapped = result_future.get();
            pending.erase(it);
            feedback_by_goal.erase(goal_id);
            has_active = false;
            active_id = 0;
            rcutils_allocator_t alloc = rcutils_get_default_allocator();
            rmw_serialized_message_t out = rmw_get_zero_initialized_serialized_message();
            if (rmw_serialized_message_init(&out, 0, &alloc) != RMW_RET_OK) {
                client->stop_callbacks(handle);
                return DRM_ERR_INVALID_DATA;
            }
            const rmw_ret_t sr = rmw_serialize(wrapped.result, result_ts, &out);
            if (sr != RMW_RET_OK) {
                std::cerr << "bridge: action result rmw_serialize -> " << sr << "\n";
                rmw_serialized_message_fini(&out);
                client->stop_callbacks(handle);
                return DRM_ERR_INVALID_DATA;
            }
            drm_status status = DRM_OK;
            if (out.buffer_length > cap) {
                *state_len = out.buffer_length;
                status = DRM_ERR_INVALID_ARG;
            } else {
                if (out.buffer_length > 0) {
                    std::memcpy(state, out.buffer, out.buffer_length);
                }
                *state_len = out.buffer_length;
            }
            rmw_serialized_message_fini(&out);
            client->stop_callbacks(handle);
            if (wrapped.code == rclcpp_action::GenericClientGoalHandle::ResultCode::ABORTED) {
                return DRM_ERR_INVALID_DATA;
            }
            return status;
        }
        return DRM_ERR_INVALID_ARG;
    }
};

// Reverse action path: a ROS action server (rcl_action_server_t) forwards each
// goal to a DRM action server through a DRM RPC client (drm_rpc_call).
struct RosActionChannel {
    std::string drm_request;
    std::string drm_cancel;
    std::string drm_event;
    std::string ros_action;
    std::string ros_type;
    uint32_t client_id = 0;

    std::string segment[3];
    uint8_t schema[3][16] = {};
    uint8_t layout[3][16] = {};
    drm_rpc_topic_config cfg[3] = {};
    drm_rpc_client *client = nullptr;

    std::shared_ptr<rcpputils::SharedLibrary> cpp_lib;
    std::shared_ptr<rcpputils::SharedLibrary> intro_lib;
    const rosidl_action_type_support_t *action_ts = nullptr;
    const rosidl_message_type_support_t *goal_ts = nullptr;
    const rosidl_message_type_support_t *result_ts = nullptr;
    const rosidl_message_type_support_t *send_goal_request_ts = nullptr;
    const rosidl_message_type_support_t *send_goal_response_ts = nullptr;
    const rosidl_message_type_support_t *get_result_request_ts = nullptr;
    const rosidl_message_type_support_t *get_result_response_ts = nullptr;
    const rosidl_message_type_support_t *feedback_ts = nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *feedback_message_members =
        nullptr;
    uint8_t goal_uuid[16] = {};
    const rosidl_typesupport_introspection_cpp::MessageMembers *send_goal_request_members =
        nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *send_goal_response_members =
        nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *get_result_request_members =
        nullptr;
    const rosidl_typesupport_introspection_cpp::MessageMembers *get_result_response_members =
        nullptr;
    rclcpp::Node::SharedPtr node_owner;
    rcl_node_t *node_handle = nullptr;
    rcl_action_server_t server = rcl_action_get_zero_initialized_server();
    bool server_inited = false;
    std::vector<uint8_t> result_cdr;
    void *goal_handle = nullptr;
    uint64_t timeout_ms = 2000;

    static const rosidl_message_type_support_t *ts_by_symbol(
        const std::shared_ptr<rcpputils::SharedLibrary> &lib, const std::string &symbol) {
        using GetFn = const rosidl_message_type_support_t *(*)();
        auto *fn = reinterpret_cast<GetFn>(lib->get_symbol(symbol));
        return fn();
    }

    static const rosidl_typesupport_introspection_cpp::MessageMembers *members_of(const rosidl_message_type_support_t *ts) {
        if (ts == nullptr)
            return nullptr;
        return static_cast<const rosidl_typesupport_introspection_cpp::MessageMembers *>(ts->data);
    }

    bool init(const rclcpp::Node::SharedPtr &node, const std::string &name,
              const std::string &type) {
        try {
            const auto [pkg, middle, tname] = rclcpp::extract_type_identifier(type);
            const std::string mod = middle.empty() ? "action" : middle;
            const std::string prefix = pkg + "__" + mod + "__" + tname;
            cpp_lib = rclcpp::get_typesupport_library(type, "rosidl_typesupport_cpp");
            intro_lib = rclcpp::get_typesupport_library(type, "rosidl_typesupport_introspection_cpp");
            using GetActionFn = const rosidl_action_type_support_t *(*)();
            auto *get_action = reinterpret_cast<GetActionFn>(cpp_lib->get_symbol(
                "rosidl_typesupport_cpp__get_action_type_support_handle__" + prefix));
            action_ts = get_action();
            goal_ts = ts_by_symbol(
                cpp_lib, "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix +
                             "_Goal");
            result_ts = ts_by_symbol(
                cpp_lib, "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix +
                             "_Result");
            send_goal_request_ts = ts_by_symbol(
                cpp_lib, "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix +
                             "_SendGoal_Request");
            send_goal_response_ts = ts_by_symbol(
                cpp_lib, "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix +
                             "_SendGoal_Response");
            get_result_request_ts = ts_by_symbol(
                cpp_lib, "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix +
                             "_GetResult_Request");
            get_result_response_ts = ts_by_symbol(
                cpp_lib, "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix +
                             "_GetResult_Response");
            feedback_ts = ts_by_symbol(
                cpp_lib, "rosidl_typesupport_cpp__get_message_type_support_handle__" + prefix +
                             "_Feedback");
            send_goal_request_members = members_of(ts_by_symbol(
                intro_lib, "rosidl_typesupport_introspection_cpp__get_message_type_support_handle__" +
                               prefix + "_SendGoal_Request"));
            send_goal_response_members = members_of(ts_by_symbol(
                intro_lib, "rosidl_typesupport_introspection_cpp__get_message_type_support_handle__" +
                               prefix + "_SendGoal_Response"));
            get_result_request_members = members_of(ts_by_symbol(
                intro_lib, "rosidl_typesupport_introspection_cpp__get_message_type_support_handle__" +
                               prefix + "_GetResult_Request"));
            get_result_response_members = members_of(ts_by_symbol(
                intro_lib, "rosidl_typesupport_introspection_cpp__get_message_type_support_handle__" +
                               prefix + "_GetResult_Response"));
            feedback_message_members = members_of(ts_by_symbol(
                intro_lib, "rosidl_typesupport_introspection_cpp__get_message_type_support_handle__" +
                               prefix + "_FeedbackMessage"));
            node_owner = node;
            node_handle = node->get_node_base_interface()->get_rcl_node_handle();
            rcl_action_server_options_t opts = rcl_action_server_get_default_options();
            const rcl_ret_t rc = rcl_action_server_init(
                &server, node_handle, node->get_clock()->get_clock_handle(), action_ts,
                name.c_str(), &opts);
            if (rc != RCL_RET_OK) {
                std::cerr << "bridge: rcl_action_server_init(" << name << ") -> " << rc << "\n";
                return false;
            }
            server_inited = true;
            rcl_action_goal_info_t gi = rcl_action_get_zero_initialized_goal_info();
            (void)gi;
        } catch (const std::exception &e) {
            std::cerr << "bridge: ROS action " << name << " @ " << type << ": " << e.what()
                      << "\n";
            return false;
        }
        return action_ts != nullptr && send_goal_request_members != nullptr &&
               send_goal_response_members != nullptr && get_result_response_members != nullptr &&
               feedback_ts != nullptr && feedback_message_members != nullptr;
    }

    void fini() {
        if (server_inited && node_handle != nullptr) {
            const rcl_ret_t rc = rcl_action_server_fini(&server, node_handle);
            (void)rc;
            server_inited = false;
        }
    }

    void publish_feedback(const uint8_t *payload, size_t len) {
        if (feedback_message_members == nullptr || feedback_ts == nullptr || len == 0)
            return;
        void *fb = ::operator new(feedback_message_members->size_of_);
        feedback_message_members->init_function(fb,
                                                rosidl_runtime_cpp::MessageInitialization::ALL);
        for (uint32_t i = 0; i < feedback_message_members->member_count_; ++i) {
            const auto &m = feedback_message_members->members_[i];
            if (std::strcmp(m.name_, "goal_id") == 0) {
                std::memcpy(static_cast<uint8_t *>(fb) + m.offset_, goal_uuid, 16);
            } else if (std::strcmp(m.name_, "feedback") == 0) {
                rmw_serialized_message_t rsm = rmw_get_zero_initialized_serialized_message();
                rsm.buffer = const_cast<uint8_t *>(payload);
                rsm.buffer_length = len;
                rsm.buffer_capacity = len;
                const rmw_ret_t dr =
                    rmw_deserialize(&rsm, feedback_ts, static_cast<uint8_t *>(fb) + m.offset_);
                (void)dr;
            }
        }
        const rcl_ret_t rc = rcl_action_publish_feedback(&server, fb);
        (void)rc;
        feedback_message_members->fini_function(fb);
        ::operator delete(fb);
    }

    static void progress_callback(void *user, const uint8_t *payload, size_t len) {
        static_cast<RosActionChannel *>(user)->publish_feedback(payload, len);
    }

    drm_status step(uint64_t now_ns) {
        bool progressed = false;
        // Goal request: accept, forward to DRM, send accepted response.
        void *greq = ::operator new(send_goal_request_members->size_of_);
        send_goal_request_members->init_function(greq,
                                                 rosidl_runtime_cpp::MessageInitialization::ALL);
        rmw_request_id_t gheader{};
        rcl_ret_t tr = rcl_action_take_goal_request(&server, &gheader, greq);
        if (tr == RCL_RET_OK) {
            progressed = true;
            // Accept goal in the action server (uuid is the first 16-byte field).
            rcl_action_goal_info_t info = rcl_action_get_zero_initialized_goal_info();
            std::memcpy(info.goal_id.uuid, greq, 16);
            std::memcpy(goal_uuid, greq, 16);
            rcl_action_goal_handle_t *gh = rcl_action_accept_new_goal(&server, &info);
            // Serialize nested Goal message (second member) to CDR.
            const auto *goal_member =
                &send_goal_request_members->members_[send_goal_request_members->member_count_ - 1];
            const void *goal_ptr = static_cast<const uint8_t *>(greq) + goal_member->offset_;
            rcutils_allocator_t alloc = rcutils_get_default_allocator();
            rmw_serialized_message_t gsm = rmw_get_zero_initialized_serialized_message();
            rmw_serialized_message_init(&gsm, 0, &alloc);
            drm_status call_status = DRM_ERR_INVALID_DATA;
            if (rmw_serialize(goal_ptr, goal_ts, &gsm) == RMW_RET_OK) {
                std::vector<uint8_t> resp(static_cast<size_t>(cfg[2].sample_max));
                size_t out_len = 0;
                call_status = drm_rpc_call_progress(
                    client, nullptr, gsm.buffer, gsm.buffer_length, resp.data(), resp.size(),
                    &out_len, timeout_ms * 1000000ULL, now_ns, 200000, progress_callback, this);
                if (call_status == DRM_OK) {
                    result_cdr.assign(resp.begin(),
                                      resp.begin() + static_cast<long>(out_len));
                }
            }
            rmw_serialized_message_fini(&gsm);
            send_goal_request_members->fini_function(greq);
            ::operator delete(greq);
            // Send goal response.
            void *gresp = ::operator new(send_goal_response_members->size_of_);
            send_goal_response_members->init_function(
                gresp, rosidl_runtime_cpp::MessageInitialization::ALL);
            for (uint32_t i = 0; i < send_goal_response_members->member_count_; ++i) {
                const auto &m = send_goal_response_members->members_[i];
                if (std::strcmp(m.name_, "accepted") == 0) {
                    *reinterpret_cast<bool *>(static_cast<uint8_t *>(gresp) + m.offset_) =
                        (call_status == DRM_OK);
                }
            }
            const rcl_ret_t sg = rcl_action_send_goal_response(&server, &gheader, gresp);
            (void)sg;
            send_goal_response_members->fini_function(gresp);
            ::operator delete(gresp);
            (void)gh;
            return DRM_OK;
        }
        send_goal_request_members->fini_function(greq);
        ::operator delete(greq);
        // Result request.
        void *rreq = ::operator new(get_result_request_members->size_of_);
        get_result_request_members->init_function(rreq,
                                                  rosidl_runtime_cpp::MessageInitialization::ALL);
        rmw_request_id_t rheader{};
        tr = rcl_action_take_result_request(&server, &rheader, rreq);
        if (tr == RCL_RET_OK) {
            progressed = true;
            void *rresp = ::operator new(get_result_response_members->size_of_);
            get_result_response_members->init_function(
                rresp, rosidl_runtime_cpp::MessageInitialization::ALL);
            for (uint32_t i = 0; i < get_result_response_members->member_count_; ++i) {
                const auto &m = get_result_response_members->members_[i];
                if (std::strcmp(m.name_, "status") == 0) {
                    *reinterpret_cast<int8_t *>(static_cast<uint8_t *>(rresp) + m.offset_) =
                        GOAL_STATE_SUCCEEDED;
                } else if (std::strcmp(m.name_, "result") == 0 && !result_cdr.empty()) {
                    rmw_serialized_message_t rsm = rmw_get_zero_initialized_serialized_message();
                    rsm.buffer = result_cdr.data();
                    rsm.buffer_length = result_cdr.size();
                    rsm.buffer_capacity = result_cdr.size();
                    const rmw_ret_t dr = rmw_deserialize(
                        &rsm, result_ts, static_cast<uint8_t *>(rresp) + m.offset_);
                    (void)dr;
                }
            }
            const rcl_ret_t sr = rcl_action_send_result_response(&server, &rheader, rresp);
            (void)sr;
            get_result_response_members->fini_function(rresp);
            ::operator delete(rresp);
            get_result_request_members->fini_function(rreq);
            ::operator delete(rreq);
            return DRM_OK;
        }
        get_result_request_members->fini_function(rreq);
        ::operator delete(rreq);
        return progressed ? DRM_OK : DRM_ERR_NO_SAMPLE;
    }
};

bool parse_ros_action_mapping(const std::string &spec, RosActionChannel *out) {
    if (spec.rfind("ract:", 0) != 0)
        return false;
    ServiceChannel tmp;
    ServiceChannel *t = &tmp;
    if (!parse_service_mapping("rpc:" + spec.substr(5), t))
        return false;
    out->drm_request = tmp.drm_request;
    out->drm_cancel = tmp.drm_cancel;
    out->drm_event = tmp.drm_event;
    out->ros_action = tmp.ros_service;
    out->ros_type = tmp.ros_type;
    out->client_id = tmp.client_id;
    return true;
}

extern "C" drm_status action_phase_handler(void *user, uint32_t phase_index, uint8_t *state,
                                           size_t *state_len, size_t state_cap,
                                           uint8_t cancel_requested) {
    (void)cancel_requested;
    auto *bridge = static_cast<ActionBridge *>(user);
    try {
        return bridge->phase(phase_index, state, state_len, state_cap);
    } catch (const std::exception &e) {
        std::cerr << "bridge: action phase failed: " << e.what() << "\n";
        return DRM_ERR_INVALID_DATA;
    } catch (...) {
        std::cerr << "bridge: action phase failed: unknown error\n";
        return DRM_ERR_INVALID_DATA;
    }
}

bool parse_action_mapping(const std::string &spec, ActionChannel *out) {
    if (spec.rfind("act:", 0) != 0)
        return false;
    ServiceChannel tmp;
    ServiceChannel *t = &tmp;
    if (!parse_service_mapping("rpc:" + spec.substr(4), t))
        return false;
    out->drm_request = tmp.drm_request;
    out->drm_cancel = tmp.drm_cancel;
    out->drm_event = tmp.drm_event;
    out->ros_action = tmp.ros_service;
    out->ros_type = tmp.ros_type;
    out->client_id = tmp.client_id;
    return true;
}

// `srv:` mapping is the inverse of `rpc:`: the bridge serves a ROS service and
// forwards each request to a DRM RPC service server through a DRM RPC client.
bool parse_ros_service_mapping(const std::string &spec, RosServiceChannel *out) {
    if (spec.rfind("srv:", 0) != 0)
        return false;
    ServiceChannel tmp;
    ServiceChannel *t = &tmp;
    const std::string derived = "rpc:" + spec.substr(4);
    if (!parse_service_mapping(derived, t))
        return false;
    out->drm_request = tmp.drm_request;
    out->drm_cancel = tmp.drm_cancel;
    out->drm_event = tmp.drm_event;
    out->ros_service = tmp.ros_service;
    out->ros_type = tmp.ros_type;
    out->client_id = tmp.client_id;
    return true;
}

} // namespace

int main(int argc, char **argv) {
    // argv: <deployment.json> <lock-dir> <mapping>... [--duration <s>]
    if (argc < 4) {
        std::cerr << "usage: drm_bridge_ros2 <deployment.json> <lock-dir> <mapping>... "
                     "[--duration <seconds>]\n"
                     "  mapping: drm:<canonical>=ros:<name>@<type>   (ROS -> DRM)\n"
                     "           ros:<name>@<type>=drm:<canonical>   (DRM -> ROS)\n";
        return 2;
    }
    const std::string deployment_path = argv[1];
    const std::string lock_dir = argv[2];

    DeploymentConfig config;
    if (!DeploymentConfig::load(deployment_path, &config))
        return 1;

    std::vector<Channel> channels;
    std::vector<std::unique_ptr<ServiceChannel>> services;
    std::vector<std::unique_ptr<RosServiceChannel>> ros_services;
    std::vector<std::unique_ptr<ActionChannel>> action_channels;
    std::vector<std::unique_ptr<RosActionChannel>> ros_actions;
    double duration_s = 0.0;
    for (int i = 3; i < argc; ++i) {
        const std::string arg = argv[i];
        if (arg == "--duration") {
            if (i + 1 >= argc) {
                std::cerr << "bridge: --duration needs a value\n";
                return 2;
            }
            duration_s = std::atof(argv[++i]);
            continue;
        }
        if (arg.rfind("ract:", 0) == 0) {
            auto sc = std::make_unique<RosActionChannel>();
            if (!parse_ros_action_mapping(arg, sc.get())) {
                std::cerr << "bridge: malformed action mapping `" << arg << "`\n";
                return 2;
            }
            std::string *topics[3] = {&sc->drm_request, &sc->drm_cancel, &sc->drm_event};
            for (int j = 0; j < 3; ++j) {
                const auto entry = config.topics.find(*topics[j]);
                if (entry == config.topics.end()) {
                    std::cerr << "bridge: action mapping names `" << *topics[j]
                              << "`, which the deployment does not declare\n";
                    return 3;
                }
                const auto &conn = entry->second;
                if (!unhex(conn.schema_hash, sc->schema[j]) ||
                    !unhex(conn.layout_hash, sc->layout[j])) {
                    std::cerr << "bridge: " << *topics[j] << ": malformed contract digest\n";
                    return 3;
                }
                sc->segment[j] = segment_name(config.deployment_id, conn.slot);
                sc->cfg[j].segment_name = sc->segment[j].c_str();
                sc->cfg[j].topic_name = topics[j]->c_str();
                sc->cfg[j].lock_dir = lock_dir.c_str();
                sc->cfg[j].schema_hash = sc->schema[j];
                sc->cfg[j].layout_hash = sc->layout[j];
                sc->cfg[j].topic_handle = static_cast<uint32_t>(conn.slot);
                sc->cfg[j].sample_max = conn.payload_capacity;
                sc->cfg[j].depth = conn.history_depth;
                sc->cfg[j].pool = conn.pool_size;
                sc->cfg[j].overflow_policy = conn.overflow == "reject" ? 1 : 0;
                sc->cfg[j].timeout_ms = 5000;
                sc->cfg[j].slot_align = conn.slot_align;
            }
            ros_actions.push_back(std::move(sc));
            continue;
        }
        if (arg.rfind("act:", 0) == 0) {
            auto sc = std::make_unique<ActionChannel>();
            if (!parse_action_mapping(arg, sc.get())) {
                std::cerr << "bridge: malformed action mapping `" << arg << "`\n";
                return 2;
            }
            std::string *topics[3] = {&sc->drm_request, &sc->drm_cancel, &sc->drm_event};
            for (int j = 0; j < 3; ++j) {
                const auto entry = config.topics.find(*topics[j]);
                if (entry == config.topics.end()) {
                    std::cerr << "bridge: action mapping names `" << *topics[j]
                              << "`, which the deployment does not declare\n";
                    return 3;
                }
                const auto &conn = entry->second;
                if (!unhex(conn.schema_hash, sc->schema[j]) ||
                    !unhex(conn.layout_hash, sc->layout[j])) {
                    std::cerr << "bridge: " << *topics[j] << ": malformed contract digest\n";
                    return 3;
                }
                sc->segment[j] = segment_name(config.deployment_id, conn.slot);
                sc->cfg[j].segment_name = sc->segment[j].c_str();
                sc->cfg[j].topic_name = topics[j]->c_str();
                sc->cfg[j].lock_dir = lock_dir.c_str();
                sc->cfg[j].schema_hash = sc->schema[j];
                sc->cfg[j].layout_hash = sc->layout[j];
                sc->cfg[j].topic_handle = static_cast<uint32_t>(conn.slot);
                sc->cfg[j].sample_max = conn.payload_capacity;
                sc->cfg[j].depth = conn.history_depth;
                sc->cfg[j].pool = conn.pool_size;
                sc->cfg[j].overflow_policy = conn.overflow == "reject" ? 1 : 0;
                sc->cfg[j].timeout_ms = 5000;
                sc->cfg[j].slot_align = conn.slot_align;
            }
            action_channels.push_back(std::move(sc));
            continue;
        }
        if (arg.rfind("srv:", 0) == 0) {
            auto sc = std::make_unique<RosServiceChannel>();
            if (!parse_ros_service_mapping(arg, sc.get())) {
                std::cerr << "bridge: malformed ROS service mapping `" << arg << "`\n";
                return 2;
            }
            std::string *topics[3] = {&sc->drm_request, &sc->drm_cancel, &sc->drm_event};
            for (int j = 0; j < 3; ++j) {
                const auto entry = config.topics.find(*topics[j]);
                if (entry == config.topics.end()) {
                    std::cerr << "bridge: service mapping names `" << *topics[j]
                              << "`, which the deployment does not declare\n";
                    return 3;
                }
                const auto &conn = entry->second;
                if (!unhex(conn.schema_hash, sc->schema[j]) ||
                    !unhex(conn.layout_hash, sc->layout[j])) {
                    std::cerr << "bridge: " << *topics[j] << ": malformed contract digest\n";
                    return 3;
                }
                sc->segment[j] = segment_name(config.deployment_id, conn.slot);
                sc->cfg[j].segment_name = sc->segment[j].c_str();
                sc->cfg[j].topic_name = topics[j]->c_str();
                sc->cfg[j].lock_dir = lock_dir.c_str();
                sc->cfg[j].schema_hash = sc->schema[j];
                sc->cfg[j].layout_hash = sc->layout[j];
                sc->cfg[j].topic_handle = static_cast<uint32_t>(conn.slot);
                sc->cfg[j].sample_max = conn.payload_capacity;
                sc->cfg[j].depth = conn.history_depth;
                sc->cfg[j].pool = conn.pool_size;
                sc->cfg[j].overflow_policy = conn.overflow == "reject" ? 1 : 0;
                sc->cfg[j].timeout_ms = 5000;
                sc->cfg[j].slot_align = conn.slot_align;
            }
            ros_services.push_back(std::move(sc));
            continue;
        }
        if (arg.rfind("rpc:", 0) == 0) {
            auto sc = std::make_unique<ServiceChannel>();
            if (!parse_service_mapping(arg, sc.get())) {
                std::cerr << "bridge: malformed service mapping `" << arg << "`\n";
                return 2;
            }
            std::string *topics[3] = {&sc->drm_request, &sc->drm_cancel, &sc->drm_event};
            for (int j = 0; j < 3; ++j) {
                const auto entry = config.topics.find(*topics[j]);
                if (entry == config.topics.end()) {
                    std::cerr << "bridge: service mapping names `" << *topics[j]
                              << "`, which the deployment does not declare\n";
                    return 3;
                }
                const auto &conn = entry->second;
                if (!unhex(conn.schema_hash, sc->schema[j]) ||
                    !unhex(conn.layout_hash, sc->layout[j])) {
                    std::cerr << "bridge: " << *topics[j] << ": malformed contract digest\n";
                    return 3;
                }
                sc->segment[j] = segment_name(config.deployment_id, conn.slot);
                sc->cfg[j].segment_name = sc->segment[j].c_str();
                sc->cfg[j].topic_name = topics[j]->c_str();
                sc->cfg[j].lock_dir = lock_dir.c_str();
                sc->cfg[j].schema_hash = sc->schema[j];
                sc->cfg[j].layout_hash = sc->layout[j];
                sc->cfg[j].topic_handle = static_cast<uint32_t>(conn.slot);
                sc->cfg[j].sample_max = conn.payload_capacity;
                sc->cfg[j].depth = conn.history_depth;
                sc->cfg[j].pool = conn.pool_size;
                sc->cfg[j].overflow_policy = conn.overflow == "reject" ? 1 : 0;
                sc->cfg[j].timeout_ms = 5000;
                sc->cfg[j].slot_align = conn.slot_align;
            }
            services.push_back(std::move(sc));
            continue;
        }
        Channel channel;
        if (!parse_mapping(arg, &channel)) {
            std::cerr << "bridge: malformed mapping `" << arg << "`\n";
            return 2;
        }
        const auto entry = config.topics.find(channel.drm_topic);
        if (entry == config.topics.end()) {
            // Declared mapping names an undeployed topic: refuse rather than invent one.
            std::cerr << "bridge: mapping names `" << channel.drm_topic
                      << "`, which the deployment does not declare\n";
            return 3;
        }
        channel.connection = entry->second;
        channels.push_back(std::move(channel));
    }
    if (channels.empty() && services.empty() && ros_services.empty() && action_channels.empty() &&
        ros_actions.empty()) {
        std::cerr << "bridge: no declared mappings\n";
        return 2;
    }
    // No feedback loops: one topic may not be bridged in both directions.
    for (size_t i = 0; i < channels.size(); ++i) {
        for (size_t j = i + 1; j < channels.size(); ++j) {
            if (channels[i].drm_topic == channels[j].drm_topic) {
                std::cerr << "bridge: `" << channels[i].drm_topic
                          << "` is mapped twice (a loop must be two distinct topics)\n";
                return 3;
            }
        }
    }

    rclcpp::init(argc, argv);
    auto node = std::make_shared<rclcpp::Node>("drm_bridge_ros2");

    for (auto &scp : ros_actions) {
        RosActionChannel &sc = *scp;
        if (!sc.init(node, sc.ros_action, sc.ros_type))
            return 4;
        const drm_status st = drm_rpc_client_open(
            &sc.cfg[0], &sc.cfg[1], &sc.cfg[2], sc.client_id, 9002, 4, &sc.client);
        if (st != DRM_OK) {
            std::cerr << "bridge: ROS action " << sc.ros_action << ": drm_rpc_client_open -> "
                      << st << "\n";
            return 1;
        }
    }
    for (auto &scp : action_channels) {
        ActionChannel &sc = *scp;
        sc.bridge = std::make_unique<ActionBridge>();
        if (!sc.bridge->init(node, sc.ros_action, sc.ros_type))
            return 4;
        const drm_status st = drm_rpc_server_open_action(
            &sc.cfg[0], &sc.cfg[1], &sc.cfg[2], sc.client_id, 4, 2, action_phase_handler,
            sc.bridge.get(), &sc.server);
        if (st != DRM_OK) {
            std::cerr << "bridge: action " << sc.ros_action << ": drm_rpc_server_open_action -> "
                      << st << "\n";
            return 1;
        }
    }
    for (auto &scp : ros_services) {
        RosServiceChannel &sc = *scp;
        if (!sc.init_ros(node, sc.ros_type, sc.ros_service))
            return 4;
        const drm_status st = drm_rpc_client_open(
            &sc.cfg[0], &sc.cfg[1], &sc.cfg[2], sc.client_id, 9001, 4, &sc.client);
        if (st != DRM_OK) {
            std::cerr << "bridge: service " << sc.ros_service << ": drm_rpc_client_open -> "
                      << st << "\n";
            return 1;
        }
    }
    for (auto &scp : services) {
        ServiceChannel &sc = *scp;
        sc.bridge = std::make_unique<ServiceBridge>();
        if (!sc.bridge->init(node, sc.ros_service, sc.ros_type))
            return 4;
        const drm_status st = drm_rpc_server_open(
            &sc.cfg[0], &sc.cfg[1], &sc.cfg[2], sc.client_id, 4, service_handler,
            sc.bridge.get(), &sc.server);
        if (st != DRM_OK) {
            std::cerr << "bridge: service " << sc.ros_service << ": drm_rpc_server_open -> " << st
                      << "\n";
            return 1;
        }
    }

    // Open every DRM attachment and build the ROS endpoints.
    for (Channel &channel : channels) {
        const std::string segment = segment_name(config.deployment_id, channel.connection.slot);
        // QoS self-check: state the chosen reliability and its provenance before the
        // endpoint exists, so an operator can see a mismatch without waiting on DDS.
        std::cout << "bridge: QoS "
                  << (channel.direction == Direction::ToDrm ? "subscription" : "publisher") << " "
                  << channel.ros_topic << ": "
                  << (channel_is_best_effort(channel) ? "BEST_EFFORT" : "RELIABLE") << " ("
                  << reliability_reason(channel) << ")\n";
        if (channel.direction == Direction::ToDrm && !channel_is_best_effort(channel)
            && !channel.transient_local) {
            // A RELIABLE subscription accepts nothing from a BEST_EFFORT publisher,
            // which is what every ROS sensor driver uses. rclcpp's own warning does
            // not connect the symptom to the fix, so name the topic and the flag.
            std::cerr << "bridge: warning: subscription " << channel.ros_topic
                      << " is RELIABLE; BEST_EFFORT publishers (sensor_data: LaserScan, "
                         "Image, Imu) will be silently incompatible. Add `;best_effort` to the "
                         "mapping\n";
        }
        if (channel.direction == Direction::ToDrm) {
            if (open_channel(&channel, segment, lock_dir, DRM_ATTACHED_PUBLISHER,
                             config.deployment_id) != DRM_OK) {
                return 1;
            }
            // ROS -> DRM: a generic subscription carrying serialized bytes. A declared
            // type that is not a message (a service or action interface) cannot be
            // subscribed to: rclcpp throws, so it is caught and reported rather than
            // aborting the process.
            try {
                channel.subscription = node->create_generic_subscription(
                    channel.ros_topic, channel.ros_type, qos_for(channel),
                    [&channel](std::shared_ptr<rclcpp::SerializedMessage> message) {
                        const auto &rcl = message->get_rcl_serialized_message();
                        if (rcl.buffer_length > channel.connection.payload_capacity) {
                            // Capacity is checked, not discovered: never truncated.
                            std::cerr << "bridge: " << channel.drm_topic << ": message of "
                                      << rcl.buffer_length << " bytes exceeds the declared bound "
                                      << channel.connection.payload_capacity << "; dropped\n";
                            return;
                        }
                        if (std::getenv("DRM_BRIDGE_DEBUG") != nullptr) {
                            std::cerr << "bridge: received " << rcl.buffer_length << " bytes on "
                                      << channel.ros_topic << "\n";
                        }
                        uint64_t seq = 0;
                        const drm_status status = drm_attached_publish(channel.attached, rcl.buffer,
                                                                       rcl.buffer_length, &seq);
                        if (status != DRM_OK) {
                            std::cerr << "bridge: " << channel.drm_topic << ": publish -> "
                                      << status << "\n";
                        }
                    });
            } catch (const std::exception &e) {
                std::cerr << "bridge: " << channel.ros_topic << " @ " << channel.ros_type
                          << ": not a subscribable message type: " << e.what() << "\n";
                return 3;
            }
        } else {
            if (open_channel(&channel, segment, lock_dir, DRM_ATTACHED_CONSUMER,
                             config.deployment_id) != DRM_OK) {
                return 1;
            }
            try {
                channel.publisher = node->create_generic_publisher(
                    channel.ros_topic, channel.ros_type, qos_for(channel));
            } catch (const std::exception &e) {
                std::cerr << "bridge: " << channel.ros_topic << " @ " << channel.ros_type
                          << ": not a publishable message type: " << e.what() << "\n";
                return 3;
            }
        }
    }

    std::cout << "bridge: deployment " << config.deployment_id << ", " << channels.size()
              << " channel(s)\n";
    for (const Channel &channel : channels) {
        std::cout << "  " << (channel.direction == Direction::ToDrm ? "ros->drm " : "drm->ros ")
                  << channel.ros_topic << " @ " << channel.ros_type << " <-> " << channel.drm_topic
                  << "\n";
    }
    for (const auto &scp : services) {
        const ServiceChannel &sc = *scp;
        std::cout << "  rpc " << sc.ros_service << " @ " << sc.ros_type << " <-> drm "
                  << sc.drm_request << "," << sc.drm_cancel << "," << sc.drm_event << "\n";
    }
    for (const auto &scp : ros_services) {
        const RosServiceChannel &sc = *scp;
        std::cout << "  srv " << sc.ros_service << " @ " << sc.ros_type << " <-> drm "
                  << sc.drm_request << "," << sc.drm_cancel << "," << sc.drm_event << "\n";
    }
    for (const auto &scp : action_channels) {
        const ActionChannel &sc = *scp;
        std::cout << "  act " << sc.ros_action << " @ " << sc.ros_type << " <-> drm "
                  << sc.drm_request << "," << sc.drm_cancel << "," << sc.drm_event << "\n";
    }
    for (const auto &scp : ros_actions) {
        const RosActionChannel &sc = *scp;
        std::cout << "  ract " << sc.ros_action << " @ " << sc.ros_type << " <-> drm "
                  << sc.drm_request << "," << sc.drm_cancel << "," << sc.drm_event << "\n";
    }
    std::cout.flush();

    // Main loop: pump DRM -> ROS channels. A DRM read failure on one channel never
    // stops the others (isolation).
    const auto start = std::chrono::steady_clock::now();
    while (rclcpp::ok()) {
        for (Channel &channel : channels) {
            if (channel.direction != Direction::ToRos)
                continue;
            size_t len = 0;
            uint64_t missed = 0;
            const drm_status status = drm_attached_read_next(
                channel.attached, channel.buffer.data(), channel.buffer.size(), &len, &missed);
            if (status == DRM_OK && len > 0) {
                rclcpp::SerializedMessage message(len);
                std::memcpy(message.get_rcl_serialized_message().buffer, channel.buffer.data(),
                            len);
                message.get_rcl_serialized_message().buffer_length = len;
                channel.publisher->publish(message);
            } else if (status != DRM_ERR_NO_SAMPLE && status != DRM_ERR_RETRY) {
                std::cerr << "bridge: " << channel.drm_topic << ": read -> " << status
                          << " (missed " << missed << ")\n";
            }
        }
        for (auto &scp : ros_actions) {
            if (scp->client == nullptr)
                continue;
            const uint64_t now_ns = static_cast<uint64_t>(
                std::chrono::duration_cast<std::chrono::nanoseconds>(
                    std::chrono::steady_clock::now().time_since_epoch())
                    .count());
            const drm_status status = scp->step(now_ns);
            if (status != DRM_OK && status != DRM_ERR_NO_SAMPLE && status != DRM_ERR_RETRY) {
                std::cerr << "bridge: ROS action " << scp->ros_action << ": step -> " << status
                          << "\n";
            }
        }
        for (auto &scp : action_channels) {
            if (scp->server == nullptr)
                continue;
            const uint64_t now_ns = static_cast<uint64_t>(
                std::chrono::duration_cast<std::chrono::nanoseconds>(
                    std::chrono::steady_clock::now().time_since_epoch())
                    .count());
            const drm_status status = drm_rpc_server_step(scp->server, now_ns, nullptr);
            if (status != DRM_OK && status != DRM_ERR_RETRY) {
                std::cerr << "bridge: action " << scp->ros_action << ": step -> " << status
                          << "\n";
            }
        }
        for (auto &scp : ros_services) {
            if (scp->client == nullptr)
                continue;
            const uint64_t now_ns = static_cast<uint64_t>(
                std::chrono::duration_cast<std::chrono::nanoseconds>(
                    std::chrono::steady_clock::now().time_since_epoch())
                    .count());
            const drm_status status = scp->step(now_ns);
            if (status != DRM_OK && status != DRM_ERR_NO_SAMPLE &&
                status != DRM_ERR_RETRY) {
                std::cerr << "bridge: ROS service " << scp->ros_service << ": step -> "
                          << status << "\n";
            }
        }
        for (auto &scp : services) {
            if (scp->server == nullptr)
                continue;
            const uint64_t now_ns = static_cast<uint64_t>(
                std::chrono::duration_cast<std::chrono::nanoseconds>(
                    std::chrono::steady_clock::now().time_since_epoch())
                    .count());
            const drm_status status = drm_rpc_server_step(scp->server, now_ns, nullptr);
            if (status != DRM_OK && status != DRM_ERR_RETRY) {
                std::cerr << "bridge: service " << scp->ros_service << ": step -> " << status
                          << "\n";
            }
        }
        rclcpp::spin_some(node);
        if (duration_s > 0.0) {
            const double elapsed =
                std::chrono::duration<double>(std::chrono::steady_clock::now() - start).count();
            if (elapsed >= duration_s)
                break;
        }
        std::this_thread::sleep_for(std::chrono::milliseconds(1));
    }
    for (auto &scp : action_channels) {
        if (scp->server != nullptr) {
            (void)drm_rpc_server_close(scp->server);
            scp->server = nullptr;
        }
        scp->bridge.reset();
    }
    for (auto &scp : ros_actions) {
        if (scp->client != nullptr) {
            (void)drm_rpc_client_close(scp->client);
            scp->client = nullptr;
        }
        scp->fini();
    }
    for (auto &scp : ros_services) {
        if (scp->client != nullptr) {
            (void)drm_rpc_client_close(scp->client);
            scp->client = nullptr;
        }
        scp->fini_ros();
    }
    for (auto &scp : services) {
        if (scp->server != nullptr) {
            (void)drm_rpc_server_close(scp->server);
            scp->server = nullptr;
        }
        scp->bridge.reset();
    }

    for (Channel &channel : channels) {
        if (channel.attached != nullptr)
            drm_attached_close(channel.attached);
    }
    rclcpp::shutdown();
    return 0;
}
