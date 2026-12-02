#include "hya_bundle.h"

#include <ctype.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define TEXT(s) ((hya_v3_bytes_t){(const uint8_t *)(s), sizeof(s) - 1})
#define SESSION_STORE "hya.native.v3.host.SessionStore"
#define STREAM_INTERFACE 4096

enum fault {
    CLEAN, DOUBLE_COMPLETE, LATE_FRAME, OVER_CREDIT, DOUBLE_RELEASE,
    INVALID_RELEASE, UNDECLARED, UNGRANTED, FOREIGN_FREE, MISSING_TERMINAL,
    BLOCKING_INVOKE, BORROWED_OUTPUT, NO_HANDLE_RELEASE, NONEMPTY_TERMINAL
};
#ifndef CONFORMANCE_FAULT
#define CONFORMANCE_FAULT CLEAN
#endif

/* Bounded token reader for the fixture's ASCII keys and values. Unknown fields
 * can contain any JSON value. Only fields used by the fixture are interpreted. */
struct json {
    const uint8_t *cur;
    const uint8_t *end;
};

static int peek(struct json *json) {
    while (json->cur != json->end && isspace(*json->cur)) ++json->cur;
    return json->cur == json->end ? 0 : *json->cur;
}

static int take(struct json *json, int ch) {
    if (peek(json) != ch) return 0;
    ++json->cur;
    return 1;
}

static int skip(struct json *json, unsigned depth) {
    if (!depth) return 0;
    int ch = peek(json);
    if (ch == '"') {
        ++json->cur;
        while (json->cur != json->end) {
            ch = *json->cur++;
            if (ch == '"') return 1;
            if (ch == '\\' && json->cur != json->end) ++json->cur;
        }
        return 0;
    }
    if (ch == '{' || ch == '[') {
        ++json->cur;
        int end = ch == '{' ? '}' : ']';
        if (take(json, end)) return 1;
        do {
            if (ch == '{' &&
                (peek(json) != '"' || !skip(json, depth - 1) || !take(json, ':')))
                return 0;
            if (!skip(json, depth - 1)) return 0;
        } while (take(json, ','));
        return take(json, end);
    }
    const uint8_t *start = json->cur;
    while (json->cur != json->end && *json->cur &&
           !isspace(*json->cur) && !strchr(",]}", *json->cur))
        ++json->cur;
    return json->cur != start;
}

static int equal(hya_v3_bytes_t token, const char *text) {
    return token.len && token.len == strlen(text) && !memcmp(token.ptr, text, token.len);
}

static hya_v3_bytes_t value(struct json *json) {
    peek(json);
    const uint8_t *start = json->cur;
    if (!skip(json, 24)) return (hya_v3_bytes_t){0};
    return (hya_v3_bytes_t){start, (size_t)(json->cur - start)};
}

static hya_v3_bytes_t field(hya_v3_bytes_t object, const char *key) {
    if (!object.len) return (hya_v3_bytes_t){0};
    struct json json = {object.ptr, object.ptr + object.len};
    if (take(&json, '{')) {
        do {
            hya_v3_bytes_t name = value(&json);
            if (!take(&json, ':')) break;
            hya_v3_bytes_t member = value(&json);
            if (equal(name, key)) return member;
        } while (take(&json, ','));
    }
    return (hya_v3_bytes_t){0};
}

static int granted_session_store(hya_v3_bytes_t request) {
    hya_v3_bytes_t grants = field(request, "\"granted\"");
    if (!grants.len) return 0;
    struct json json = {grants.ptr, grants.ptr + grants.len};
    if (!take(&json, '[')) return 0;
    do {
        hya_v3_bytes_t grant = value(&json);
        if (equal(field(grant, "\"interface\""), "\"" SESSION_STORE "\"") &&
            equal(field(grant, "\"interfaceId\""), "1") &&
            equal(field(grant, "\"revision\""), "1"))
            return 1;
    } while (take(&json, ','));
    return 0;
}

