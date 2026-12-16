/* Included by test_v3_bundle.c in MODE 13. */
#include <pthread.h>
#include <stdatomic.h>
#include <stdlib.h>

struct peer {
    const hya_v3_host_table_t *host;
    pthread_mutex_t lock;
    pthread_cond_t changed;
    struct stream_call *streams;
    struct relay *relays;
    int stopped;
    int released_service;
    int decline_finish;
};

struct relay {
    uint64_t id;
    void *user;
    hya_v3_complete_fn complete;
    struct relay *next;
    struct peer *peer;
    uint64_t reverse_id;
};

static void relayed(void *opaque, uint64_t id, const hya_v3_status_t *status,
                    hya_v3_bytes_t response, const hya_v3_attachments_t *attachments) {
    (void)id;
    struct relay *relay = opaque;
    struct peer *peer = relay->peer;
    pthread_mutex_lock(&peer->lock);
    struct relay **slot = &peer->relays;
    while (*slot != relay) slot = &(*slot)->next;
    *slot = relay->next;
    pthread_mutex_unlock(&peer->lock);
    relay->complete(relay->user, relay->id, status, response, attachments);
    free(relay);
}

struct stream_call {
    struct stream_call *next;
    struct peer *peer;
    struct relay reply;
    hya_v3_frame_batch_fn frame;
    hya_v3_bytes_t request;
    uint64_t credits;
    int fail_after_frame;
    int cancelled;
};

static struct stream_call *find(struct peer *peer, uint64_t id) {
    for (struct stream_call *call = peer->streams; call; call = call->next) {
        if (call->reply.id == id) return call;
    }
    return NULL;
}

static void *produce(void *opaque) {
    struct stream_call *call = opaque;
    struct peer *peer = call->peer;
    pthread_mutex_lock(&peer->lock);
    for (uint8_t index = 0; index < (call->fail_after_frame ? 1 : 3); index++) {
        while (call->credits < 2 && !call->cancelled)
            pthread_cond_wait(&peer->changed, &peer->lock);
        if (call->cancelled) break;
        call->credits -= 2;
        pthread_mutex_unlock(&peer->lock);
        call->frame(call->reply.user, call->reply.id, (hya_v3_bytes_t){&index, 1}, NULL, 2);
        pthread_mutex_lock(&peer->lock);
    }
    struct stream_call **slot = &peer->streams;
    while (*slot != call) slot = &(*slot)->next;
    *slot = call->next;
    pthread_mutex_unlock(&peer->lock);
    /* The caller's bytes must remain valid even when cancellation won. */
    hya_v3_status_t status = {call->cancelled ? HYA_V3_STATUS_CANCELLED : call->fail_after_frame ? HYA_V3_STATUS_ABORTED : HYA_V3_STATUS_OK, {0}, {0}};
    if (call->request.len != 16 || call->request.ptr[15] != 0x31)
        status.code = HYA_V3_STATUS_DATA_LOSS;
    call->reply.complete(call->reply.user, call->reply.id, &status, (hya_v3_bytes_t){0}, NULL);
    free(call);
    return NULL;
}

static void cancel_call(void *opaque, uint64_t id) {
    struct peer *peer = opaque;
    pthread_mutex_lock(&peer->lock);
    struct stream_call *call = find(peer, id);
    if (call) call->cancelled = 1;
    for (struct relay *relay = peer->relays; relay; relay = relay->next)
        if (relay->id == id) peer->host->cancel(peer->host->ctx, relay->reverse_id);
    pthread_cond_broadcast(&peer->changed);
    pthread_mutex_unlock(&peer->lock);
}

static uint32_t grant_call(void *opaque, uint64_t id, uint64_t credits) {
    struct peer *peer = opaque;
    pthread_mutex_lock(&peer->lock);
    struct stream_call *call = find(peer, id);
    uint32_t code = HYA_V3_STATUS_NOT_FOUND;
    if (call) {
        if (call->cancelled) code = HYA_V3_STATUS_CANCELLED;
        else if (UINT64_MAX - call->credits < credits) code = HYA_V3_STATUS_OUT_OF_RANGE;
        else {
            call->credits += credits;
            code = HYA_V3_STATUS_OK;
            pthread_cond_broadcast(&peer->changed);
        }
    }
    pthread_mutex_unlock(&peer->lock);
    return code;
}

