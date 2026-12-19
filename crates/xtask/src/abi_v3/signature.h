/* Published Native ABI v3 C declarations. Dispatch IDs are checked against protobuf. */
#ifndef HYA_BUNDLE_H
#define HYA_BUNDLE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define HYA_V3_ABI_MAJOR 3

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
    HYA_V3_STATUS_UNAUTHENTICATED = 16,
    HYA_V3_STATUS_TRY_AGAIN = 17,
    HYA_V3_STATUS_CLOSED = 18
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
    hya_v3_bytes_t message;
    hya_v3_bytes_t detail;
} hya_v3_status_t;

typedef struct hya_v3_call_header {
    uint32_t struct_size;
    uint64_t call_id;
    uint32_t interface_id;
    uint32_t method_id;
    uint32_t encoding;
    uint64_t deadline_mono_ns;
    uint64_t budget_ns;
    hya_v3_handle_t context_token;
    hya_v3_bytes_t request;
    hya_v3_attachments_t attachments;
} hya_v3_call_header_t;

typedef void (*hya_v3_frame_fn)(void *user, uint64_t call_id,
    hya_v3_bytes_t frame, const hya_v3_attachments_t *attachments);
typedef void (*hya_v3_complete_fn)(void *user, uint64_t call_id,
    const hya_v3_status_t *status, hya_v3_bytes_t response,
    const hya_v3_attachments_t *attachments);

typedef void (*hya_v3_call_fn)(void *ctx, const hya_v3_call_header_t *header,
    hya_v3_complete_fn complete, void *user, hya_v3_frame_fn frame,
    hya_v3_cancel_t *out_cancel);

typedef void (*hya_v3_cancel_fn)(void *ctx, hya_v3_cancel_t cancel);
typedef hya_v3_status_code_t (*hya_v3_alloc_batch_buf_fn)(void *ctx, size_t size,
    hya_v3_handle_t *out_slab_id, uint8_t **out_ptr);
typedef void (*hya_v3_release_batch_buf_fn)(void *ctx, hya_v3_handle_t slab_id);

typedef void (*hya_v3_frame_batch_fn)(void *user, uint64_t call_id,
    hya_v3_bytes_t frame, const hya_v3_attachments_t *attachments, uint64_t item_count);
typedef void (*hya_v3_invoke_fn)(void *ctx, const hya_v3_call_header_t *header,
    hya_v3_complete_fn complete, void *user, hya_v3_frame_batch_fn frame);

typedef void (*hya_v3_cancel_call_fn)(void *ctx, uint64_t call_id);

typedef hya_v3_status_code_t (*hya_v3_grant_fn)(void *ctx, uint64_t call_id, uint64_t credits);

typedef void (*hya_v3_release_handles_fn)(void *ctx, const hya_v3_handle_t *handles, size_t len);

typedef hya_v3_status_code_t (*hya_v3_finish_fn)(void *ctx);

enum {
    HYA_V3_HOST_TO_BUNDLE = 1,
    HYA_V3_BUNDLE_TO_HOST = 2
};

enum {
    HYA_V3_DELIVERY_LOSSLESS_ORDERED = 1,
    HYA_V3_DELIVERY_CONFLATABLE = 2,
    HYA_V3_DELIVERY_DROPPABLE = 3
};

enum {
    HYA_V3_CONDUIT_READABLE = 1,
    HYA_V3_CONDUIT_WRITABLE = 2,
    HYA_V3_CONDUIT_CLOSED = 3
};

enum {
    HYA_V3_CONDUIT_RECORD_DATA = 1,
    HYA_V3_CONDUIT_RECORD_LAG = 2
};

typedef struct hya_v3_conduit_desc {
    uint32_t struct_size;
    uint32_t direction;
    uint32_t delivery_class;
    uint32_t encoding;
    uint64_t session_byte_cap;
    hya_v3_bytes_t message_type;
    hya_v3_bytes_t filter;
} hya_v3_conduit_desc_t;

typedef struct hya_v3_conduit_grant {
    hya_v3_handle_t id;
    uint64_t conduit_cap;
    uint64_t max_record_bytes;
} hya_v3_conduit_grant_t;

typedef struct hya_v3_conduit_record {
    uint32_t kind;
    uint64_t seq;
    hya_v3_bytes_t conflation_key;
    hya_v3_attachment_t payload;
    uint64_t dropped;
    hya_v3_attachments_t attachments;
} hya_v3_conduit_record_t;

typedef struct hya_v3_conduit_batch {
    const hya_v3_conduit_record_t *ptr;
    size_t len;
} hya_v3_conduit_batch_t;

