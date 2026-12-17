/* Plain-C ABI v3 control-plane fixture. All control messages use protojson. */
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <stdlib.h>

#define JSON "{\"index\":0}"

struct extension_peer {
    const hya_v3_host_table_t *host;
    pthread_mutex_t mutex;
    int started;
    int ever_started;
    uint64_t leases[2];
    _Atomic uint64_t tool_token;
    struct invocation *workers;
    char session[80];
};

struct reverse_reply {
    const hya_v3_host_table_t *host;
    pthread_mutex_t mutex;
    pthread_cond_t ready;
    int done;
    uint32_t status;
    char response[8192];
    char attachment[1024];
};

static hya_v3_bytes_t str_bytes(const char *text) {
    return (hya_v3_bytes_t){(const uint8_t *)text, strlen(text)};
}

static int field(hya_v3_bytes_t bytes, const char *key, char *out, size_t capacity) {
    size_t width = strlen(key);
    for (size_t i = 0; i + width < bytes.len; ++i) {
        if (memcmp(bytes.ptr + i, key, width)) continue;
        const uint8_t *start = bytes.ptr + i + width;
        const uint8_t *end = memchr(start, '"', bytes.len - i - width);
        if (!end || (size_t)(end - start) >= capacity) return 0;
        memcpy(out, start, (size_t)(end - start));
        out[end - start] = 0;
        return 1;
    }
    return 0;
}

static void reverse_done(void *opaque, uint64_t id, const hya_v3_status_t *status,
                         hya_v3_bytes_t value, const hya_v3_attachments_t *attachments) {
    (void)id;
    struct reverse_reply *reply = opaque;
    pthread_mutex_lock(&reply->mutex);
    reply->status = status->code;
    if (value.len >= sizeof(reply->response)) reply->status = HYA_V3_STATUS_DATA_LOSS;
    else if (value.len) memcpy(reply->response, value.ptr, value.len);
    reply->attachment[0] = 0;
    for (size_t i = 0; attachments && i < attachments->len; ++i) {
        hya_v3_attachment_t item = attachments->ptr[i];
        if (!i && item.bytes.len < sizeof(reply->attachment)) {
            memcpy(reply->attachment, item.bytes.ptr, item.bytes.len);
            reply->attachment[item.bytes.len] = 0;
        }
        if (item.kind == HYA_V3_ATTACHMENT_SLAB)
            reply->host->release_batch_buf(reply->host->ctx, item.slab_id);
    }
    reply->done = 1;
    pthread_cond_signal(&reply->ready);
    pthread_mutex_unlock(&reply->mutex);
}

static uint32_t reverse(struct extension_peer *peer, struct reverse_reply *reply,
                        uint32_t interface, uint32_t method, uint64_t token,
                        const char *request, const char *json) {
    static _Atomic uint64_t next = 1;
    const hya_v3_attachment_t item = {
        .kind = HYA_V3_ATTACHMENT_BORROWED, .media = HYA_V3_MEDIA_JSON,
        .bytes = str_bytes(json ? json : ""),
    };
    const hya_v3_call_header_t header = {
        .struct_size = sizeof(header), .call_id = atomic_fetch_add(&next, 1),
        .interface_id = interface, .method_id = method,
        .encoding = HYA_V3_ENCODING_PROTOJSON, .context_token = token,
        .request = str_bytes(request), .attachments = {&item, json ? 1 : 0},
    };
    *reply = (struct reverse_reply){.host = peer->host};
    pthread_mutex_init(&reply->mutex, NULL);
    pthread_cond_init(&reply->ready, NULL);
    peer->host->call(peer->host->ctx, &header, reverse_done, reply, NULL, NULL);
    pthread_mutex_lock(&reply->mutex);
    while (!reply->done) pthread_cond_wait(&reply->ready, &reply->mutex);
    pthread_mutex_unlock(&reply->mutex);
    pthread_cond_destroy(&reply->ready);
    pthread_mutex_destroy(&reply->mutex);
    return reply->status;
}

static int release(struct extension_peer *peer, size_t i) {
    struct reverse_reply reply;
    char request[96];
    snprintf(request, sizeof(request), "{\"lease\":\"%llu\"}", (unsigned long long)peer->leases[i]);
    if (reverse(peer, &reply, HYA_V3_INTERFACE_BUSY_LEASES, HYA_V3_BUSY_LEASES_RELEASE, 0, request, NULL))
        return 0;
    peer->leases[i] = 0;
    return 1;
}