static const char describe[] =
    "{\"bundleId\":\"test/conformance-c\",\"bundleVersion\":\"1.0.0\",\"sdk\":\"C11\","
    "\"encodings\":[\"ENCODING_PROTOJSON\"],\"concurrency\":\"CONCURRENCY_CONCURRENT\","
    "\"requires\":[{\"interface\":\"" SESSION_STORE "\",\"minRevision\":1}],"
    "\"optional\":[{\"interface\":\"hya.native.v3.host.CatalogReader\",\"minRevision\":1}],"
    "\"exports\":[{\"interface\":\"hya.native.v3.bundle.Service\",\"interfaceId\":101,"
        "\"revision\":1,\"handle\":\"1\"},"
        "{\"interface\":\"hya.conformance.Stream\",\"interfaceId\":4096,\"revision\":1,\"handle\":\"3\"}],"
    "\"registrations\":[{\"handle\":\"2\",\"interfaceId\":108,"
        "\"tool\":{\"schema\":{\"name\":\"conformance\",\"description\":\"Conformance probe\"}}}]}";

struct job {
    uint64_t id;
    hya_v3_handle_t token;
    hya_v3_bytes_t request;
    hya_v3_complete_fn complete;
    hya_v3_frame_batch_fn frame;
    void *user;
    int wait_for_cancel;
    int reverse_error;
    int stop;
};

struct peer {
    const hya_v3_host_table_t *host;
    pthread_mutex_t lock;
    pthread_cond_t changed;
    pthread_t worker;
    struct job job;
    uint64_t credits;
    uint64_t next_reverse_id;
    int cancelled;
    int negotiated;
    int started;
    int worker_started;
    int finishing;
    unsigned released;
    int reverse_done;
    uint32_t reverse_status;
};

static void reply(const struct job *job, uint32_t code, hya_v3_bytes_t response,
                  const hya_v3_attachments_t *attachments) {
    const hya_v3_status_t status = {.code = code};
    job->complete(job->user, job->id, &status, response, attachments);
}

static void reverse_complete(void *opaque, uint64_t id, const hya_v3_status_t *status,
                             hya_v3_bytes_t response, const hya_v3_attachments_t *attachments) {
    (void)id;
    (void)attachments;
    struct peer *peer = opaque;
    pthread_mutex_lock(&peer->lock);
    peer->reverse_status = status->code;
    if (status->code == HYA_V3_STATUS_OK && !equal(field(response, "\"exists\""), "true"))
        peer->reverse_status = HYA_V3_STATUS_DATA_LOSS;
    peer->reverse_done = 1;
    pthread_cond_signal(&peer->changed);
    pthread_mutex_unlock(&peer->lock);
}

static uint32_t session_exists(struct peer *peer, const struct job *job, uint32_t interface) {
    const hya_v3_host_table_t *host = peer->host;
    hya_v3_call_header_t reverse = {
        .struct_size = sizeof(reverse),
        .call_id = ++peer->next_reverse_id,
        .interface_id = interface,
        .method_id = HYA_V3_SESSION_STORE_SESSION_EXISTS,
        .encoding = HYA_V3_ENCODING_PROTOJSON,
        .context_token = job->token,
        .request = job->reverse_error ? TEXT("{\"session\":\"conformance-error\"}")
                                      : TEXT("{\"session\":\"conformance\"}"),
    };
    hya_v3_cancel_t cancel;
    peer->reverse_done = 0;
    host->call(host->ctx, &reverse, reverse_complete, peer, NULL, &cancel);
    pthread_mutex_lock(&peer->lock);
    while (!peer->reverse_done) pthread_cond_wait(&peer->changed, &peer->lock);
    uint32_t code = peer->reverse_status;
    pthread_mutex_unlock(&peer->lock);
    return code;
}