static void release_handles(void *opaque, const hya_v3_handle_t *ids, size_t len) {
    struct peer *peer = opaque;
    for (size_t i = 0; i < len; i++)
        if (ids[i] == 42) peer->released_service = 1;
}

static _Atomic(const hya_v3_host_table_t *) retained_host;

void late_release(uint64_t id) {
    const hya_v3_host_table_t *host = atomic_exchange(&retained_host, NULL);
    if (host) host->release_handles(host->ctx, &id, 1);
}

static uint32_t finish_peer(void *opaque) {
    struct peer *peer = opaque;
    if (!peer->stopped || !peer->released_service || peer->streams || peer->relays)
        return HYA_V3_STATUS_FAILED_PRECONDITION;
    if (peer->decline_finish) atomic_store(&retained_host, peer->host);
    if (peer->decline_finish) return HYA_V3_STATUS_ABORTED;
    pthread_mutex_destroy(&peer->lock);
    pthread_cond_destroy(&peer->changed);
    free(peer);
    return HYA_V3_STATUS_OK;
}

static void rpc_call(void *opaque, const hya_v3_call_header_t *header,
                     hya_v3_complete_fn complete, void *user,
                     hya_v3_frame_batch_fn frame) {
    static _Atomic uint64_t next_id = 1;
    struct peer *peer = opaque;
    hya_v3_status_t status = {0};
    hya_v3_bytes_t reply = {0};
    hya_v3_attachments_t attachments = {0};
    if (header->interface_id == HYA_V3_INTERFACE_TOOL) {
        /* This fixture only implements the initial batch operation. */
        if (header->method_id != HYA_V3_TOOL_SUBMIT_BATCH) {
            status.code = HYA_V3_STATUS_UNIMPLEMENTED;
        } else {
            static const uint8_t request_pb[] = {
                8, 129, 128, 128, 128, 128, 128, 128, 16,
                18, 7, 10, 1, 'a', 50, 2, 26, 0,
                18, 9, 10, 1, 'b', 50, 4, 26, 2, 8, 1
            };
            static const uint8_t reply_pb[] = {
                10, 16, 10, 1, 'a', 18, 11, 10, 0, 32, 129, 128, 128, 128, 128, 128, 128, 16,
                10, 18, 10, 1, 'b', 18, 13, 10, 2, 8, 1, 32, 130, 128, 128, 128, 128, 128, 128, 16
            };
            static const char reply_json[] =
                "{\"completions\":[{\"operationId\":\"a\",\"result\":{\"output\":{},\"timeMillis\":\"9007199254740993\"}},"
                "{\"operationId\":\"b\",\"result\":{\"output\":{\"index\":1},\"timeMillis\":9007199254740994}}],"
                "\"futureField\":{\"unused\":true}}";
            int valid = 0;
            if (header->encoding == HYA_V3_ENCODING_PROTOBUF) {
                valid = header->request.len == sizeof(request_pb) &&
                    memcmp(header->request.ptr, request_pb, sizeof(request_pb)) == 0;
                reply = (hya_v3_bytes_t){reply_pb, sizeof(reply_pb)};
            } else if (header->encoding == HYA_V3_ENCODING_PROTOJSON) {
                valid = contains(header->request, "\"handle\":\"9007199254740993\"") &&
                    contains(header->request, "\"operationId\":\"a\",\"call\":{\"arguments\":{}}") &&
                    contains(header->request, "\"operationId\":\"b\",\"call\":{\"arguments\":{\"index\":1}}");
                reply = (hya_v3_bytes_t){(const uint8_t *)reply_json, sizeof(reply_json) - 1};
            }
            if (!valid || header->attachments.len != 2 ||
                header->attachments.ptr[0].media != HYA_V3_MEDIA_JSON ||
                header->attachments.ptr[1].media != HYA_V3_MEDIA_TEXT) {
                status.code = HYA_V3_STATUS_INVALID_ARGUMENT;
            } else {
                const hya_v3_attachment_t reversed[] = {
                    header->attachments.ptr[1], header->attachments.ptr[0]
                };
                attachments = (hya_v3_attachments_t){reversed, 2};
                complete(user, header->call_id, &status, reply, &attachments);
                return;
            }
        }
    } else if (header->interface_id == HYA_V3_INTERFACE_SERVICE) {
        /* StopRequest with protobuf handle = 42, no cause. */
        if (peer->released_service || header->method_id != HYA_V3_SERVICE_STOP || header->request.len != 2 ||
            header->request.ptr[0] != 8 || header->request.ptr[1] != 42 || peer->streams || peer->relays)
            status.code = HYA_V3_STATUS_FAILED_PRECONDITION;
        else peer->stopped = 1;
    } else if (header->method_id == 1) {
        struct relay *relay = malloc(sizeof(*relay));
        hya_v3_call_header_t request = *header;
        request.call_id = atomic_fetch_add(&next_id, 1);
        request.interface_id = HYA_V3_INTERFACE_SESSION_STORE;
        pthread_mutex_lock(&peer->lock);
        *relay = (struct relay){
            .id = header->call_id, .user = user, .complete = complete,
            .next = peer->relays, .peer = peer, .reverse_id = request.call_id,
        };
        peer->relays = relay;
        pthread_mutex_unlock(&peer->lock);
        peer->host->call(peer->host->ctx, &request, relayed, relay, NULL, NULL);
        return;
    } else if ((header->method_id == 2 || header->method_id == 7) && frame) {
        struct stream_call *call = calloc(1, sizeof(*call));
        call->peer = peer;
        call->reply = (struct relay){.id = header->call_id, .user = user, .complete = complete};
        call->frame = frame;
        call->fail_after_frame = header->method_id == 7;
        call->request = header->request;
        pthread_mutex_lock(&peer->lock);
        call->next = peer->streams;
        peer->streams = call;
        pthread_mutex_unlock(&peer->lock);
        pthread_t worker;
        if (pthread_create(&worker, NULL, produce, call) != 0) abort();
        pthread_detach(worker);
        return;
    } else if (header->method_id == 3) {
        hya_v3_handle_t ids[3];
        uint8_t *memory;
        for (size_t i = 0; i < 3; i++) {
            if (peer->host->alloc_batch_buf(peer->host->ctx, 16, &ids[i], &memory) != HYA_V3_STATUS_OK)
                abort();
        }
        peer->host->release_batch_buf(peer->host->ctx, ids[0]);
        peer->host->release_batch_bufs(peer->host->ctx, ids, 2);
        memcpy(memory + 4, "slab", 4);
        const hya_v3_attachment_t attachment = {
            HYA_V3_ATTACHMENT_SLAB, {memory + 4, 4}, ids[2], HYA_V3_MEDIA_TEXT
        };
        attachments = (hya_v3_attachments_t){&attachment, 1};
        complete(user, header->call_id, &status, reply, &attachments);
        return;
    } else if (header->method_id == 4) {
        /* Test drain's accounting for a slab the bundle forgot to release. */
        hya_v3_handle_t id;
        uint8_t *memory;
        status.code = peer->host->alloc_batch_buf(peer->host->ctx, 64, &id, &memory);
    } else if (header->method_id == 5) {
        if (header->attachments.len == 1 &&
            header->attachments.ptr[0].kind == HYA_V3_ATTACHMENT_SLAB)
            attachments = header->attachments; /* Transfer the slab back. */
        else status.code = HYA_V3_STATUS_INVALID_ARGUMENT;
    } else if (header->method_id == 6) {
        peer->decline_finish = 1;
    } else {
        status.code = HYA_V3_STATUS_UNIMPLEMENTED;
    }
    complete(user, header->call_id, &status, reply, &attachments);
}
