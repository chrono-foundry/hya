#include "hya_bundle.h"
#include <string.h>

#ifndef MODE
#define MODE 0
#endif

#define DESCRIPTION_PREFIX "{\"bundleId\":\"acme/v3-demo\",\"bundleVersion\":\"1.0.0\","

#if MODE == 12
#include <stdio.h>
__attribute__((constructor)) static void mark_loaded(void) {
    FILE *marker = fopen(__FILE__ ".loaded", "w");
    if (marker) fclose(marker);
}
#endif

#if MODE == 3
#define REQUIREMENTS "\"requires\":[{\"interface\":\"hya.native.v3.host.SessionStore\",\"minRevision\":1,\"minHostRelease\":\"0.60.0\"}],"
#elif MODE == 15
#define REQUIREMENTS "\"requires\":[{\"interface\":\"hya.native.v3.host.SessionStore\",\"minRevision\":2}],"
#elif MODE == 13
#define REQUIREMENTS "\"requires\":[{\"interface\":\"hya.native.v3.host.SessionStore\",\"minRevision\":1}],"
#elif MODE == 4
#define REQUIREMENTS "\"requires\":[{\"interface\":\"hya.native.v3.handshake.Handshake\",\"minRevision\":1}],"
#else
#define REQUIREMENTS ""
#endif

static const char description[] =
#if MODE == 2
    "{";
#elif MODE == 8
    "\x0a\x0c" "acme/v3-demo" "\x12\x05" "1.0.0" "\x22\x01\x01";
#else
    DESCRIPTION_PREFIX
    "\"encodings\":[\"ENCODING_PROTOJSON\",\"ENCODING_PROTOBUF\"],"
    REQUIREMENTS
    "\"optional\":[{\"interface\":\"hya.native.v3.host.CatalogReader\",\"minRevision\":2}],"
    "\"concurrency\":\"CONCURRENCY_CONCURRENT\","
    "\"exports\":["
#if MODE == 13
    "{\"interface\":\"hya.native.v3.bundle.Service\",\"revision\":1,\"handle\":\"42\"},"
#endif
    "{\"interface\":\"hya.native.v3.bundle.BundleApi\",\"revision\":1,\"handle\":\"9007199254740993\"}],"
    "\"registrations\":[{\"interfaceId\":401,\"handle\":\"7\",\"futureDescriptor\":{}}]}";
#endif

static int contains(hya_v3_bytes_t input, const char *text) {
    size_t len = strlen(text);
    for (size_t i = 0; i + len <= input.len; i++) {
        if (memcmp(input.ptr + i, text, len) == 0) return 1;
    }
    return 0;
}

#if MODE == 13
#include "v3_rpc.c"
#endif

static void call(void *ctx, const hya_v3_call_header_t *header,
                 hya_v3_complete_fn complete, void *user,
                 hya_v3_frame_fn frame, hya_v3_cancel_t *cancel) {
    (void)ctx;
    (void)frame;
    if (cancel) *cancel = 0;
    hya_v3_status_t status = {0};
    hya_v3_bytes_t reply = {0};
    const uint32_t encoding = MODE == 8 ? HYA_V3_ENCODING_PROTOBUF : HYA_V3_ENCODING_PROTOJSON;
    if (header->struct_size < HYA_V3_CALL_HEADER_V3_0_SIZE ||
        header->interface_id != HYA_V3_INTERFACE_HANDSHAKE || header->encoding != encoding) {
        status.code = HYA_V3_STATUS_INVALID_ARGUMENT;
    } else if (header->method_id == HYA_V3_HANDSHAKE_DESCRIBE) {
        if (MODE == 10) return;
        reply = (hya_v3_bytes_t){(const uint8_t *)description, sizeof(description) - 1};
    } else if (header->method_id == HYA_V3_HANDSHAKE_NEGOTIATE) {
        if (MODE == 11) return;
#if MODE == 8
        if (header->request.len == 0) status.code = HYA_V3_STATUS_INVALID_ARGUMENT;
#else
        if (!contains(header->request, "\"encoding\":\"ENCODING_PROTOBUF\"") ||
#if MODE == 13
            !contains(header->request, "\"granted\"") ||
#else
            contains(header->request, "\"granted\"") ||
#endif
            (!contains(header->request, "UNAVAILABLE_REASON_NOT_OFFERED") &&
             !contains(header->request, "UNAVAILABLE_REASON_REVISION_TOO_LOW"))) {
            status.code = HYA_V3_STATUS_FAILED_PRECONDITION;
        }
        reply = (hya_v3_bytes_t){(const uint8_t *)"{}", 2};
#endif
    } else {
        status.code = HYA_V3_STATUS_UNIMPLEMENTED;
    }
    complete(user, header->call_id, &status, reply, NULL);
}

struct future_host_table {
    hya_v3_host_table_t prefix;
    void (*extra)(void);
};

struct future_bundle_table {
    hya_v3_bundle_table_t prefix;
    void (*extra)(void);
};

hya_v3_status_code_t hya_v3_entry(const hya_v3_host_table_t *host,
                                 hya_v3_bundle_table_t *bundle) {
    if (host->abi_major != HYA_V3_ABI_MAJOR || host->struct_size < HYA_V3_HOST_TABLE_V3_0_SIZE ||
        bundle->struct_size < HYA_V3_BUNDLE_TABLE_V3_0_SIZE) {
        return HYA_V3_STATUS_FAILED_PRECONDITION;
    }
#if MODE == 7
    /* A newer build can run on the v3.0 host when these tail slots are absent. */
    if (host->struct_size >= sizeof(struct future_host_table)) {
        void (*extra)(void) = ((const struct future_host_table *)host)->extra;
        if (extra) extra();
    }
    if (bundle->struct_size >= sizeof(struct future_bundle_table)) {
        ((struct future_bundle_table *)bundle)->extra = NULL;
        bundle->struct_size = sizeof(struct future_bundle_table);
    } else
#endif
    {
        bundle->struct_size = HYA_V3_BUNDLE_TABLE_V3_0_SIZE;
    }
#if MODE == 13
    if (!HYA_V3_HAS_FIELD(host, hya_v3_host_table_t, release_batch_bufs))
        return HYA_V3_STATUS_FAILED_PRECONDITION;
    struct peer *peer = calloc(1, sizeof(*peer));
    peer->host = host;
    pthread_mutex_init(&peer->lock, NULL);
    pthread_cond_init(&peer->changed, NULL);
    bundle->struct_size = sizeof(*bundle);
    bundle->ctx = peer;
    bundle->cancel = cancel_call;
    bundle->grant = grant_call;
    bundle->release_handles = release_handles;
    bundle->finish = finish_peer;
    bundle->invoke = rpc_call;
    bundle->cancel_call = cancel_call;
#elif MODE == 6
    bundle->struct_size -= 1;
#elif MODE == 9
    bundle->struct_size = sizeof(*bundle) + 1;
#endif
    bundle->abi_major = MODE == 1 ? 4 : HYA_V3_ABI_MAJOR;
    bundle->bootstrap_encoding = MODE == 8 ? HYA_V3_ENCODING_PROTOBUF : HYA_V3_ENCODING_PROTOJSON;
    bundle->call = call;
    return HYA_V3_STATUS_OK;
}