static uint32_t run_unary(struct peer *peer, const struct job *job) {
    const hya_v3_host_table_t *host = peer->host;
    if (CONFORMANCE_FAULT == FOREIGN_FREE) {
        fputs("fixture: freeing borrowed request\n", stderr);
        fflush(stderr);
        free((void *)job->request.ptr);
    }

    hya_v3_handle_t slab;
    uint8_t *bytes;
    uint32_t code = host->alloc_batch_buf(host->ctx, 16, &slab, &bytes);
    if (code != HYA_V3_STATUS_OK) return code;
    memcpy(bytes, "{\"exists\":true}", 15);
    host->release_batch_buf(host->ctx, slab);
    if (CONFORMANCE_FAULT == DOUBLE_RELEASE) host->release_batch_buf(host->ctx, slab);
    if (CONFORMANCE_FAULT == INVALID_RELEASE) host->release_batch_buf(host->ctx, UINT64_MAX);

    if (CONFORMANCE_FAULT == UNDECLARED &&
        session_exists(peer, job, HYA_V3_INTERFACE_BUNDLE_STORAGE) != HYA_V3_STATUS_UNIMPLEMENTED)
        return HYA_V3_STATUS_DATA_LOSS;
    if (CONFORMANCE_FAULT == UNGRANTED &&
        session_exists(peer, job, HYA_V3_INTERFACE_CATALOG_READER) != HYA_V3_STATUS_UNIMPLEMENTED)
        return HYA_V3_STATUS_DATA_LOSS;
    return session_exists(peer, job, HYA_V3_INTERFACE_SESSION_STORE);
}

static void send_frame(const struct job *job, hya_v3_bytes_t data) {
    job->frame(job->user, job->id, data, NULL, 2);
}

static void run_stream(struct peer *peer, const struct job *job) {
    const hya_v3_bytes_t batches[] = {TEXT("{\"items\":[1,2]}"), TEXT("{\"items\":[3,4]}")};
    for (size_t i = 0; i < sizeof(batches) / sizeof(batches[0]); ++i) {
        while (peer->credits < 2 && !peer->cancelled)
            pthread_cond_wait(&peer->changed, &peer->lock);
        if (peer->cancelled) return;
        peer->credits -= 2;
        pthread_mutex_unlock(&peer->lock);
        send_frame(job, batches[i]);
        pthread_mutex_lock(&peer->lock);
    }
}

static void *work(void *opaque) {
    struct peer *peer = opaque;
    pthread_mutex_lock(&peer->lock);
    for (;;) {
        while (!peer->job.id && !peer->finishing) pthread_cond_wait(&peer->changed, &peer->lock);
        if (peer->finishing) break;

        struct job job = peer->job;
        uint32_t code = HYA_V3_STATUS_OK;
        if (job.frame) {
            run_stream(peer, &job);
        } else if (job.wait_for_cancel) {
            while (!peer->cancelled) pthread_cond_wait(&peer->changed, &peer->lock);
            /* The request stays borrowed through the final read even after cancel. */
            hya_v3_bytes_t calls = field(job.request, "\"calls\"");
            if (!calls.len) code = HYA_V3_STATUS_DATA_LOSS;
        } else if (!job.stop) {
            pthread_mutex_unlock(&peer->lock);
            code = run_unary(peer, &job);
            pthread_mutex_lock(&peer->lock);
        }
        if (peer->cancelled && code == HYA_V3_STATUS_OK) code = HYA_V3_STATUS_CANCELLED;
        peer->job.id = 0;
        pthread_mutex_unlock(&peer->lock);

        if (!job.frame && !job.stop && code == HYA_V3_STATUS_OK) {
            if (CONFORMANCE_FAULT != MISSING_TERMINAL) {
                const hya_v3_bytes_t result = TEXT("{\"exists\":true}");
                hya_v3_attachment_t output = {
                    .kind = HYA_V3_ATTACHMENT_BORROWED, .media = HYA_V3_MEDIA_JSON,
                    .bytes = result,
                };
                if (CONFORMANCE_FAULT != BORROWED_OUTPUT) {
                    uint8_t *ptr;
                    code = peer->host->alloc_batch_buf(peer->host->ctx, result.len,
                                                     &output.slab_id, &ptr);
                    if (code == HYA_V3_STATUS_OK) {
                        memcpy(ptr, result.ptr, result.len);
                        output.bytes.ptr = ptr;
                        output.kind = HYA_V3_ATTACHMENT_SLAB;
                    }
                }
                const hya_v3_attachments_t attachments = {&output, 1};
                if (code == HYA_V3_STATUS_OK)
                    reply(&job, code, TEXT("{\"completions\":[{\"operationId\":\"check\","
                                           "\"result\":{\"output\":{\"index\":0}}}]}"), &attachments);
                else
                    reply(&job, code, TEXT("{}"), NULL);
                if (CONFORMANCE_FAULT == DOUBLE_COMPLETE) reply(&job, code, TEXT("{}"), NULL);
            }
        } else {
            reply(&job, code, job.frame && CONFORMANCE_FAULT == NONEMPTY_TERMINAL
                ? TEXT("{\"unexpected\":true}") : TEXT("{}"), NULL);
        }
        if (job.frame && CONFORMANCE_FAULT == LATE_FRAME)
            send_frame(&job, TEXT("{\"items\":[5,6]}"));
        pthread_mutex_lock(&peer->lock);
    }
    pthread_mutex_unlock(&peer->lock);
    return NULL;
}

