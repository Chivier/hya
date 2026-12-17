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
#elif MODE == 18
#define REQUIREMENTS "\"requires\":[{\"interface\":\"hya.native.v3.host.ToolHost\",\"minRevision\":2}],"
#elif MODE == 17
#define REQUIREMENTS "\"requires\":[{\"interface\":\"hya.native.v3.host.ToolHost\",\"minRevision\":2},{\"interface\":\"hya.native.v3.host.BusyLeases\",\"minRevision\":1},{\"interface\":\"hya.native.v3.host.CatalogReader\",\"minRevision\":1}],"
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
#elif MODE == 18
    DESCRIPTION_PREFIX
    REQUIREMENTS
    "\"encodings\":[\"ENCODING_PROTOJSON\"],\"concurrency\":\"CONCURRENCY_CONCURRENT\","
    "\"registrations\":[{\"handle\":\"46\",\"tool\":{\"schema\":{\"name\":\"v3_probe\",\"description\":\"Batch probe\"},\"conduitCompletions\":true,\"bundleParallelism\":128}}]}";
#elif MODE == 17
    DESCRIPTION_PREFIX
    "\"encodings\":[\"ENCODING_PROTOJSON\"],"
    REQUIREMENTS
    "\"concurrency\":\"CONCURRENCY_CONCURRENT\","
    "\"exports\":["
    "{\"interface\":\"hya.native.v3.bundle.Service\",\"revision\":1,\"handle\":\"42\",\"name\":\"fixture\"},"
    "{\"interface\":\"hya.native.v3.bundle.Driver\",\"revision\":1,\"handle\":\"44\",\"name\":\"fixture\"}],"
    "\"registrations\":["
    "{\"handle\":\"43\",\"api\":{\"endpoints\":[{\"id\":\"echo\",\"method\":\"HTTP_METHOD_POST\",\"scope\":\"API_SCOPE_GLOBAL\",\"path\":\"/echo\"},{\"id\":\"busy\",\"method\":\"HTTP_METHOD_POST\",\"scope\":\"API_SCOPE_SESSION\",\"path\":\"/busy\"},{\"id\":\"release\",\"method\":\"HTTP_METHOD_POST\",\"scope\":\"API_SCOPE_SESSION\",\"path\":\"/release\"},{\"id\":\"context\",\"method\":\"HTTP_METHOD_POST\",\"scope\":\"API_SCOPE_GLOBAL\",\"path\":\"/context\"},{\"id\":\"stale\",\"method\":\"HTTP_METHOD_POST\",\"scope\":\"API_SCOPE_GLOBAL\",\"path\":\"/stale\"}]}},"
    "{\"handle\":\"45\",\"uri\":{\"scheme\":\"fixture\",\"description\":\"Fixture data\",\"writable\":true}},"
    "{\"handle\":\"46\",\"tool\":{\"schema\":{\"name\":\"v3_probe\",\"description\":\"Probe context\"}}}]}";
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

#if MODE == 16
#include <pthread.h>
#include <stdlib.h>
#include <time.h>

struct conduit_peer {
    const hya_v3_host_table_t *host;
    pthread_mutex_t lock;
    pthread_cond_t changed;
    unsigned edges[8][4];
    pthread_t workers[16];
    size_t worker_count;
    hya_v3_conduit_handle_t id;
    hya_v3_conduit_record_header_t retry;
};

static void conduit_edge(void *ctx, hya_v3_handle_t id, uint32_t edge) {
    struct conduit_peer *peer = ctx;
    pthread_mutex_lock(&peer->lock);
    if (id < 8 && edge < 4) peer->edges[id][edge]++;
    pthread_cond_signal(&peer->changed);
    pthread_mutex_unlock(&peer->lock);
}

static int wait_edge(struct conduit_peer *peer, uint32_t edge) {
    struct timespec deadline;
    timespec_get(&deadline, TIME_UTC);
    deadline.tv_sec += 5;
    pthread_mutex_lock(&peer->lock);
    int error = 0;
    while (!peer->edges[peer->id][edge] && !error)
        error = pthread_cond_timedwait(&peer->changed, &peer->lock, &deadline);
    int once = peer->edges[peer->id][edge] == 1;
    pthread_mutex_unlock(&peer->lock);
    return !error && once;
}

