#include "hya_bundle.h"
#include <string.h>

static const uint8_t source[] = "[slab]";
static const uint8_t message_type[] = "probe.Text";

static void bundle_call(void *ctx, const hya_v3_call_header_t *header,
                        hya_v3_complete_fn complete, void *user,
                        hya_v3_frame_fn frame, hya_v3_cancel_t *cancel) {
    const hya_v3_host_table_t *host = ctx;
    hya_v3_status_t status = { .code = HYA_V3_STATUS_INVALID_ARGUMENT };
    hya_v3_bytes_t response = {0};
    hya_v3_attachments_t output = {0};
    (void)frame;
    *cancel = 0;

    if (header->struct_size >= HYA_V3_CALL_HEADER_V3_0_SIZE &&
        header->interface_id == HYA_V3_INTERFACE_TOOL_HOST &&
        header->method_id == HYA_V3_TOOL_HOST_CALL_NESTED &&
        header->attachments.len == 1) {
        const hya_v3_attachment_t *input = header->attachments.ptr;
        if (input->kind == HYA_V3_ATTACHMENT_SLAB &&
            input->bytes.len == 4 && memcmp(input->bytes.ptr, "slab", 4) == 0) {
            hya_v3_conduit_record_t record = {
                .kind = HYA_V3_CONDUIT_RECORD_DATA, .seq = 7, .payload = *input
            };
            hya_v3_conduit_batch_t batch = { &record, 1 };
            hya_v3_conduit_push_result_t pushed = {0};
            status.code = host->conduit_push(host->ctx, header->context_token, &batch, &pushed);
            if (status.code == HYA_V3_STATUS_OK && pushed.accepted != 1)
                status.code = HYA_V3_STATUS_INTERNAL;
            if (!pushed.accepted) host->release_batch_buf(host->ctx, input->slab_id);
        }
    }
    complete(user, header->call_id, &status, response, &output);
}

hya_v3_status_code_t hya_v3_entry(const hya_v3_host_table_t *host,
                                  hya_v3_bundle_table_t *bundle) {
    if (host->abi_major != HYA_V3_ABI_MAJOR ||
        host->struct_size < HYA_V3_HOST_TABLE_V3_0_SIZE ||
        bundle->struct_size < HYA_V3_BUNDLE_TABLE_V3_0_SIZE)
        return HYA_V3_STATUS_FAILED_PRECONDITION;
    *bundle = (hya_v3_bundle_table_t){
        .abi_major = HYA_V3_ABI_MAJOR, .struct_size = sizeof *bundle,
        .ctx = (void *)host, .bootstrap_encoding = HYA_V3_ENCODING_PROTOBUF,
        .call = bundle_call
    };
    return HYA_V3_STATUS_OK;
}

struct completion {
    unsigned count;
    uint64_t id;
    hya_v3_status_code_t code;
};

static void complete(void *user, uint64_t id, const hya_v3_status_t *status,
                     hya_v3_bytes_t response, const hya_v3_attachments_t *att) {
    struct completion *result = user;
    result->count++;
    result->id = id;
    result->code = att->len || response.len ? HYA_V3_STATUS_INTERNAL : status->code;
}

int drive_v3(const hya_v3_host_table_t *host) {
    hya_v3_bundle_table_t bundle = { .struct_size = HYA_V3_BUNDLE_TABLE_V3_0_SIZE - 1 };
    if (hya_v3_entry(host, &bundle) != HYA_V3_STATUS_FAILED_PRECONDITION) return 1;
    bundle.struct_size = sizeof bundle;
    if (hya_v3_entry(host, &bundle) != HYA_V3_STATUS_OK ||
        bundle.abi_major != HYA_V3_ABI_MAJOR ||
        bundle.struct_size != sizeof bundle || bundle.call == host->call) return 2;

    hya_v3_conduit_desc_t desc = {
        .struct_size = sizeof desc, .direction = HYA_V3_BUNDLE_TO_HOST,
        .delivery_class = HYA_V3_DELIVERY_LOSSLESS_ORDERED,
        .encoding = HYA_V3_ENCODING_PROTOBUF, .session_byte_cap = 4096,
        .message_type = { message_type, sizeof message_type - 1 }
    };
    hya_v3_conduit_grant_t grant;
    if (host->conduit_open(host->ctx, 1, &desc, &grant) != HYA_V3_STATUS_OK) return 3;
    hya_v3_handle_t slab;
    uint8_t *storage;
    if (host->alloc_batch_buf(host->ctx, sizeof source, &slab, &storage) != HYA_V3_STATUS_OK) return 4;
    memcpy(storage, source, sizeof source);
    hya_v3_attachment_t input = {
        .kind = HYA_V3_ATTACHMENT_SLAB, .bytes = { storage + 1, 4 },
        .slab_id = slab, .media = HYA_V3_MEDIA_TEXT
    };
    hya_v3_call_header_t header = {
        .struct_size = sizeof header, .call_id = 41,
        .interface_id = HYA_V3_INTERFACE_TOOL_HOST, .method_id = HYA_V3_TOOL_HOST_CALL_NESTED,
        .encoding = HYA_V3_ENCODING_PROTOBUF, .context_token = grant.id,
        .attachments = { &input, 1 }
    };
    hya_v3_cancel_t cancel = UINT64_MAX;
    struct completion result = {0};
    bundle.call(bundle.ctx, &header, complete, &result, NULL, &cancel);
    if (cancel || result.count != 1 || result.id != 41 || result.code != HYA_V3_STATUS_OK) return 5;

    hya_v3_conduit_batch_t batch;
    if (host->conduit_drain(host->ctx, grant.id, grant.conduit_cap, &batch) != HYA_V3_STATUS_OK ||
        batch.len != 1 || batch.ptr[0].seq != 7) return 6;
    const hya_v3_attachment_t *received = &batch.ptr[0].payload;
    if (received->kind != HYA_V3_ATTACHMENT_SLAB || received->slab_id != slab ||
        received->bytes.ptr != storage + 1 || received->bytes.len != 4 ||
        memcmp(received->bytes.ptr, "slab", 4) != 0) return 7;
    host->release_batch_buf(host->ctx, received->slab_id);
    hya_v3_conduit_close_result_t closed;
    if (host->conduit_close(host->ctx, grant.id, &closed) != HYA_V3_STATUS_OK ||
        closed.undelivered_lossless) return 8;

    header.struct_size = HYA_V3_CALL_HEADER_V3_0_SIZE - 1;
    header.call_id = 42;
    cancel = UINT64_MAX;
    bundle.call(bundle.ctx, &header, complete, &result, NULL, &cancel);
    if (cancel || result.count != 2 || result.id != 42 ||
        result.code != HYA_V3_STATUS_INVALID_ARGUMENT) return 9;
    return 0;
}
