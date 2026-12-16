#include "v3_prefix.h"
#include <stdatomic.h>
#include <stdlib.h>

static const uint64_t opaque_token = UINT64_C(0xfa0b1234fedc4321);

struct peer {
    const hya_v3_host_table_t *host;
    hya_v3_cancel_t reverse_token;
};

struct relay {
    hya_v3_complete_fn complete;
    uint64_t outer_id;
    void *user;
    int received_frame;
};

static void reverse_frame(void *user, uint64_t id, hya_v3_bytes_t frame,
                          const hya_v3_attachments_t *attachments) {
    (void)id;
    (void)attachments;
    struct relay *relay = user;
    relay->received_frame = frame.len == 1 && frame.ptr[0] == 23;
}

static void reverse_done(void *user, uint64_t id, const hya_v3_status_t *status,
                         hya_v3_bytes_t bytes, const hya_v3_attachments_t *attachments) {
    (void)id;
    struct relay *relay = user;
    hya_v3_status_t result = *status;
    if (!relay->received_frame) result.code = HYA_V3_STATUS_DATA_LOSS;
    relay->complete(relay->user, relay->outer_id, &result, bytes, attachments);
    free(relay);
}

static void cancel(void *ctx, hya_v3_cancel_t token) {
    struct peer *peer = ctx;
    if (token == opaque_token) peer->host->cancel(peer->host->ctx, peer->reverse_token);
}

static void call(void *ctx, const hya_v3_call_header_t *header, hya_v3_complete_fn complete,
                 void *user, hya_v3_frame_fn frame, hya_v3_cancel_t *out_cancel) {
    (void)frame;
    static _Atomic uint64_t next_id = 1;
    struct peer *peer = ctx;
    *out_cancel = 0;
    if (header->interface_id != HYA_V3_INTERFACE_HANDSHAKE) {
        *out_cancel = opaque_token;
        struct relay *relay = malloc(sizeof(*relay));
        *relay = (struct relay){complete, header->call_id, user, 0};
        hya_v3_call_header_t reverse = *header;
        reverse.call_id = atomic_fetch_add(&next_id, 1);
        reverse.interface_id = HYA_V3_INTERFACE_SESSION_STORE;
        peer->host->call(peer->host->ctx, &reverse, reverse_done, relay, reverse_frame,
                         &peer->reverse_token);
        return;
    }
    static const char describe[] = "{\"bundleId\":\"acme/v3-demo\",\"bundleVersion\":\"1.0.0\","
        "\"encodings\":[\"ENCODING_PROTOBUF\"],"
        "\"requires\":[{\"interface\":\"hya.native.v3.host.SessionStore\",\"minRevision\":1}]}";
    const hya_v3_status_t status = {HYA_V3_STATUS_OK, {0}, {0}};
    const hya_v3_bytes_t reply = header->method_id == HYA_V3_HANDSHAKE_DESCRIBE
        ? (hya_v3_bytes_t){(const uint8_t *)describe, sizeof(describe) - 1}
        : (hya_v3_bytes_t){(const uint8_t *)"{}", 2};
    complete(user, header->call_id, &status, reply, NULL);
}

hya_v3_status_code_t hya_v3_entry(const hya_v3_host_table_t *host, hya_v3_bundle_table_t *bundle) {
    if (host->abi_major != HYA_V3_ABI_MAJOR || host->struct_size < HYA_V3_HOST_TABLE_V3_0_SIZE ||
        bundle->struct_size < HYA_V3_BUNDLE_TABLE_V3_0_SIZE) return HYA_V3_STATUS_FAILED_PRECONDITION;
    struct peer *peer = calloc(1, sizeof(*peer));
    peer->host = host;
    *bundle = (hya_v3_bundle_table_t){
        HYA_V3_ABI_MAJOR, HYA_V3_BUNDLE_TABLE_V3_0_SIZE, peer,
        HYA_V3_ENCODING_PROTOJSON, call, cancel, NULL
    };
    return HYA_V3_STATUS_OK;
}
