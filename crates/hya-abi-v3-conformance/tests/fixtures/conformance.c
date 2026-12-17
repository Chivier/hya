#include "hya_bundle.h"

#include <ctype.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define TEXT(s) ((hya_v3_bytes_t){(const uint8_t *)(s), sizeof(s) - 1})
#define SESSION_STORE "hya.native.v3.host.SessionStore"
#define STREAM_INTERFACE 4096
#define SERVICE_HANDLE "\"18446744073709551615\""
static const uint8_t conduit_bytes[] = {0xff, 0, 0xc0};

enum fault {
    CLEAN, DOUBLE_COMPLETE, LATE_FRAME, OVER_CREDIT, DOUBLE_RELEASE,
    INVALID_RELEASE, UNDECLARED, UNGRANTED, FOREIGN_FREE, MISSING_TERMINAL,
    BLOCKING_INVOKE, BORROWED_OUTPUT, NO_HANDLE_RELEASE, NONEMPTY_TERMINAL, MISSING_CALL, PARTIAL_BINARY,
    PARTIAL_JSON
};
#ifndef CONFORMANCE_FAULT
static enum fault active_fault(void) {
    const char *env = getenv("HYA_CONFORMANCE_FAULT");
    if (!env || !*env || !strcmp(env, "CLEAN")) return CLEAN;
    if (!strcmp(env, "DOUBLE_COMPLETE")) return DOUBLE_COMPLETE;
    if (!strcmp(env, "LATE_FRAME")) return LATE_FRAME;
    if (!strcmp(env, "OVER_CREDIT")) return OVER_CREDIT;
    if (!strcmp(env, "DOUBLE_RELEASE")) return DOUBLE_RELEASE;
    if (!strcmp(env, "INVALID_RELEASE")) return INVALID_RELEASE;
    if (!strcmp(env, "UNDECLARED")) return UNDECLARED;
    if (!strcmp(env, "UNGRANTED")) return UNGRANTED;
    if (!strcmp(env, "FOREIGN_FREE")) return FOREIGN_FREE;
    if (!strcmp(env, "MISSING_TERMINAL")) return MISSING_TERMINAL;
    if (!strcmp(env, "BLOCKING_INVOKE")) return BLOCKING_INVOKE;
    if (!strcmp(env, "BORROWED_OUTPUT")) return BORROWED_OUTPUT;
    if (!strcmp(env, "NO_HANDLE_RELEASE")) return NO_HANDLE_RELEASE;
    if (!strcmp(env, "NONEMPTY_TERMINAL")) return NONEMPTY_TERMINAL;
    if (!strcmp(env, "MISSING_CALL")) return MISSING_CALL;
    if (!strcmp(env, "PARTIAL_BINARY")) return PARTIAL_BINARY;
    if (!strcmp(env, "PARTIAL_JSON")) return PARTIAL_JSON;
    return CLEAN;
}
#define CONFORMANCE_FAULT (active_fault())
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

#define STRINGIFY_VALUE(n) #n
#define STRINGIFY(n) STRINGIFY_VALUE(n)
#ifndef CONFORMANCE_SESSION_MIN_REVISION
#define CONFORMANCE_SESSION_MIN_REVISION 1
#endif
#define CATALOG_READER "hya.native.v3.host.CatalogReader"

static int has_grant(hya_v3_bytes_t request, const char *name, const char *id, unsigned minimum) {
    hya_v3_bytes_t grants = field(request, "\"granted\"");
    if (!grants.len) return 0;
    struct json json = {grants.ptr, grants.ptr + grants.len};
    if (!take(&json, '[')) return 0;
    do {
        hya_v3_bytes_t grant = value(&json);
        hya_v3_bytes_t revision = field(grant, "\"revision\"");
        if (equal(field(grant, "\"interface\""), name) &&
            equal(field(grant, "\"interfaceId\""), id) && revision.len && revision.len <= 10) {
            char decimal[11] = {0};
            memcpy(decimal, revision.ptr, revision.len);
            if (strtoul(decimal, NULL, 10) >= minimum) return 1;
        }
    } while (take(&json, ','));
    return 0;
}