static int acquire(struct extension_peer *peer, size_t i) {
    struct reverse_reply reply;
    char request[148], id[32];
    snprintf(request, sizeof(request), "{\"serviceHandle\":\"42\",\"session\":\"%s\"}", peer->session);
    if (reverse(peer, &reply, HYA_V3_INTERFACE_BUSY_LEASES, HYA_V3_BUSY_LEASES_ACQUIRE, 0, request, NULL) ||
        !field(str_bytes(reply.response), "\"lease\":\"", id, sizeof(id)))
        return 0;
    peer->leases[i] = strtoull(id, NULL, 10);
    return peer->leases[i] != 0;
}

static int tool_probe(struct extension_peer *peer, const hya_v3_call_header_t *header,
                      char *result, size_t result_capacity) {
    struct reverse_reply reply;
    char token[32], operation[80], reservation[32], request[512];
    uint64_t context = header->context_token;
    if (!context || !field(header->request, "\"contextToken\":\"", token, sizeof(token)) ||
        strtoull(token, NULL, 10) != context ||
        !field(header->request, "\"operationId\":\"", operation, sizeof(operation)) ||
        !contains(header->request, "\"callId\":\"") ||
        !contains(header->request, "\"messageId\":\"") ||
        !contains(header->request, "\"guidance\":\"fixture guidance\"") ||
        !contains(header->request, "\"fence\":{"))
        return 0;
    peer->tool_token = context;
    if (reverse(peer, &reply, HYA_V3_INTERFACE_TOOL_HOST, HYA_V3_TOOL_HOST_READ_CONTEXT,
                context, "{}", NULL) ||
        !strstr(reply.response, "\"workspaceRoots\":[") || !strstr(reply.response, "\"parentSession\":") ||
        !strstr(reply.response, "\"roster\":[{\"name\":\"worker\""))
        return 0;
    if (reverse(peer, &reply, HYA_V3_INTERFACE_TOOL_HOST, HYA_V3_TOOL_HOST_APPLY_EFFECTS,
                context,
                "{\"effects\":["
                "{\"effectId\":\"1\",\"permission\":{\"action\":{\"name\":\"fixture-check\"},"
                "\"resource\":{\"kind\":\"any\"},\"interactive\":true}},"
                "{\"effectId\":\"2\",\"ask\":{\"questions\":[{\"question\":\"Continue?\",\"header\":\"Fixture\"}]}},"
                "{\"effectId\":\"3\",\"reserveFiles\":{\"paths\":[\"b3duZWQudHh0\"]}}]}",
                NULL) || !strstr(reply.response, "PERMISSION_DECISION_ALLOW_ONCE") ||
        !strstr(reply.response, "\"freeText\":\"approved\"") ||
        !field(str_bytes(reply.response), "\"token\":\"", reservation, sizeof(reservation)))
        return 0;
    snprintf(request, sizeof(request),
             "{\"effects\":[{\"postWrite\":{\"reservationToken\":\"%s\",\"path\":\"b3RoZXIudHh0\"}},"
             "{\"postWrite\":{\"reservationToken\":\"%s\",\"path\":\"b3duZWQudHh0\"}},"
             "{\"releaseReservation\":\"%s\"}]}", reservation, reservation, reservation);
    if (reverse(peer, &reply, HYA_V3_INTERFACE_TOOL_HOST, HYA_V3_TOOL_HOST_APPLY_EFFECTS,
                context, request, NULL) ||
        !strstr(reply.response, "outside this reservation") ||
        !strstr(reply.response, "\"modified\":true") || !strstr(reply.response, "\"released\":{}"))
        return 0;
    if (reverse(peer, &reply, HYA_V3_INTERFACE_TOOL_HOST, HYA_V3_TOOL_HOST_CALL_NESTED, context,
                "{\"tool\":\"claim_probe\",\"arguments\":" JSON "}", "{}") ||
        strcmp(reply.attachment, "\"nested-after-hook\""))
        return 0;
    char artifact[128];
    if (reverse(peer, &reply, HYA_V3_INTERFACE_TOOL_HOST, HYA_V3_TOOL_HOST_STORE_ARTIFACT,
                context, "{\"mediaType\":\"application/json\",\"body\":" JSON "}", "{\"kept\":true}") ||
        !field(str_bytes(reply.response), "\"uri\":\"", artifact, sizeof(artifact)))
        return 0;
    snprintf(request, sizeof(request), "{\"effects\":[{\"readUri\":\"%s\"}]}", artifact);
    if (reverse(peer, &reply, HYA_V3_INTERFACE_TOOL_HOST, HYA_V3_TOOL_HOST_APPLY_EFFECTS,
                context, request, NULL) || strcmp(reply.attachment, "{\"kept\":true}"))
        return 0;
    snprintf(result, result_capacity, "{\"completions\":[{\"operationId\":\"%s\",\"result\":{\"output\":" JSON "}}]}", operation);
    return 1;
}