static hya_v3_status_code_t finish_conduit_peer(void *ctx) {
    struct conduit_peer *peer = ctx;
    for (size_t i = 0; i < peer->worker_count; i++) pthread_join(peer->workers[i], NULL);
    pthread_cond_destroy(&peer->changed);
    pthread_mutex_destroy(&peer->lock);
    free(peer);
    return HYA_V3_STATUS_OK;
}

static int open_conduit(struct conduit_peer *peer, hya_v3_handle_t token,
                        uint32_t direction, uint32_t delivery) {
    const uint64_t charge = sizeof(hya_v3_conduit_record_header_t) + 8;
    hya_v3_conduit_config_t config = {
        .struct_size = sizeof(config),
        .direction = direction,
        .delivery_class = delivery,
        .record_kind = HYA_V3_CONDUIT_RECORD_DATA,
        .session_byte_cap = 2 * charge,
        .global_byte_cap = 4 * charge,
        .session_record_cap = 3,
        .global_record_cap = 6,
    };
    return peer->host->conduit_open_batch(peer->host->ctx, token, &config, &peer->id);
}

struct extended_header {
    hya_v3_conduit_record_header_t header;
    uint64_t extra;
};

static int send_records(struct conduit_peer *peer, uint32_t delivery,
                        hya_v3_handle_t token) {
    const hya_v3_host_table_t *host = peer->host;
    if (open_conduit(peer, token, HYA_V3_BUNDLE_TO_HOST, delivery) != HYA_V3_STATUS_OK)
        return 0;
    struct extended_header records[4] = {0};
    hya_v3_handle_t ids[4] = {0};
    size_t len = delivery == HYA_V3_DELIVERY_CONFLATABLE ? 4 : 3;
    for (size_t i = 0; i < len; i++) {
        uint8_t *bytes;
        if (host->alloc_batch_buf(host->ctx, 8, &ids[i], &bytes) != HYA_V3_STATUS_OK)
            return 0;
        memcpy(bytes + 2, "slab", 4);
        bytes[5] = (uint8_t)('1' + i);
        records[i].header = (hya_v3_conduit_record_header_t){
            .header_size = sizeof(records[i]),
            .kind = i == 1 ? 99 : HYA_V3_CONDUIT_RECORD_DATA,
            .flags = 16,
            .session_id = i == 3 ? 2 : 1,
            .stream_id = 20,
            .conflation_key = i == 1 ? 6 : 5,
            .seq = i + 1,
            .slab_id = ids[i],
            .slab_offset = 2,
            .payload_len = 4
        };
        records[i].extra = 0xabcdef;
    }
    hya_v3_conduit_push_batch_result_t pushed;
    /* A malformed suffix must leave both the queue and ownership untouched. */
    records[len - 1].header.slab_id = ids[0];
    int status = host->conduit_push_batch(host->ctx, peer->id, records, len,
                                          sizeof(records[0]), &pushed);
    if (status != HYA_V3_STATUS_INVALID_ARGUMENT || pushed.consumed) return 0;
    records[len - 1].header.slab_id = ids[len - 1];
    status = host->conduit_push_batch(host->ctx, peer->id, records, len,
                                       sizeof(records[0]), &pushed);
    if (delivery == HYA_V3_DELIVERY_LOSSLESS_ORDERED) {
        if (status != HYA_V3_STATUS_TRY_AGAIN || pushed.consumed != 2 ||
            pushed.dropped || pushed.conflated) return 0;
        peer->retry = records[2].header;
        peer->retry.header_size = sizeof(peer->retry);
        status = host->conduit_push_batch(host->ctx, peer->id, &peer->retry, 1,
                                           sizeof(peer->retry), &pushed);
        if (status != HYA_V3_STATUS_TRY_AGAIN || pushed.consumed) return 0;
        return 1;
    }
    return status == HYA_V3_STATUS_OK && pushed.consumed == len &&
        pushed.dropped == (delivery == HYA_V3_DELIVERY_DROPPABLE) &&
        pushed.conflated == (delivery == HYA_V3_DELIVERY_CONFLATABLE);
}