typedef struct hya_v3_conduit_push_result {
    size_t accepted;
    size_t dropped;
    size_t conflated;
    uint64_t credit_bytes;
} hya_v3_conduit_push_result_t;

typedef struct hya_v3_conduit_close_result {
    uint64_t undelivered_lossless;
} hya_v3_conduit_close_result_t;

typedef hya_v3_status_code_t (*hya_v3_conduit_open_fn)(void *ctx,
    hya_v3_handle_t token, const hya_v3_conduit_desc_t *desc,
    hya_v3_conduit_grant_t *out_grant);

typedef hya_v3_status_code_t (*hya_v3_conduit_push_fn)(void *ctx,
    hya_v3_handle_t id, const hya_v3_conduit_batch_t *batch,
    hya_v3_conduit_push_result_t *out_result);

typedef hya_v3_status_code_t (*hya_v3_conduit_drain_fn)(void *ctx,
    hya_v3_handle_t id, uint64_t max_bytes, hya_v3_conduit_batch_t *out_batch);

typedef hya_v3_status_code_t (*hya_v3_conduit_close_fn)(void *ctx,
    hya_v3_handle_t id, hya_v3_conduit_close_result_t *out_result);

typedef void (*hya_v3_conduit_notify_fn)(void *ctx, hya_v3_handle_t id,
    uint32_t edge);

typedef hya_v3_handle_t hya_v3_conduit_handle_t;
typedef uint32_t hya_v3_conduit_delivery_class_t;

typedef struct hya_v3_conduit_config {
    uint32_t struct_size;
    uint32_t direction;
    hya_v3_conduit_delivery_class_t delivery_class;
    uint32_t record_kind;
    uint64_t session_byte_cap;
    uint64_t global_byte_cap;
    size_t session_record_cap;
    size_t global_record_cap;
} hya_v3_conduit_config_t;

typedef struct hya_v3_conduit_record_header {
    uint32_t header_size;
    uint32_t kind;
    uint32_t flags;
    uint64_t session_id;
    uint64_t stream_id;
    uint64_t conflation_key;
    uint64_t seq;
    hya_v3_handle_t slab_id;
    size_t slab_offset;
    size_t payload_len;
} hya_v3_conduit_record_header_t;

typedef struct hya_v3_conduit_push_batch_result {
    size_t consumed;
    size_t dropped;
    size_t conflated;
} hya_v3_conduit_push_batch_result_t;

typedef struct hya_v3_conduit_read {
    hya_v3_conduit_record_header_t header;
    hya_v3_bytes_t payload;
} hya_v3_conduit_read_t;

typedef hya_v3_status_code_t (*hya_v3_conduit_open_batch_fn)(void *ctx,
    hya_v3_handle_t token, const hya_v3_conduit_config_t *config,
    hya_v3_conduit_handle_t *out_id);

typedef hya_v3_status_code_t (*hya_v3_conduit_push_batch_fn)(void *ctx,
    hya_v3_conduit_handle_t id, const void *headers, size_t len, size_t stride,
    hya_v3_conduit_push_batch_result_t *out_result);

typedef hya_v3_status_code_t (*hya_v3_conduit_drain_batch_fn)(void *ctx,
    hya_v3_conduit_handle_t id, uint64_t session_id, hya_v3_conduit_read_t *out,
    size_t capacity, size_t *out_len);

enum {
    HYA_V3_LOG_TRACE = 1,
    HYA_V3_LOG_DEBUG = 2,
    HYA_V3_LOG_INFO = 3,
    HYA_V3_LOG_WARN = 4,
    HYA_V3_LOG_ERROR = 5
};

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
    hya_v3_grant_fn grant;
    hya_v3_release_handles_fn release_handles;
    hya_v3_release_handles_fn release_batch_bufs;
    hya_v3_invoke_fn invoke;
    hya_v3_cancel_call_fn cancel_call;
    hya_v3_conduit_open_batch_fn conduit_open_batch;
    hya_v3_conduit_push_batch_fn conduit_push_batch;
    hya_v3_conduit_drain_batch_fn conduit_drain_batch;
} hya_v3_host_table_t;