static void extensions_dispatch(void *opaque, const hya_v3_call_header_t *header,
                            hya_v3_complete_fn complete, void *user, hya_v3_frame_fn frame,
                            hya_v3_cancel_t *cancel) {
    (void)frame;
    if (cancel) *cancel = 0;
    if (header->interface_id == HYA_V3_INTERFACE_HANDSHAKE) {
        call(opaque, header, complete, user, NULL, NULL);
        return;
    }
    struct extension_peer *peer = opaque;
    struct reverse_reply reverse_reply;
    hya_v3_status_t status = {0};
    const char *response = "{}";
    char result[512], session[80];
    hya_v3_attachment_t output = {.kind = HYA_V3_ATTACHMENT_BORROWED, .media = HYA_V3_MEDIA_JSON};
    int valid = header->encoding == HYA_V3_ENCODING_PROTOJSON;
    int serialized = header->interface_id == HYA_V3_INTERFACE_SERVICE ||
                     header->interface_id == HYA_V3_INTERFACE_BUNDLE_API;
    if (serialized) pthread_mutex_lock(&peer->mutex);
    switch (header->interface_id) {
    case HYA_V3_INTERFACE_SERVICE:
        valid &= contains(header->request, "\"handle\":\"42\"");
        switch (header->method_id) {
        case HYA_V3_SERVICE_START:
            valid &= !peer->started;
            peer->started = peer->ever_started = 1;
            break;
        case HYA_V3_SERVICE_HEALTH:
            response = peer->started ? "{\"healthy\":true,\"status\":\"ready\"}" : "{\"status\":\"stopped\"}";
            break;
        case HYA_V3_SERVICE_CANCEL_SESSION:
            valid &= field(header->request, "\"session\":\"", session, sizeof(session));
            if (valid && !strcmp(session, peer->session) && (peer->leases[0] || peer->leases[1])) {
                response = "{\"signalled\":true}";
                for (size_t i = 0; i < 2; ++i)
                    if (peer->leases[i]) valid &= release(peer, i);
            }
            break;
        case HYA_V3_SERVICE_WAIT_SESSION_IDLE:
            valid &= field(header->request, "\"session\":\"", session, sizeof(session));
            if (valid && !strcmp(session, peer->session)) valid &= !peer->leases[0] && !peer->leases[1];
            break;
        case HYA_V3_SERVICE_STOP:
            valid &= peer->started;
            peer->started = 0;
            break;
        default: valid = 0;
        }
        break;
    case HYA_V3_INTERFACE_BUNDLE_API:
        valid &= contains(header->request, "\"handle\":\"43\"");
        if (contains(header->request, "\"api\":\"echo\"")) {
            valid &= !reverse(peer, &reverse_reply, HYA_V3_INTERFACE_CATALOG_READER,
                              HYA_V3_CATALOG_READER_RESOLVE_SCOPE_CATALOG, 0, "{}", NULL) &&
                     strstr(reverse_reply.response, "acme/v3-demo");
            if (contains(header->request, "\"query\":"))
                valid &= contains(header->request, "\"q\":\"keep\"") && peer->started;
            else valid &= !peer->ever_started;
            if (header->attachments.len == 1) {
                valid &= header->attachments.ptr[0].media == HYA_V3_MEDIA_JSON;
                response = "{\"status\":207,\"body\":" JSON "}";
                output.bytes = header->attachments.ptr[0].bytes;
            } else {
                valid &= !contains(header->request, "\"body\":");
                response = "{\"status\":204}";
            }
        } else if (contains(header->request, "\"api\":\"busy\"")) {
            valid &= peer->started && !peer->leases[0] && !peer->leases[1];
            valid &= field(header->request, "\"session\":\"", peer->session, sizeof(peer->session));
            valid = valid && acquire(peer, 0) && acquire(peer, 1);
            response = "{\"status\":204}";
        } else if (contains(header->request, "\"api\":\"release\"")) {
            valid = valid && peer->leases[0] && release(peer, 0);
            response = "{\"status\":204}";
        } else if (contains(header->request, "\"api\":\"context\"")) {
            valid = valid && peer->tool_token &&
                reverse(peer, &reverse_reply, HYA_V3_INTERFACE_TOOL_HOST, HYA_V3_TOOL_HOST_READ_CONTEXT,
                        peer->tool_token, "{}", NULL) == HYA_V3_STATUS_OK &&
                strstr(reverse_reply.response, "\"workspaceRoots\":[");
            response = "{\"status\":204}";
        } else if (contains(header->request, "\"api\":\"stale\"")) {
            valid = valid && peer->tool_token &&
                reverse(peer, &reverse_reply, HYA_V3_INTERFACE_TOOL_HOST, HYA_V3_TOOL_HOST_READ_CONTEXT,
                        peer->tool_token, "{}", NULL) == HYA_V3_STATUS_PERMISSION_DENIED;
            response = "{\"status\":204}";
        } else {
            valid = 0;
        }
        break;
    case HYA_V3_INTERFACE_DRIVER:
        valid &= header->method_id == HYA_V3_DRIVER_RUN && header->context_token &&
                 contains(header->request, "\"handle\":\"44\"") && header->attachments.len == 1;
        response = "{\"stdout\":\"fixture driver\",\"exitCode\":7}";
        break;
    case HYA_V3_INTERFACE_URI_HANDLER:
        valid &= contains(header->request, "\"handle\":\"45\"") &&
                 contains(header->request, "\"uri\":\"fixture://data\"") &&
                 contains(header->request, "\"fence\":{");
        if (header->method_id == HYA_V3_URI_HANDLER_READ) {
            response = "{\"body\":" JSON ",\"mediaType\":\"text/plain\"}";
            output.media = HYA_V3_MEDIA_TEXT;
            output.bytes = str_bytes("fixture URI");
        } else if (header->method_id == HYA_V3_URI_HANDLER_WRITE) {
            valid &= header->attachments.len == 1 && contains(header->attachments.ptr[0].bytes, "sample");
            response = "{\"result\":" JSON "}";
            output.bytes = str_bytes("{\"ok\":true}");
        } else valid = 0;
        break;
    case HYA_V3_INTERFACE_TOOL:
        valid = valid && header->method_id == HYA_V3_TOOL_SUBMIT_BATCH &&
                tool_probe(peer, header, result, sizeof(result));
        response = result;
        output.bytes = str_bytes("\"fixture complete\"");
        break;
    default: valid = 0;
    }
    if (serialized) pthread_mutex_unlock(&peer->mutex);
    if (!valid) status.code = HYA_V3_STATUS_FAILED_PRECONDITION;
    hya_v3_attachments_t table = {&output, 1};
    // Borrowed outputs backed by input slabs must stay live through completion.
    // Transfer the original input slab back when echoing it.
    int echo = valid && output.bytes.len && header->attachments.len &&
        output.bytes.ptr == header->attachments.ptr[0].bytes.ptr;
    if (echo) output = header->attachments.ptr[0];
    for (size_t i = 0; i < header->attachments.len; ++i) {
        const hya_v3_attachment_t *input = &header->attachments.ptr[i];
        if (!(i == 0 && echo) && input->kind == HYA_V3_ATTACHMENT_SLAB)
            peer->host->release_batch_buf(peer->host->ctx, input->slab_id);
    }
    complete(user, header->call_id, &status, str_bytes(valid ? response : "{}"),
             valid && output.bytes.len ? &table : NULL);
}

