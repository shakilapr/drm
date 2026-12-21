#include <drm/drm.h>

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

static int unhex(const char *hex, uint8_t *out, size_t cap, size_t *out_len) {
    size_t n = strlen(hex);
    if (n % 2 != 0 || n / 2 > cap)
        return 0;
    for (size_t i = 0; i < n / 2; ++i) {
        unsigned int b = 0;
        if (sscanf(hex + i * 2, "%2x", &b) != 1)
            return 0;
        out[i] = (uint8_t)b;
    }
    *out_len = n / 2;
    return 1;
}

static uint64_t now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * 1000000000ULL + (uint64_t)ts.tv_nsec;
}

static void put_u32(uint8_t *p, uint32_t v) {
    memcpy(p, &v, 4);
}

static drm_status handler(void *user, const uint8_t *req, size_t req_len, uint8_t *resp,
                          size_t resp_cap, size_t *out_len) {
    (void)user;
    int data = (req_len >= 5 && req[4] != 0) ? 1 : 0;
    const char *msg = data ? "drm says true" : "drm says false";
    size_t n = strlen(msg) + 1;
    if (resp_cap < 12 + n)
        return DRM_ERR_INVALID_ARG;
    memset(resp, 0, 12 + n);
    resp[0] = 0x00;
    resp[1] = 0x01; /* CDR little-endian */
    resp[4] = (uint8_t)data;
    put_u32(resp + 8, (uint32_t)n);
    memcpy(resp + 12, msg, n);
    *out_len = 12 + n;
    return DRM_OK;
}

static drm_status action_handler(void *user, uint32_t phase, uint8_t *state, size_t *state_len,
                                 size_t cap, uint8_t cancel) {
    (void)user;
    (void)cancel;
    static const uint8_t feedback[] = {0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
                                       0x07, 0x00, 0x00, 0x00};
    static const uint8_t result[] = {0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
                                     0x2a, 0x00, 0x00, 0x00};
    const uint8_t *bytes = phase == 0 ? feedback : result;
    const size_t len = sizeof feedback;
    if (cap < len)
        return DRM_ERR_INVALID_ARG;
    memcpy(state, bytes, len);
    *state_len = len;
    return DRM_OK;
}

int main(int argc, char **argv) {
    if (argc != 11 && argc != 12) {
        fprintf(stderr,
                "usage: %s <lock_dir> <deployment_id> <schema_hex> <layout_hex> <cap> <depth> "
                "<pool> <align> <client_id> <duration_ms> [action]\n",
                argv[0]);
        return 2;
    }
    const int action_mode = argc == 12 && strcmp(argv[11], "action") == 0;
    const char *lock_dir = argv[1];
    const char *dep = argv[2];
    uint8_t schema[16], layout[16];
    size_t sl = 0, ll = 0;
    if (!unhex(argv[3], schema, sizeof schema, &sl) || sl != 16 ||
        !unhex(argv[4], layout, sizeof layout, &ll) || ll != 16)
        return 2;
    uint64_t cap = strtoull(argv[5], NULL, 10);
    uint64_t depth = strtoull(argv[6], NULL, 10);
    uint64_t pool = strtoull(argv[7], NULL, 10);
    uint64_t align = strtoull(argv[8], NULL, 10);
    uint32_t client_id = (uint32_t)strtoul(argv[9], NULL, 10);
    uint64_t duration_ms = strtoull(argv[10], NULL, 10);

    const char *topics[3] = {"bridge/req", "bridge/cancel", "bridge/event"};
    char segs[3][128];
    uint64_t slots[3] = {10, 11, 12};
    drm_rpc_topic_config cfg[3];
    memset(cfg, 0, sizeof cfg);
    for (int i = 0; i < 3; ++i) {
        snprintf(segs[i], sizeof segs[i], "/drm.%s.%016llx", dep,
                 (unsigned long long)slots[i]);
        cfg[i].segment_name = segs[i];
        cfg[i].topic_name = topics[i];
        cfg[i].lock_dir = lock_dir;
        cfg[i].schema_hash = schema;
        cfg[i].layout_hash = layout;
        cfg[i].topic_handle = (uint32_t)slots[i];
        cfg[i].sample_max = cap;
        cfg[i].depth = depth;
        cfg[i].pool = pool;
        cfg[i].overflow_policy = 0;
        cfg[i].timeout_ms = 5000;
        cfg[i].slot_align = align;
    }
    drm_rpc_server *server = NULL;
    drm_status st = action_mode
                        ? drm_rpc_server_open_action(&cfg[0], &cfg[1], &cfg[2], client_id, 4, 2,
                                                     action_handler, NULL, &server)
                        : drm_rpc_server_open(&cfg[0], &cfg[1], &cfg[2], client_id, 4, handler,
                                              NULL, &server);
    if (st != DRM_OK) {
        fprintf(stderr, "server_open -> %d\n", st);
        return 1;
    }
    printf("DRM_SERVER_READY\n");
    fflush(stdout);
    const uint64_t end = now_ns() + duration_ms * 1000000ULL;
    while (now_ns() < end) {
        uint32_t ran = 0;
        st = drm_rpc_server_step(server, now_ns(), &ran);
        if (st != DRM_OK && st != DRM_ERR_RETRY) {
            fprintf(stderr, "server_step -> %d\n", st);
            break;
        }
        struct timespec pause = {0, 500000};
        nanosleep(&pause, NULL);
    }
    drm_rpc_server_close(server);
    return 0;
}