static void cancel_call(void *opaque, uint64_t id) {
    struct peer *peer = opaque;
    pthread_mutex_lock(&peer->lock);
    if (id && peer->job.id == id) {
        peer->cancelled = 1;
        pthread_cond_signal(&peer->changed);
    }
    pthread_mutex_unlock(&peer->lock);
}

static uint32_t grant(void *opaque, uint64_t id, uint64_t credits) {
    struct peer *peer = opaque;
    uint32_t code = HYA_V3_STATUS_NOT_FOUND;
    pthread_mutex_lock(&peer->lock);
    if (id && peer->job.id == id) {
        if (!peer->job.frame) code = HYA_V3_STATUS_FAILED_PRECONDITION;
        else if (peer->cancelled) code = HYA_V3_STATUS_CANCELLED;
        else if (credits > UINT64_MAX - peer->credits) code = HYA_V3_STATUS_OUT_OF_RANGE;
        else {
            peer->credits += credits;
            code = HYA_V3_STATUS_OK;
            pthread_cond_signal(&peer->changed);
        }
    }
    pthread_mutex_unlock(&peer->lock);
    return code;
}

static uint32_t service(struct peer *peer, uint32_t method, hya_v3_bytes_t *response) {

    switch (method) {
    case HYA_V3_SERVICE_START:
        if (!peer->worker_started) {
            if (pthread_create(&peer->worker, NULL, work, peer) != 0)
                return HYA_V3_STATUS_RESOURCE_EXHAUSTED;
            peer->worker_started = 1;
        }
        peer->started = 1;
        return HYA_V3_STATUS_OK;
    case HYA_V3_SERVICE_HEALTH:
        *response = peer->started ? TEXT("{\"healthy\":true}") : TEXT("{\"healthy\":false}");
        return HYA_V3_STATUS_OK;
    default:
        return HYA_V3_STATUS_UNIMPLEMENTED;
    }
}