static void run_conduit_call(void *ctx, const hya_v3_call_header_t *header,
                             hya_v3_complete_fn complete, void *user) {
    struct conduit_peer *peer = ctx;
    const hya_v3_host_table_t *host = peer->host;
    hya_v3_status_t status = { .code = HYA_V3_STATUS_FAILED_PRECONDITION };
    hya_v3_bytes_t reply = {0};
    hya_v3_conduit_push_batch_result_t pushed;
    hya_v3_conduit_close_result_t closed;
    switch (header->method_id) {
    case 1:
    case 4:
    case 5:
        if (!send_records(peer, header->method_id == 1 ? HYA_V3_DELIVERY_LOSSLESS_ORDERED :
                          header->method_id == 4 ? HYA_V3_DELIVERY_CONFLATABLE :
                          HYA_V3_DELIVERY_DROPPABLE, header->context_token)) break;
        goto return_id;
    case 2:
        if (!wait_edge(peer, HYA_V3_CONDUIT_WRITABLE) ||
            host->conduit_push_batch(host->ctx, peer->id, &peer->retry, 1,
                sizeof(peer->retry), &pushed) != HYA_V3_STATUS_OK || pushed.consumed != 1) break;
        status.code = HYA_V3_STATUS_OK;
        break;
    case 3:
        if (host->conduit_close(host->ctx, peer->id, &closed) != HYA_V3_STATUS_OK ||
            closed.undelivered_lossless != 1) break;
        goto check_closed;
    case 6:
        status.code = open_conduit(peer, header->context_token, HYA_V3_HOST_TO_BUNDLE,
                                   HYA_V3_DELIVERY_LOSSLESS_ORDERED);
        if (status.code != HYA_V3_STATUS_OK) break;
    return_id:
        status.code = HYA_V3_STATUS_OK;
        reply = (hya_v3_bytes_t){(const uint8_t *)&peer->id, sizeof(peer->id)};
        break;
    case 7: {
        hya_v3_conduit_read_t out[2];
        size_t n = 0;
        if (!wait_edge(peer, HYA_V3_CONDUIT_READABLE) ||
            host->conduit_drain_batch(host->ctx, peer->id, 0, out, 2, &n) != HYA_V3_STATUS_OK ||
            n != 2 || out[0].header.seq != 1 || out[1].header.seq != 2 ||
            out[0].header.kind != 99 || out[0].header.header_size != sizeof(out[0].header) ||
            out[0].payload.len != 4 || out[1].payload.len != 4 ||
            host->conduit_close(host->ctx, peer->id, &closed) != HYA_V3_STATUS_OK ||
            closed.undelivered_lossless != 0 || !wait_edge(peer, HYA_V3_CONDUIT_CLOSED) ||
            memcmp(out[0].payload.ptr, "slab", 4) || memcmp(out[1].payload.ptr, "data", 4))
            break;
        hya_v3_handle_t ids[] = {out[0].header.slab_id, out[1].header.slab_id};
        host->release_batch_bufs(host->ctx, ids, 2);
        status.code = HYA_V3_STATUS_OK;
        break;
    }
    case 8:
        status.code = HYA_V3_STATUS_INTERNAL;
        status.message = (hya_v3_bytes_t){(const uint8_t *)"storage error", 13};
        break;
    case 9:
    check_closed:
        if (wait_edge(peer, HYA_V3_CONDUIT_CLOSED) &&
            host->conduit_push_batch(host->ctx, peer->id, NULL, 0, 0, &pushed) ==
                HYA_V3_STATUS_CLOSED && !pushed.consumed)
            status.code = HYA_V3_STATUS_OK;
        break;
    }
    complete(user, header->call_id, &status, reply, NULL);
}

struct conduit_job {
    struct conduit_peer *peer;
    hya_v3_call_header_t header;
    hya_v3_complete_fn complete;
    void *user;
};

static void *conduit_worker(void *arg) {
    struct conduit_job *job = arg;
    run_conduit_call(job->peer, &job->header, job->complete, job->user);
    free(job);
    return NULL;
}

