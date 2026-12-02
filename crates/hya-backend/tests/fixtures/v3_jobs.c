#include "hya_bundle.h"
#include <stdlib.h>

struct pending {
    uint64_t id;
    void *user;
    hya_v3_complete_fn complete;
};

static void registered(void *user, uint64_t id, const hya_v3_status_t *status,
                       hya_v3_bytes_t response, const hya_v3_attachments_t *attachments) {
    (void)id;
    struct pending *pending = user;
    pending->complete(pending->user, pending->id, status, response, attachments);
    free(pending);
}

static void call(void *ctx, const hya_v3_call_header_t *header, hya_v3_complete_fn complete,
                 void *user, hya_v3_frame_fn frame, hya_v3_cancel_t *cancel) {
    (void)frame;
    if (cancel) *cancel = 0;
    if (header->interface_id == HYA_V3_INTERFACE_BACKGROUND_JOBS) {
        const hya_v3_host_table_t *host = ctx;
        struct pending *pending = malloc(sizeof(*pending));
        *pending = (struct pending){header->call_id, user, complete};
        hya_v3_cancel_t reverse_cancel;
        host->call(host->ctx, header, registered, pending, NULL, &reverse_cancel);
        return;
    }
    static const char description[] =
        "{\"bundleId\":\"acme/stop-test\",\"bundleVersion\":\"1.0.0\","
        "\"encodings\":[\"ENCODING_PROTOJSON\"],\"requires\":["
        "{\"interface\":\"hya.native.v3.host.BackgroundJobs\",\"minRevision\":2}]}";
    hya_v3_status_t status = {0};
    hya_v3_bytes_t response = {(const uint8_t *)"{}", 2};
    if (header->method_id == HYA_V3_HANDSHAKE_DESCRIBE)
        response = (hya_v3_bytes_t){(const uint8_t *)description, sizeof(description) - 1};
    complete(user, header->call_id, &status, response, NULL);
}

static hya_v3_status_code_t finish(void *ctx) {
    (void)ctx;
    return HYA_V3_STATUS_OK;
}

hya_v3_status_code_t hya_v3_entry(const hya_v3_host_table_t *host, hya_v3_bundle_table_t *bundle) {
    *bundle = (hya_v3_bundle_table_t){
        .abi_major = HYA_V3_ABI_MAJOR,
        .struct_size = sizeof(*bundle),
        .ctx = (void *)host,
        .bootstrap_encoding = HYA_V3_ENCODING_PROTOJSON,
        .call = call,
        .finish = finish,
    };
    return HYA_V3_STATUS_OK;
}
