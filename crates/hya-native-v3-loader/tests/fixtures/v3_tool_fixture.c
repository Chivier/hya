#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>

#define TOOL_BATCH_MAX 128

struct parked_batch {
    struct parked_batch *next;
    struct tool_peer *peer;
    uint64_t conduit;
    uint64_t tokens[TOOL_BATCH_MAX];
    size_t count;
    pthread_t worker;
    int running;
};

struct tool_peer {
    const hya_v3_host_table_t *host;
    pthread_mutex_t mutex;
    pthread_mutex_t cancelling;
    pthread_cond_t changed;
    struct parked_batch *parked;
    uint64_t awaiting_terminal[256]; /* cancellation fixture input size */
    size_t awaiting_count;
    int bad_terminal;
};

static void *wait_for_cancel(void *opaque) {
    struct parked_batch *batch = opaque;
    struct tool_peer *peer = batch->peer;
    pthread_mutex_lock(&peer->mutex);
    while (batch->running) pthread_cond_wait(&peer->changed, &peer->mutex);
    pthread_mutex_unlock(&peer->mutex);
    return NULL;
}

static int park(struct tool_peer *peer, uint64_t conduit, uint64_t *tokens, size_t count) {
    struct parked_batch *batch = calloc(1, sizeof(*batch));
    if (!batch) return HYA_V3_STATUS_RESOURCE_EXHAUSTED;
    batch->peer = peer;
    batch->conduit = conduit;
    batch->count = count;
    batch->running = 1;
    memcpy(batch->tokens, tokens, count * sizeof(tokens[0]));
    pthread_mutex_lock(&peer->mutex);
    int error = pthread_create(&batch->worker, NULL, wait_for_cancel, batch);
    if (!error) {
        if (count > 256 - peer->awaiting_count) {
            peer->bad_terminal = 1;
        } else {
            memcpy(peer->awaiting_terminal + peer->awaiting_count, tokens, count * sizeof(*tokens));
            peer->awaiting_count += count;
        }
        batch->next = peer->parked;
        peer->parked = batch;
    }
    pthread_mutex_unlock(&peer->mutex);
    if (error) free(batch);
    return error ? HYA_V3_STATUS_RESOURCE_EXHAUSTED : HYA_V3_STATUS_OK;
}

static size_t stop_parked(struct tool_peer *peer, uint64_t conduit, uint64_t *tokens, size_t count) {
    size_t accepted = 0;
    pthread_mutex_lock(&peer->cancelling);
    pthread_mutex_lock(&peer->mutex);
    struct parked_batch **slot = &peer->parked;
    while (*slot && (*slot)->conduit != conduit) slot = &(*slot)->next;
    struct parked_batch *batch = *slot;
    if (!batch) {
        pthread_mutex_unlock(&peer->mutex);
        pthread_mutex_unlock(&peer->cancelling);
        return 0;
    }
    int join = 0;
    for (size_t i = 0; i < count; i++) {
        for (size_t j = 0; j < batch->count; j++) {
            if (tokens[i] != batch->tokens[j]) continue;
            tokens[accepted++] = tokens[i];
            batch->tokens[j] = 0;
            if (j == 0) {
                batch->running = 0;
                join = 1;
                pthread_cond_broadcast(&peer->changed);
            }
            break;
        }
    }
    size_t live = 0;
    for (size_t i = 0; i < batch->count; i++) live += batch->tokens[i] != 0;
    if (!live) *slot = batch->next;
    pthread_t worker = batch->worker;
    pthread_mutex_unlock(&peer->mutex);
    if (join) pthread_join(worker, NULL);
    if (!live) free(batch);
    pthread_mutex_unlock(&peer->cancelling);
    return accepted;
}

static void tool_conduit_notify(void *ctx, hya_v3_handle_t id, uint32_t edge) {
    (void)ctx;
    (void)id;
    (void)edge;
}

