#include <drm/drm.h>

#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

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

static void on_progress(void *user, const uint8_t *payload, size_t len) {
    (void)user;
    printf("PROGRESS:");
    for (size_t i = 0; i < len; ++i)
        printf("%02x", payload[i]);
    printf("\n");
    fflush(stdout);
}

int main(int argc, char **argv) {
    if (argc != 11 && argc != 12) {
        fprintf(stderr,
                "usage: %s <lock_dir> <deployment_id> <schema_hex> <layout_hex> <cap> <depth> "
                "<pool> <align> <client_id> <req_hex> [progress]\n",
                argv[0]);
        return 2;
    }
    const int want_progress = argc == 12 && strcmp(argv[11], "progress") == 0;
    const char *lock_dir = argv[1];
    const char *dep = argv[2];
    const char *schema_hex = argv[3];
    const char *layout_hex = argv[4];
    uint64_t cap = strtoull(argv[5], NULL, 10);
    uint64_t depth = strtoull(argv[6], NULL, 10);
    uint64_t pool = strtoull(argv[7], NULL, 10);
    uint64_t align = strtoull(argv[8], NULL, 10);
    uint32_t client_id = (uint32_t)strtoul(argv[9], NULL, 10);
    uint8_t req[1024];
    size_t req_len = 0;
    if (!unhex(argv[10], req, sizeof req, &req_len)) {
        fprintf(stderr, "bad request hex\n");
        return 2;
    }
    uint8_t schema[16], layout[16];
    size_t sl = 0, ll = 0;
    if (!unhex(schema_hex, schema, sizeof schema, &sl) || sl != 16 ||
        !unhex(layout_hex, layout, sizeof layout, &ll) || ll != 16) {
        fprintf(stderr, "bad hashes\n");
        return 2;
    }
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
    drm_rpc_client *client = NULL;
    drm_status st = drm_rpc_client_open(&cfg[0], &cfg[1], &cfg[2], client_id, 4242, 4, &client);
    if (st != DRM_OK) {
        fprintf(stderr, "client_open -> %d\n", st);
        return 1;
    }
    uint8_t resp[2048];
    size_t out_len = 0;
    if (want_progress) {
        st = drm_rpc_call_progress(client, NULL, req, req_len, resp, sizeof resp, &out_len,
                                   3000000000ULL, 1, 500000, on_progress, NULL);
    } else {
        st = drm_rpc_call(client, NULL, req, req_len, resp, sizeof resp, &out_len, 3000000000ULL,
                          1, 500000);
    }
    if (st != DRM_OK) {
        fprintf(stderr, "call -> %d\n", st);
        drm_rpc_client_close(client);
        return 1;
    }
    printf("RESP:");
    for (size_t i = 0; i < out_len; ++i)
        printf("%02x", resp[i]);
    printf("\n");
    drm_rpc_client_close(client);
    return 0;
}