struct invocation {
    struct invocation *next;
    struct extension_peer *peer;
    hya_v3_call_header_t header;
    hya_v3_complete_fn complete;
    void *user;
    pthread_t worker;
};

static void *run_extension(void *opaque) {
    const struct invocation *call = opaque;
    extensions_dispatch(call->peer, &call->header, call->complete, call->user, NULL, NULL);
    return NULL;
}

static void extensions_call(void *opaque, const hya_v3_call_header_t *header,
                            hya_v3_complete_fn complete, void *user, hya_v3_frame_fn frame,
                            hya_v3_cancel_t *cancel) {
    if (header->interface_id == HYA_V3_INTERFACE_HANDSHAKE) {
        call(opaque, header, complete, user, frame, cancel);
        return;
    }
    if (cancel) *cancel = 0;
    struct extension_peer *peer = opaque;
    struct invocation *pending = malloc(sizeof(*pending));
    *pending = (struct invocation){.peer = peer, .header = *header, .complete = complete, .user = user};
    pthread_mutex_lock(&peer->mutex);
    pending->next = peer->workers;
    peer->workers = pending;
    if (pthread_create(&pending->worker, NULL, run_extension, pending)) abort();
    pthread_mutex_unlock(&peer->mutex);
}

static uint32_t extensions_finish(void *opaque) {
    struct extension_peer *peer = opaque;
    if (peer->started) return HYA_V3_STATUS_FAILED_PRECONDITION;
    while (peer->workers) {
        struct invocation *call = peer->workers;
        pthread_join(call->worker, NULL);
        peer->workers = call->next;
        free(call);
    }
    pthread_mutex_destroy(&peer->mutex);
    free(peer);
    return HYA_V3_STATUS_OK;
}
