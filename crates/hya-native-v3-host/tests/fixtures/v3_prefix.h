/* Frozen ABI v3.0 declarations for the compatibility fixture. */
#include <stddef.h>
#include <stdint.h>

#define HYA_V3_ABI_MAJOR 3
#define HYA_V3_INTERFACE_HANDSHAKE 100
#define HYA_V3_HANDSHAKE_DESCRIBE 1
#define HYA_V3_HANDSHAKE_NEGOTIATE 2
#define HYA_V3_INTERFACE_SESSION_STORE 1

typedef uint32_t hya_v3_status_code_t;
typedef uint64_t hya_v3_handle_t;
typedef hya_v3_handle_t hya_v3_cancel_t;

enum {
    HYA_V3_STATUS_OK = 0,
    HYA_V3_STATUS_CANCELLED = 1,
    HYA_V3_STATUS_UNKNOWN = 2,
    HYA_V3_STATUS_INVALID_ARGUMENT = 3,
    HYA_V3_STATUS_DEADLINE_EXCEEDED = 4,
    HYA_V3_STATUS_NOT_FOUND = 5,
    HYA_V3_STATUS_ALREADY_EXISTS = 6,
    HYA_V3_STATUS_PERMISSION_DENIED = 7,
    HYA_V3_STATUS_RESOURCE_EXHAUSTED = 8,
    HYA_V3_STATUS_FAILED_PRECONDITION = 9,
    HYA_V3_STATUS_ABORTED = 10,
    HYA_V3_STATUS_OUT_OF_RANGE = 11,
    HYA_V3_STATUS_UNIMPLEMENTED = 12,
    HYA_V3_STATUS_INTERNAL = 13,
    HYA_V3_STATUS_UNAVAILABLE = 14,
    HYA_V3_STATUS_DATA_LOSS = 15,
    HYA_V3_STATUS_UNAUTHENTICATED = 16
};

enum {
    HYA_V3_ENCODING_PROTOBUF = 1,
    HYA_V3_ENCODING_PROTOJSON = 2
};

enum {
    HYA_V3_ATTACHMENT_BORROWED = 1,
    HYA_V3_ATTACHMENT_SLAB = 2
};

enum {
    HYA_V3_MEDIA_JSON = 1,
    HYA_V3_MEDIA_TEXT = 2,
    HYA_V3_MEDIA_OPAQUE = 3
};

typedef struct hya_v3_bytes {
    const uint8_t *ptr;
    size_t len;
} hya_v3_bytes_t;

/* For a slab, bytes names the valid range within slab_id. The receiver
 * owns release on transfer. Never free memory allocated by the other side. */
typedef struct hya_v3_attachment {
    uint32_t kind;
    hya_v3_bytes_t bytes;
    hya_v3_handle_t slab_id;
    uint32_t media;
} hya_v3_attachment_t;

typedef struct hya_v3_attachments {
    const hya_v3_attachment_t *ptr;
    size_t len;
} hya_v3_attachments_t;

typedef struct hya_v3_status {
    hya_v3_status_code_t code;
    hya_v3_bytes_t message; /* UTF-8 */
    hya_v3_bytes_t detail;  /* hya.native.v3.ErrorDetail in call encoding */
} hya_v3_status_t;

typedef struct hya_v3_call_header {
    uint32_t struct_size;
    uint64_t call_id;
    uint32_t interface_id;
    uint32_t method_id;
    uint32_t encoding;
    uint64_t deadline_mono_ns; /* absolute CLOCK_MONOTONIC, 0 for none */
    uint64_t budget_ns;        /* total run budget, 0 for none */
    hya_v3_handle_t context_token; /* host-minted bundle, session and call scope */
    hya_v3_bytes_t request;
    hya_v3_attachments_t attachments;
} hya_v3_call_header_t;

/* Callbacks can run inline or on any thread. All frame callbacks return
 * before the single terminal callback starts. Response slices last through
 * the receiving callback. Request slices and token last through completion.
 * A caught panic or exception completes INTERNAL with bundle identity. */
typedef void (*hya_v3_frame_fn)(void *user, uint64_t call_id,
    hya_v3_bytes_t frame, const hya_v3_attachments_t *attachments);
typedef void (*hya_v3_complete_fn)(void *user, uint64_t call_id,
    const hya_v3_status_t *status, hya_v3_bytes_t response,
    const hya_v3_attachments_t *attachments);

/* Report rejection through complete too. frame can be NULL. Set out_cancel
 * before exposing callbacks, using zero when no cancellation is available. */
typedef void (*hya_v3_call_fn)(void *ctx, const hya_v3_call_header_t *header,
    hya_v3_complete_fn complete, void *user, hya_v3_frame_fn frame,
    hya_v3_cancel_t *out_cancel);
/* Advisory, idempotent, and never calls complete itself. */
typedef void (*hya_v3_cancel_fn)(void *ctx, hya_v3_cancel_t cancel);
typedef hya_v3_status_code_t (*hya_v3_alloc_batch_buf_fn)(void *ctx, size_t size,
    hya_v3_handle_t *out_slab_id, uint8_t **out_ptr);