/* Optional unary binary Driver. Check struct_size and the pointer first.
 * Called on the host task with an exported Driver handle and a 32-byte
 * schema digest. Both steps are synchronous, pure and bounded. No I/O,
 * waits, retaining inputs, calling other host functions or scheduling work.
 * The host keeps the generation live until the step returns. Steps may run
 * concurrently. The host may omit FINISH on failure or cancellation.
 *
 * BEGIN receives an empty provider. Emit a protobuf InvokeCapabilityRequest
 * containing exact (matching schema) and optional preferred_provider, with
 * an empty payload field. Pass the business bytes separately. The host
 * validates and executes the request with the current session and grants.
 * FINISH receives the selected UTF-8 provider and the service reply. Emit
 * an empty route and the transformed reply. All payloads use the same schema.
 * Routes and provider names are bounded by HYA_V3_BINARY_MAX_ROUTE.
 * Both steps borrow up to HYA_V3_BUS_MAX_PAYLOAD business bytes directly.
 * HYA_V3_BINARY_MAX_PAYLOAD is the legacy inline RPC threshold. Earlier
 * peers may reject larger inputs. Never replay a dispatched invocation.
 *
 * On success call emit exactly once before returning OK. On error return a
 * non-OK code without emitting. Inputs expire on step return. The two emit
 * slices are borrowed only until emit returns. Never retain user or emit. */
enum {
    HYA_V3_BINARY_BEGIN = 1,
    HYA_V3_BINARY_FINISH = 2,
    HYA_V3_BINARY_MAX_ROUTE = 4096,
    HYA_V3_BINARY_MAX_PAYLOAD = 24576,
    HYA_V3_BUS_MAX_PAYLOAD = 16777216
};

typedef void (*hya_v3_binary_emit_fn)(void *user, hya_v3_bytes_t route,
    hya_v3_bytes_t payload);
typedef hya_v3_status_code_t (*hya_v3_binary_driver_fn)(void *ctx,
    hya_v3_handle_t handle, uint32_t phase, hya_v3_bytes_t schema,
    hya_v3_bytes_t provider, hya_v3_bytes_t payload, hya_v3_binary_emit_fn emit,
    void *user);

enum {
    HYA_V3_JSON_BEGIN = 1,
    HYA_V3_JSON_FINISH = 2,
    HYA_V3_JSON_MISSING = 0,
    HYA_V3_JSON_TEXT = 1,
    HYA_V3_JSON_TRUE = 2,
    HYA_V3_JSON_FALSE = 3,
    HYA_V3_JSON_OTHER = 4,
    HYA_V3_JSON_MAX_STDOUT = 262144
};

typedef uint32_t (*hya_v3_json_get_fn)(void *user, hya_v3_bytes_t key, hya_v3_bytes_t *out);
typedef hya_v3_status_code_t (*hya_v3_json_driver_fn)(void *ctx,
    hya_v3_handle_t handle, uint32_t phase, hya_v3_status_code_t status,
    hya_v3_bytes_t provider, hya_v3_bytes_t payload, hya_v3_json_get_fn get,
    hya_v3_binary_emit_fn emit, void *user);

typedef struct hya_v3_bundle_table {
    uint32_t abi_major;
    uint32_t struct_size;
    void *ctx;
    uint32_t bootstrap_encoding;
    hya_v3_call_fn call;
    hya_v3_cancel_fn cancel;
    hya_v3_conduit_notify_fn conduit_notify;
    hya_v3_grant_fn grant;
    hya_v3_release_handles_fn release_handles;
    hya_v3_finish_fn finish;
    hya_v3_invoke_fn invoke;
    hya_v3_cancel_call_fn cancel_call;
    hya_v3_binary_driver_fn binary_driver;
    hya_v3_json_driver_fn json_driver;
} hya_v3_bundle_table_t;

#define HYA_V3_HOST_TABLE_V3_0_SIZE \
    (offsetof(hya_v3_host_table_t, log) + sizeof(hya_v3_log_fn))
#define HYA_V3_BUNDLE_TABLE_V3_0_SIZE \
    (offsetof(hya_v3_bundle_table_t, conduit_notify) + sizeof(hya_v3_conduit_notify_fn))
#define HYA_V3_CALL_HEADER_V3_0_SIZE \
    (offsetof(hya_v3_call_header_t, attachments) + sizeof(hya_v3_attachments_t))

#define HYA_V3_HAS_FIELD(table, type, field) \
    ((table)->struct_size >= offsetof(type, field) + sizeof((table)->field))

typedef hya_v3_status_code_t (*hya_v3_entry_fn)(
    const hya_v3_host_table_t *host, hya_v3_bundle_table_t *bundle);

hya_v3_status_code_t hya_v3_entry(const hya_v3_host_table_t *host,
    hya_v3_bundle_table_t *bundle);

#ifdef __cplusplus
}
#endif

#endif