static hya_v3_status_code_t tool_finish(void *ctx) {
    struct tool_peer *peer = ctx;
    int leaked = peer->parked != NULL || peer->awaiting_count != 0 || peer->bad_terminal;
    while (peer->parked) {
        struct parked_batch *batch = peer->parked;
        uint64_t tokens[TOOL_BATCH_MAX];
        size_t count = 0;
        for (size_t i = 0; i < batch->count; i++)
            if (batch->tokens[i]) tokens[count++] = batch->tokens[i];
        stop_parked(peer, batch->conduit, tokens, count);
    }
    pthread_cond_destroy(&peer->changed);
    pthread_mutex_destroy(&peer->mutex);
    pthread_mutex_destroy(&peer->cancelling);
    free(peer);
    return leaked ? HYA_V3_STATUS_FAILED_PRECONDITION : HYA_V3_STATUS_OK;
}

static size_t collect_ids(char *request, const char *key, uint64_t *ids) {
    size_t count = 0;
    while (count < TOOL_BATCH_MAX && (request = strstr(request, key)) != NULL) {
        request += strlen(key);
        ids[count++] = strtoull(request, &request, 10);
    }
    return count;
}

static int push_terminals(struct tool_peer *peer, uint64_t conduit,
                          const uint64_t *tokens, size_t count, int cancelled,
                          const hya_v3_attachments_t *input) {
    const hya_v3_host_table_t *host = peer->host;
    hya_v3_conduit_record_header_t records[TOOL_BATCH_MAX] = {0};
    size_t built = 0;
    for (; built < count; built++) {
        hya_v3_conduit_record_header_t *record = &records[built];
        *record = (hya_v3_conduit_record_header_t){
            .header_size = sizeof(*record),
            .kind = HYA_V3_CONDUIT_RECORD_DATA,
            .flags = cancelled ? HYA_V3_STATUS_CANCELLED : HYA_V3_STATUS_OK,
            .session_id = 1,
            .stream_id = tokens[built],
            .seq = 2, /* NOT_IN_RESULT */
            .conflation_key = HYA_V3_MEDIA_JSON
        };
        if (cancelled) continue;
        char result[96];
        const hya_v3_bytes_t arg = input->ptr[built].bytes;
        int len = snprintf(result, sizeof(result), "{\"conduit\":%" PRIu64 ",\"arg\":%.*s}",
                           conduit, (int)arg.len, (const char *)arg.ptr);
        if (len < 0 || len >= (int)sizeof(result)) break;
        uint8_t *slab;
        if (host->alloc_batch_buf(host->ctx, len, &record->slab_id, &slab) != HYA_V3_STATUS_OK)
            break;
        memcpy(slab, result, len);
        record->payload_len = len;
    }
    hya_v3_conduit_push_batch_result_t pushed = {0};
    int status = built == count ? host->conduit_push_batch(
        host->ctx, conduit, records, count, sizeof(records[0]), &pushed) :
        HYA_V3_STATUS_RESOURCE_EXHAUSTED;
    if (cancelled) {
        pthread_mutex_lock(&peer->mutex);
        for (size_t i = 0; i < pushed.consumed; i++) {
            size_t j = 0;
            while (j < peer->awaiting_count && peer->awaiting_terminal[j] != records[i].stream_id)
                j++;
            if (j == peer->awaiting_count || records[i].flags != HYA_V3_STATUS_CANCELLED)
                peer->bad_terminal = 1;
            else
                peer->awaiting_terminal[j] = peer->awaiting_terminal[--peer->awaiting_count];
        }
        pthread_mutex_unlock(&peer->mutex);
    }
    for (size_t i = pushed.consumed; i < built; i++)
        if (records[i].slab_id) host->release_batch_buf(host->ctx, records[i].slab_id);
    return status;
}