static void invoke(void *opaque, const hya_v3_call_header_t *header,
                   hya_v3_complete_fn complete, void *user, hya_v3_frame_batch_fn frame) {
    struct peer *peer = opaque;
    struct job job = {.id = header->call_id, .complete = complete, .user = user};
    uint32_t code = HYA_V3_STATUS_UNIMPLEMENTED;
    hya_v3_bytes_t response = TEXT("{}");

    if (header->struct_size < HYA_V3_CALL_HEADER_V3_0_SIZE ||
        header->encoding != HYA_V3_ENCODING_PROTOJSON) {
        reply(&job, HYA_V3_STATUS_INVALID_ARGUMENT, response, NULL);
        return;
    }
    pthread_mutex_lock(&peer->lock);
    if (CONFORMANCE_FAULT == BLOCKING_INVOKE &&
        header->interface_id == HYA_V3_INTERFACE_TOOL) {
        fputs("fixture: blocking inside invoke\n", stderr);
        fflush(stderr);
        for (;;) pthread_cond_wait(&peer->changed, &peer->lock);
    }
    switch (header->interface_id) {
    case HYA_V3_INTERFACE_HANDSHAKE:
        if (header->method_id == HYA_V3_HANDSHAKE_DESCRIBE) {
            code = HYA_V3_STATUS_OK;
            response = TEXT(describe);
        } else if (header->method_id == HYA_V3_HANDSHAKE_NEGOTIATE) {
            peer->negotiated = granted_session_store(header->request) &&
                equal(field(header->request, "\"encoding\""), "\"ENCODING_PROTOJSON\"");
            code = peer->negotiated ? HYA_V3_STATUS_OK : HYA_V3_STATUS_FAILED_PRECONDITION;
        }
        break;
    case HYA_V3_INTERFACE_SERVICE:
        code = HYA_V3_STATUS_INVALID_ARGUMENT;
        if (!equal(field(header->request, "\"handle\""), "\"1\"")) break;
        code = HYA_V3_STATUS_FAILED_PRECONDITION;
        if (!peer->negotiated) break;
        code = HYA_V3_STATUS_NOT_FOUND;
        if (peer->released & (1U << 1)) break;
        code = HYA_V3_STATUS_FAILED_PRECONDITION;
        if (header->method_id == HYA_V3_SERVICE_STOP && peer->started) {
            if (peer->job.id) break;
            peer->started = 0;
            job.stop = 1;
            peer->job = job;
            peer->cancelled = 0;
            /* Queue Stop behind any terminal callback still returning on the worker. */
            pthread_cond_signal(&peer->changed);
            pthread_mutex_unlock(&peer->lock);
            return;
        }
        code = service(peer, header->method_id, &response);
        break;
    case HYA_V3_INTERFACE_TOOL:
    case STREAM_INTERFACE: {
        int stream = header->interface_id == STREAM_INTERFACE;
        if (header->method_id != (stream ? 1 : HYA_V3_TOOL_SUBMIT_BATCH)) break;
        code = HYA_V3_STATUS_INVALID_ARGUMENT;
        hya_v3_bytes_t handle = field(header->request, "\"handle\"");
        if (stream) {
            if (!frame || !equal(handle, "\"3\"")) break;
        } else {
            hya_v3_bytes_t calls = field(header->request, "\"calls\"");
            if (frame || !equal(handle, "\"2\"") || !calls.len) break;
            struct json json = {calls.ptr, calls.ptr + calls.len};
            if (!take(&json, '[')) break;
            hya_v3_bytes_t item = value(&json);
            if (!take(&json, ']') ||
                !equal(field(field(item, "\"call\""), "\"tool\""), "\"conformance\"")) break;
            hya_v3_bytes_t operation = field(item, "\"operationId\"");
            job.wait_for_cancel = equal(operation, "\"wait\"");
            job.reverse_error = equal(operation, "\"reverse-error\"");
            if (!job.wait_for_cancel && !job.reverse_error && !equal(operation, "\"check\"")) break;
        }
        code = HYA_V3_STATUS_NOT_FOUND;
        if (peer->released & (1U << (stream ? 3 : 2))) break;
        code = HYA_V3_STATUS_FAILED_PRECONDITION;
        if (!peer->started) break;
        code = HYA_V3_STATUS_RESOURCE_EXHAUSTED;
        if (peer->job.id) break;
        job.frame = frame;
        job.request = header->request;
        job.token = header->context_token;
        peer->job = job;
        peer->credits = 0;
        peer->cancelled = 0;
        pthread_cond_signal(&peer->changed);
        pthread_mutex_unlock(&peer->lock);
        if (stream && CONFORMANCE_FAULT == OVER_CREDIT)
            send_frame(&job, TEXT("invalid frame payload"));
        return;
    }
    default:
        break;
    }
    pthread_mutex_unlock(&peer->lock);
    reply(&job, code, response, NULL);
}