static void conduit_call(void *ctx, const hya_v3_call_header_t *header,
                         hya_v3_complete_fn complete, void *user, hya_v3_frame_batch_fn frame) {
    (void)frame;
    struct conduit_peer *peer = ctx;
    struct conduit_job *job = malloc(sizeof(*job));
    if (job) {
        *job = (struct conduit_job){peer, *header, complete, user};
        pthread_mutex_lock(&peer->lock);
        if (peer->worker_count < sizeof(peer->workers) / sizeof(peer->workers[0]) &&
            !pthread_create(&peer->workers[peer->worker_count], NULL, conduit_worker, job)) {
            peer->worker_count++;
            pthread_mutex_unlock(&peer->lock);
            return;
        }
        pthread_mutex_unlock(&peer->lock);
        free(job);
    }
    hya_v3_status_t status = { .code = HYA_V3_STATUS_RESOURCE_EXHAUSTED };
    complete(user, header->call_id, &status, (hya_v3_bytes_t){0}, NULL);
}

static void cancel_conduit_call(void *ctx, uint64_t id) {
    (void)ctx;
    (void)id;
}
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
#elif MODE == 18
        reply = (hya_v3_bytes_t){(const uint8_t *)"{}", 2};
#elif MODE == 17
        if (!contains(header->request, "\"encoding\":\"ENCODING_PROTOJSON\"") ||
            !contains(header->request, "\"granted\""))
            status.code = HYA_V3_STATUS_FAILED_PRECONDITION;
        reply = (hya_v3_bytes_t){(const uint8_t *)"{}", 2};
#else
        const char *selected = MODE == 21
            ? "\"encoding\":\"ENCODING_PROTOJSON\""
            : "\"encoding\":\"ENCODING_PROTOBUF\"";
        if (!contains(header->request, selected) ||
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

#if MODE == 17
#include "v3_extensions.c"
#elif MODE == 18
#include "v3_extensions.c"
#include "v3_tool_fixture.c"
#endif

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
#elif MODE == 16
    if (!HYA_V3_HAS_FIELD(host, hya_v3_host_table_t, conduit_drain_batch) ||
        !host->conduit_open_batch || !host->conduit_push_batch || !host->conduit_drain_batch ||
        !host->conduit_close || !host->release_batch_bufs)
        return HYA_V3_STATUS_FAILED_PRECONDITION;
    struct conduit_peer *peer = calloc(1, sizeof(*peer));
    if (!peer) return HYA_V3_STATUS_RESOURCE_EXHAUSTED;
    peer->host = host;
    pthread_mutex_init(&peer->lock, NULL);
    pthread_cond_init(&peer->changed, NULL);
    bundle->struct_size = sizeof(*bundle);
    bundle->ctx = peer;
    bundle->conduit_notify = conduit_edge;
    bundle->finish = finish_conduit_peer;
    bundle->invoke = conduit_call;
    bundle->cancel_call = cancel_conduit_call;
#elif MODE == 17
    struct extension_peer *peer = calloc(1, sizeof(*peer));
    peer->host = host;
    pthread_mutex_init(&peer->mutex, NULL);
    bundle->struct_size = sizeof(*bundle);
    bundle->ctx = peer;
    bundle->finish = extensions_finish;
#elif MODE == 18
    if (!HYA_V3_HAS_FIELD(host, hya_v3_host_table_t, conduit_push_batch) || !host->conduit_push_batch)
        return HYA_V3_STATUS_FAILED_PRECONDITION;
    struct tool_peer *peer = calloc(1, sizeof(*peer));
    if (!peer) return HYA_V3_STATUS_RESOURCE_EXHAUSTED;
    peer->host = host;
    pthread_mutex_init(&peer->mutex, NULL);
    pthread_mutex_init(&peer->cancelling, NULL);
    pthread_cond_init(&peer->changed, NULL);
    bundle->struct_size = sizeof(*bundle);
    bundle->ctx = peer;
    bundle->conduit_notify = tool_conduit_notify;
    bundle->finish = tool_finish;
#elif MODE == 6
    bundle->struct_size -= 1;
#elif MODE == 9
    bundle->struct_size = sizeof(*bundle) + 1;
#endif
    bundle->abi_major = MODE == 1 ? 4 : HYA_V3_ABI_MAJOR;
    bundle->bootstrap_encoding = MODE == 8 ? HYA_V3_ENCODING_PROTOBUF : HYA_V3_ENCODING_PROTOJSON;
#if MODE == 17
    bundle->call = extensions_call;
#elif MODE == 18
    bundle->call = tool_call;
#else
    bundle->call = call;
#endif
    return HYA_V3_STATUS_OK;
}