typedef void (*hya_v3_release_batch_buf_fn)(void *ctx, hya_v3_handle_t slab_id);

typedef struct hya_v3_conduit_desc hya_v3_conduit_desc_t;
typedef struct hya_v3_conduit_grant hya_v3_conduit_grant_t;
typedef struct hya_v3_conduit_batch hya_v3_conduit_batch_t;
typedef struct hya_v3_conduit_push_result hya_v3_conduit_push_result_t;
typedef struct hya_v3_conduit_close_result hya_v3_conduit_close_result_t;

typedef hya_v3_status_code_t (*hya_v3_conduit_open_fn)(void *ctx,
    hya_v3_handle_t token, const hya_v3_conduit_desc_t *desc,
    hya_v3_conduit_grant_t *out_grant);
/* Never blocks. Oversize records reject the entire batch. LOSSLESS_ORDERED
 * can accept a prefix and return RESOURCE_EXHAUSTED with zero credit.
 * Borrowed push bytes are consumed or copied before return. Slabs in the
 * accepted prefix transfer to the host; the writer retains the remainder.
 * Conflation preserves first-seen key order. Droppable evicts oldest data. */
typedef hya_v3_status_code_t (*hya_v3_conduit_push_fn)(void *ctx,
    hya_v3_handle_t id, const hya_v3_conduit_batch_t *batch,
    hya_v3_conduit_push_result_t *out_result);
/* Borrowed output is valid until the next drain or close on this conduit.
 * Slabs listed in drained data records transfer to the reader on drain.
 * A LAG record precedes remaining data after droppable eviction. */
typedef hya_v3_status_code_t (*hya_v3_conduit_drain_fn)(void *ctx,
    hya_v3_handle_t id, uint64_t max_bytes, hya_v3_conduit_batch_t *out_batch);
typedef hya_v3_status_code_t (*hya_v3_conduit_close_fn)(void *ctx,
    hya_v3_handle_t id, hya_v3_conduit_close_result_t *out_result);
/* One pending edge of each kind. Schedule work and return without blocking
 * or reentering the conduit. WRITABLE follows a backpressured push once
 * at least max_record_bytes of credit is available. */
typedef void (*hya_v3_conduit_notify_fn)(void *ctx, hya_v3_handle_t id,
    uint32_t edge);

/* ctx supplies bundle identity. Target/message are UTF-8, borrowed for
 * the call. fields_json is an optional UTF-8 object. Callable on any thread. */
typedef void (*hya_v3_log_fn)(void *ctx, uint32_t level, hya_v3_bytes_t target,
    hya_v3_bytes_t message, hya_v3_bytes_t fields_json);

typedef struct hya_v3_host_table {
    uint32_t abi_major;
    uint32_t struct_size;
    void *ctx;
    hya_v3_call_fn call;
    hya_v3_cancel_fn cancel;
    hya_v3_alloc_batch_buf_fn alloc_batch_buf;
    hya_v3_release_batch_buf_fn release_batch_buf;
    hya_v3_conduit_open_fn conduit_open;
    hya_v3_conduit_push_fn conduit_push;
    hya_v3_conduit_drain_fn conduit_drain;
    hya_v3_conduit_close_fn conduit_close;
    hya_v3_log_fn log;
} hya_v3_host_table_t;

typedef struct hya_v3_bundle_table {
    uint32_t abi_major;
    uint32_t struct_size;
    void *ctx;
    uint32_t bootstrap_encoding;
    hya_v3_call_fn call;
    hya_v3_cancel_fn cancel;
    hya_v3_conduit_notify_fn conduit_notify;
} hya_v3_bundle_table_t;

/* Fixed v3.0 prefixes. Future fields append after these prefixes. */
#define HYA_V3_HOST_TABLE_V3_0_SIZE \
    (offsetof(hya_v3_host_table_t, log) + sizeof(hya_v3_log_fn))
#define HYA_V3_BUNDLE_TABLE_V3_0_SIZE \
    (offsetof(hya_v3_bundle_table_t, conduit_notify) + sizeof(hya_v3_conduit_notify_fn))
#define HYA_V3_CALL_HEADER_V3_0_SIZE \
    (offsetof(hya_v3_call_header_t, attachments) + sizeof(hya_v3_attachments_t))

typedef hya_v3_status_code_t (*hya_v3_entry_fn)(
    const hya_v3_host_table_t *host, hya_v3_bundle_table_t *bundle);

/* The only exported symbol. The host owns both tables and supplies a
 * zeroed bundle table with struct_size set to its allocation size.
 * Return FAILED_PRECONDITION for an output shorter than the v3.0 prefix.
 * Read/write only whole fields covered by the supplied sizes. On success
 * return the smaller of the supplied output size and own table size in
 * bundle->struct_size. Entry may call log. Other host calls start later. */
hya_v3_status_code_t hya_v3_entry(const hya_v3_host_table_t *host,
    hya_v3_bundle_table_t *bundle);