static int write_resolved_target(struct tool_peer *peer, uint64_t token) {
    struct extension_peer reverse_peer = {.host = peer->host};
    struct reverse_reply reply;
    const char *request = "{\"effects\":[{\"effectId\":\"1\",\"reserveTargets\":{"
        "\"targets\":[\"alias.txt\"],\"write\":true}}]}";
    if (reverse(&reverse_peer, &reply, HYA_V3_INTERFACE_TOOL_HOST,
                HYA_V3_TOOL_HOST_APPLY_EFFECTS, token, request, NULL))
        return 0;
    char path[1024];
    if (!field(str_bytes(reply.response), "\"targets\":[\"", path, sizeof(path)) ||
        !strstr(path, "/real.txt"))
        return 0;
    FILE *file = fopen(path, "w");
    if (!file) return 0;
    int written = fputs("written through secondary reservation", file);
    return fclose(file) == 0 && written >= 0;
}

static void tool_call(void *ctx, const hya_v3_call_header_t *header,
                      hya_v3_complete_fn complete, void *user,
                      hya_v3_frame_fn frame, hya_v3_cancel_t *cancel) {
    if (header->interface_id == HYA_V3_INTERFACE_HANDSHAKE) {
        call(ctx, header, complete, user, frame, cancel);
        return;
    }
    if (cancel) *cancel = 0;
    hya_v3_status_t status = {0};
    char response[TOOL_BATCH_MAX * 96 + 24] = "{}";
    char *request = malloc(header->request.len + 1);
    if (!request) {
        status.code = HYA_V3_STATUS_RESOURCE_EXHAUSTED;
    } else {
        memcpy(request, header->request.ptr, header->request.len);
        request[header->request.len] = 0;
        switch (header->method_id) {
        case HYA_V3_TOOL_EFFECTS: {
            size_t offset = snprintf(response, sizeof(response), "{\"footprints\":[");
            for (size_t i = 0; i < header->attachments.len && i < TOOL_BATCH_MAX; i++) {
                hya_v3_bytes_t arg = header->attachments.ptr[i].bytes;
                const char *target = contains(arg, "\"n\":0") ? "alias.txt" : "real.txt";
                if (contains(arg, "\"static\":true"))
                    offset += snprintf(response + offset, sizeof(response) - offset,
                        "%s{\"effectClass\":\"EFFECT_CLASS_WORKSPACE_WRITE\",\"writeSet\":[\"%s\"]}",
                        i ? "," : "", target);
                else
                    offset += snprintf(response + offset, sizeof(response) - offset,
                        "%s{\"effectClass\":\"EFFECT_CLASS_READ_ONLY\"}", i ? "," : "");
            }
            snprintf(response + offset, sizeof(response) - offset, "]}");
            break;
        }
        case HYA_V3_TOOL_SUBMIT_BATCH:
        case HYA_V3_TOOL_CANCEL_BATCH: {
            uint64_t conduit = 0, tokens[TOOL_BATCH_MAX];
            size_t count = collect_ids(request, "\"contextToken\":\"", tokens);
            int cancelled = header->method_id == HYA_V3_TOOL_CANCEL_BATCH;
            if (collect_ids(request, "\"completionConduit\":\"", &conduit) != 1 ||
                count == 0 || (!cancelled && count != header->attachments.len)) {
                status.code = HYA_V3_STATUS_INVALID_ARGUMENT;
            } else if (cancelled) {
                count = stop_parked(ctx, conduit, tokens, count);
                if (count) status.code = push_terminals(ctx, conduit, tokens, count, 1, NULL);
            } else if (contains(header->attachments.ptr[0].bytes, "\"park\":true")) {
                status.code = park(ctx, conduit, tokens, count);
            } else if (contains(header->attachments.ptr[0].bytes, "\"late\":true") &&
                       !write_resolved_target(ctx, tokens[0])) {
                status.code = HYA_V3_STATUS_FAILED_PRECONDITION;
            } else {
                status.code = push_terminals(ctx, conduit, tokens, count, 0, &header->attachments);
            }
            break;
        }
        default:
            status.code = HYA_V3_STATUS_UNIMPLEMENTED;
        }
        free(request);
    }
    complete(user, header->call_id, &status,
             (hya_v3_bytes_t){(const uint8_t *)response, strlen(response)}, NULL);
}