static void call(void *opaque, const hya_v3_call_header_t *header,
                 hya_v3_complete_fn complete, void *user, hya_v3_frame_fn frame,
                 hya_v3_cancel_t *cancel) {
    (void)frame;
    if (cancel) *cancel = header->call_id;
    invoke(opaque, header, complete, user, NULL);
}

static void release_handles(void *opaque, const hya_v3_handle_t *handles, size_t len) {
    struct peer *peer = opaque;
    if (CONFORMANCE_FAULT == NO_HANDLE_RELEASE) return;
    pthread_mutex_lock(&peer->lock);
    for (size_t i = 0; i < len; ++i)
        if (handles[i] >= 1 && handles[i] <= 3) peer->released |= 1U << handles[i];
    pthread_mutex_unlock(&peer->lock);
}

static uint32_t finish(void *opaque) {
    struct peer *peer = opaque;
    pthread_mutex_lock(&peer->lock);
    if (peer->started || peer->job.id) {
        pthread_mutex_unlock(&peer->lock);
        return HYA_V3_STATUS_FAILED_PRECONDITION;
    }
    peer->finishing = 1;
    pthread_cond_signal(&peer->changed);
    pthread_mutex_unlock(&peer->lock);
    if (peer->worker_started) {
        pthread_join(peer->worker, NULL);
        if (CONFORMANCE_FAULT == MISSING_TERMINAL)
            fputs("fixture: finish joined worker\n", stderr);
    }
    pthread_cond_destroy(&peer->changed);
    pthread_mutex_destroy(&peer->lock);
    free(peer);
    return HYA_V3_STATUS_OK;
}

uint32_t hya_v3_entry(const hya_v3_host_table_t *host, hya_v3_bundle_table_t *bundle) {
    if (host->abi_major != HYA_V3_ABI_MAJOR || host->struct_size < HYA_V3_HOST_TABLE_V3_0_SIZE ||
        bundle->struct_size < HYA_V3_BUNDLE_TABLE_V3_0_SIZE)
        return HYA_V3_STATUS_FAILED_PRECONDITION;
    struct peer *peer = calloc(1, sizeof(*peer));
    if (!peer) return HYA_V3_STATUS_RESOURCE_EXHAUSTED;
    if (pthread_mutex_init(&peer->lock, NULL) != 0) {
        free(peer);
        return HYA_V3_STATUS_RESOURCE_EXHAUSTED;
    }
    if (pthread_cond_init(&peer->changed, NULL) != 0) {
        pthread_mutex_destroy(&peer->lock);
        free(peer);
        return HYA_V3_STATUS_RESOURCE_EXHAUSTED;
    }
    peer->host = host;
    if (bundle->struct_size > sizeof(*bundle)) bundle->struct_size = sizeof(*bundle);
    bundle->abi_major = HYA_V3_ABI_MAJOR;
    bundle->bootstrap_encoding = HYA_V3_ENCODING_PROTOJSON;
    bundle->ctx = peer;
    bundle->call = call;
    bundle->cancel = cancel_call;
    bundle->conduit_notify = NULL;
#define SET(field, fn) \
    if (HYA_V3_HAS_FIELD(bundle, hya_v3_bundle_table_t, field)) bundle->field = fn
    SET(grant, grant);
    SET(release_handles, release_handles);
    SET(finish, finish);
    SET(invoke, invoke);
    SET(cancel_call, cancel_call);
#undef SET
    return HYA_V3_STATUS_OK;
}