static const char describe[] =
    "{\"bundleId\":\"test/conformance-c\",\"bundleVersion\":\"1.0.0\",\"sdk\":\"C11\","
    "\"encodings\":[\"ENCODING_PROTOJSON\"],\"concurrency\":\"CONCURRENCY_CONCURRENT\","
    "\"requires\":[{\"interface\":\"" SESSION_STORE "\",\"minRevision\":" STRINGIFY(CONFORMANCE_SESSION_MIN_REVISION) "}],"
    "\"optional\":[{\"interface\":\"" CATALOG_READER "\",\"minRevision\":2}],"
    "\"exports\":[{\"interface\":\"hya.native.v3.bundle.Service\",\"interfaceId\":101,"
        "\"revision\":1,\"handle\":" SERVICE_HANDLE "},"
        "{\"interface\":\"hya.conformance.Stream\",\"interfaceId\":4096,\"revision\":1,\"handle\":\"3\"}],"
    "\"registrations\":[{\"handle\":\"2\",\"interfaceId\":108,"
        "\"tool\":{\"schema\":{\"name\":\"conformance\",\"description\":\"Conformance probe\"}}}],"
    "\"futureField\":{\"nested\":[1,true,null]}}";

struct job {
    uint64_t id;
    hya_v3_handle_t token;
    hya_v3_bytes_t request;
    hya_v3_bytes_t arguments;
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
    int catalog_available;
    int started;
    int worker_started;
    int finishing;
    unsigned released;
    hya_v3_handle_t readable;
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
                                      : TEXT("{\"session\":\"conformance\",\"futureField\":[true,null]}"),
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
                const hya_v3_bytes_t result = job.arguments;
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

static void conduit_notify(void *opaque, hya_v3_handle_t id, uint32_t edge) {
    struct peer *peer = opaque;
    if (edge == HYA_V3_CONDUIT_READABLE) {
        pthread_mutex_lock(&peer->lock);
        peer->readable = id;
        pthread_cond_broadcast(&peer->changed);
        pthread_mutex_unlock(&peer->lock);
    }
}

static uint32_t exercise_conduit(struct peer *peer, const hya_v3_call_header_t *header,
                                 char *response, size_t capacity) {
    const hya_v3_host_table_t *host = peer->host;
    if (!HYA_V3_HAS_FIELD(host, hya_v3_host_table_t, conduit_drain_batch) ||
        !host->conduit_open_batch || !host->conduit_push_batch || !host->conduit_drain_batch)
        return HYA_V3_STATUS_UNIMPLEMENTED;
    hya_v3_handle_t id = 0;
    uint32_t status;
    if (header->method_id <= 4) {
        if (!equal(field(header->request, "\"handle\""), "\"3\""))
            return HYA_V3_STATUS_INVALID_ARGUMENT;
        const hya_v3_conduit_config_t config = {
            .struct_size = sizeof(config),
            .direction = header->method_id == 3 ? HYA_V3_BUNDLE_TO_HOST : HYA_V3_HOST_TO_BUNDLE,
            .delivery_class = HYA_V3_DELIVERY_LOSSLESS_ORDERED, .record_kind = 1,
            .session_byte_cap = 1024, .global_byte_cap = 2048,
            .session_record_cap = 2, .global_record_cap = 4,
        };
        status = host->conduit_open_batch(host->ctx, header->context_token, &config, &id);
        if (status != HYA_V3_STATUS_OK) return status;
        if (header->method_id == 3) {
            hya_v3_conduit_record_header_t items[2] = {
                {.header_size = sizeof(items[0]), .kind = 1, .session_id = 1,
                 .seq = UINT64_MAX - 1, .slab_offset = 1, .payload_len = sizeof(conduit_bytes)},
                {.header_size = sizeof(items[0]), .kind = 1, .session_id = 1, .seq = UINT64_MAX},
            };
            uint8_t *slab;
            status = host->alloc_batch_buf(host->ctx, 1 + sizeof(conduit_bytes), &items[0].slab_id, &slab);
            if (status != HYA_V3_STATUS_OK) return status;
            memcpy(slab + 1, conduit_bytes, sizeof(conduit_bytes));
            hya_v3_conduit_push_batch_result_t pushed;
            status = host->conduit_push_batch(host->ctx, id, items, 2, sizeof(items[0]), &pushed);
            if (pushed.consumed == 0) host->release_batch_buf(host->ctx, items[0].slab_id);
            if (status != HYA_V3_STATUS_OK || pushed.consumed != 2) return HYA_V3_STATUS_DATA_LOSS;
        }
        snprintf(response, capacity, "{\"id\":\"%llu\"}", (unsigned long long)id);
        return HYA_V3_STATUS_OK;
    }

    hya_v3_bytes_t token = field(header->request, "\"id\"");
    if (token.len < 3 || token.len > 22 || token.ptr[0] != '"' || token.ptr[token.len - 1] != '"')
        return HYA_V3_STATUS_INVALID_ARGUMENT;
    char decimal[21] = {0};
    memcpy(decimal, token.ptr + 1, token.len - 2);
    id = strtoull(decimal, NULL, 10);
    if (header->method_id == 5) {
        while (peer->readable != id) pthread_cond_wait(&peer->changed, &peer->lock);
        hya_v3_conduit_read_t items[2];
        size_t len = 0;
        status = host->conduit_drain_batch(host->ctx, id, 1, items, 2, &len);
        if (status != HYA_V3_STATUS_OK) return status;
        if (len != 2 || items[0].header.seq != UINT64_MAX - 1 || items[1].header.seq != UINT64_MAX ||
            items[0].payload.len != sizeof(conduit_bytes) || items[1].header.slab_id != 0 ||
            memcmp(items[0].payload.ptr, conduit_bytes, sizeof(conduit_bytes)) != 0)
            return HYA_V3_STATUS_DATA_LOSS;
        host->release_batch_bufs(host->ctx, &items[0].header.slab_id, 1);
    }
    hya_v3_conduit_close_result_t closed;
    status = host->conduit_close(host->ctx, id, &closed);
    if (status != HYA_V3_STATUS_OK) return status;
    return closed.undelivered_lossless == 0 ? HYA_V3_STATUS_OK : HYA_V3_STATUS_DATA_LOSS;
}

static void invoke(void *opaque, const hya_v3_call_header_t *header,
                   hya_v3_complete_fn complete, void *user, hya_v3_frame_batch_fn frame) {
    struct peer *peer = opaque;
    struct job job = {.id = header->call_id, .complete = complete, .user = user};
    uint32_t code = HYA_V3_STATUS_UNIMPLEMENTED;
    hya_v3_bytes_t response = TEXT("{}");
    char conduit_reply[48];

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
            peer->negotiated = has_grant(header->request, "\"" SESSION_STORE "\"", "1", CONFORMANCE_SESSION_MIN_REVISION) &&
                equal(field(header->request, "\"encoding\""), "\"ENCODING_PROTOJSON\"");
            peer->catalog_available = has_grant(header->request, "\"" CATALOG_READER "\"", "6", 2);
            code = peer->negotiated ? HYA_V3_STATUS_OK : HYA_V3_STATUS_FAILED_PRECONDITION;
        }
        break;
    case HYA_V3_INTERFACE_SERVICE:
        code = HYA_V3_STATUS_INVALID_ARGUMENT;
        if (!equal(field(header->request, "\"handle\""), SERVICE_HANDLE)) break;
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
        if (header->method_id == HYA_V3_SERVICE_CANCEL_SESSION ||
            header->method_id == HYA_V3_SERVICE_WAIT_SESSION_IDLE) {
            code = equal(field(header->request, "\"session\""), "\"idle\"")
                ? HYA_V3_STATUS_OK : HYA_V3_STATUS_INVALID_ARGUMENT;
        } else {
            code = service(peer, header->method_id, &response);
        }
        break;
    case HYA_V3_INTERFACE_TOOL:
    case STREAM_INTERFACE: {
        int stream = header->interface_id == STREAM_INTERFACE;
        if (stream && header->method_id >= 2 && header->method_id <= 7) {
            if (!peer->started || (peer->released & (1U << 3))) {
                code = HYA_V3_STATUS_FAILED_PRECONDITION;
            } else if (header->method_id == 2) {
                hya_v3_bytes_t epoch = field(header->request, "\"epoch\"");
                hya_v3_bytes_t expiry = field(header->request, "\"expiresAtMillis\"");
                code = HYA_V3_STATUS_INVALID_ARGUMENT;
                if ((equal(epoch, SERVICE_HANDLE) || equal(epoch, "18446744073709551615")) &&
                    (equal(expiry, "\"-9223372036854775808\"") ||
                     equal(expiry, "-9223372036854775808"))) {
                    response = TEXT("{\"session\":\"conformance\",\"epoch\":" SERVICE_HANDLE ","
                                    "\"expiresAtMillis\":\"-9223372036854775808\",\"futureField\":[true]}");
                    code = HYA_V3_STATUS_OK;
                }
            } else if (header->method_id == 7) {
                code = peer->catalog_available ? HYA_V3_STATUS_OK : HYA_V3_STATUS_UNIMPLEMENTED;
            } else {
                code = exercise_conduit(peer, header, conduit_reply, sizeof(conduit_reply));
                if (code == HYA_V3_STATUS_OK && header->method_id <= 4)
                    response = (hya_v3_bytes_t){(const uint8_t *)conduit_reply, strlen(conduit_reply)};
            }
            break;
        }
        if (!stream && header->method_id == HYA_V3_TOOL_CANCEL_OPERATION) {
            code = HYA_V3_STATUS_NOT_FOUND;
            if (!(peer->released & (1U << 2)) && peer->job.wait_for_cancel && peer->job.id &&
                equal(field(header->request, "\"handle\""), "\"2\"") &&
                equal(field(header->request, "\"operationId\""), "\"wait\"")) {
                peer->cancelled = 1;
                pthread_cond_signal(&peer->changed);
                code = HYA_V3_STATUS_OK;
            }
            break;
        }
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
            hya_v3_bytes_t arguments = field(field(item, "\"call\""), "\"arguments\"");
            if (!equal(arguments, "{}") || header->attachments.len != 1 ||
                header->attachments.ptr[0].media != HYA_V3_MEDIA_JSON) break;
            job.arguments = header->attachments.ptr[0].bytes;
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
        if (handles[i] == UINT64_MAX) peer->released |= 1U << 1;
        else if (handles[i] == 2 || handles[i] == 3) peer->released |= 1U << handles[i];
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

#ifdef HYA_TEST_BINARY_DRIVER
/* The Rust integration test calls both halves directly to check the C
 * calling convention. No service registration is needed for this probe. */
static uint32_t binary_driver(void *ctx, uint64_t handle, uint32_t phase,
                              hya_v3_bytes_t schema, hya_v3_bytes_t provider,
                              hya_v3_bytes_t data, hya_v3_binary_emit_fn emit, void *user) {
    if (!ctx || handle != UINT64_MAX || schema.len != 32 || data.len != 3)
        return HYA_V3_STATUS_INVALID_ARGUMENT;
    uint8_t result[] = {data.ptr[2], data.ptr[1], data.ptr[0]};
    if (phase == HYA_V3_BINARY_BEGIN && provider.len == 0) {
        /* InvokeCapabilityRequest.exact = {namespace:"a", operation:"b",
         * major:1, revision:2, schema_sha256:schema}. Separate payload. */
        uint8_t route[46] = {10,44,10,1,'a',18,1,'b',24,1,32,2,42,32};
        memcpy(route + 14, schema.ptr, 32);
        emit(user, (hya_v3_bytes_t){route, sizeof(route)}, (hya_v3_bytes_t){result, sizeof(result)});
    } else if (phase == HYA_V3_BINARY_FINISH && equal(provider, "test/provider")) {
        emit(user, (hya_v3_bytes_t){0}, (hya_v3_bytes_t){result, sizeof(result)});
    } else {
        return HYA_V3_STATUS_INVALID_ARGUMENT;
    }
    return HYA_V3_STATUS_OK;
}
#endif

#ifdef HYA_TEST_JSON_DRIVER
static uint32_t json_driver(void *ctx, uint64_t handle, uint32_t phase, uint32_t status,
                            hya_v3_bytes_t provider, hya_v3_bytes_t data,
                            hya_v3_json_get_fn get, hya_v3_binary_emit_fn emit, void *user) {
    if (!ctx || handle != UINT64_MAX) return HYA_V3_STATUS_INVALID_ARGUMENT;
    if (phase == HYA_V3_JSON_BEGIN && get && status == HYA_V3_STATUS_OK &&
        provider.len == 0 && data.len == 0) {
        hya_v3_bytes_t text = {0}, other = {0};
        if (get(user, TEXT("text"), &text) != HYA_V3_JSON_TEXT ||
            get(user, TEXT("enabled"), &other) != HYA_V3_JSON_TRUE)
            return HYA_V3_STATUS_UNIMPLEMENTED;
        /* Same exact route as the binary fixture, with a distinct digest. */
        uint8_t route[46] = {10,44,10,1,'a',18,1,'b',24,1,32,2,42,32};
        memset(route + 14, 0x5a, 32);
        emit(user, (hya_v3_bytes_t){route, sizeof(route)}, text);
    } else if (phase == HYA_V3_JSON_FINISH && !get && status == HYA_V3_STATUS_OK &&
               equal(provider, "test/provider") && equal(data, "ok")) {
        emit(user, (hya_v3_bytes_t){0}, TEXT("\"ok\""));
    } else if (phase == HYA_V3_JSON_FINISH && !get &&
               status == HYA_V3_STATUS_PERMISSION_DENIED && !provider.len && !data.len) {
        emit(user, (hya_v3_bytes_t){0}, TEXT("false"));
    } else {
        return HYA_V3_STATUS_INVALID_ARGUMENT;
    }
    return HYA_V3_STATUS_OK;
}
#endif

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
    bundle->call = CONFORMANCE_FAULT == MISSING_CALL ? NULL : call;
    bundle->cancel = cancel_call;
    bundle->conduit_notify = conduit_notify;
#define SET(field, fn) \
    if (HYA_V3_HAS_FIELD(bundle, hya_v3_bundle_table_t, field)) bundle->field = fn
    SET(grant, grant);
    SET(release_handles, release_handles);
    SET(finish, finish);
    SET(invoke, invoke);
    SET(cancel_call, cancel_call);
#ifdef HYA_TEST_BINARY_DRIVER
    SET(binary_driver, binary_driver);
#endif
#ifdef HYA_TEST_JSON_DRIVER
    SET(json_driver, json_driver);
    if (CONFORMANCE_FAULT == PARTIAL_JSON &&
        bundle->struct_size == offsetof(hya_v3_bundle_table_t, json_driver) + 1)
        bundle->json_driver = NULL;
#endif
    /* Fault injection runs only with the worker's full backing allocation. */
    if (CONFORMANCE_FAULT == PARTIAL_BINARY &&
        bundle->struct_size == offsetof(hya_v3_bundle_table_t, binary_driver) + 1)
        bundle->binary_driver = NULL;
#undef SET
    return HYA_V3_STATUS_OK;
}
