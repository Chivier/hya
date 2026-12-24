#ifndef HYA_BUNDLE_H
#define HYA_BUNDLE_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define HYA_V3_ABI_MAJOR 3

/* BEGIN GENERATED DISPATCH IDS */
#define HYA_V3_INTERFACE_SESSION_STORE 1
#define HYA_V3_SESSION_STORE_SESSION_EXISTS 1
#define HYA_V3_SESSION_STORE_READ_EVENTS 2
#define HYA_V3_SESSION_STORE_APPEND_EVENTS 3
#define HYA_V3_SESSION_STORE_APPEND_EXTENSION_EVENT 4
#define HYA_V3_SESSION_STORE_READ_PROJECTION 5
#define HYA_V3_SESSION_STORE_READ_EXTENSION_STATE 6
#define HYA_V3_SESSION_STORE_SESSION_METADATA 7
#define HYA_V3_SESSION_STORE_RUNTIME_OWNER_ID 8
#define HYA_V3_SESSION_STORE_FIND_SESSIONS_WITH_EXTENSION 9
#define HYA_V3_SESSION_STORE_STAGE_EXTENSION_EVENT 10
#define HYA_V3_SESSION_STORE_APPEND_BATCH 11
#define HYA_V3_SESSION_STORE_PROJECT_CHANGES 12
#define HYA_V3_SESSION_STORE_ALLOWED_WORKSPACE_ROOTS 13
#define HYA_V3_INTERFACE_BUNDLE_STORAGE 2
#define HYA_V3_BUNDLE_STORAGE_GET_TRANSIENT_STATE 1
#define HYA_V3_BUNDLE_STORAGE_SET_TRANSIENT_STATE 2
#define HYA_V3_BUNDLE_STORAGE_SUBSCRIBE_TRANSIENT_STATE 3
#define HYA_V3_BUNDLE_STORAGE_GET_STATE 4
#define HYA_V3_BUNDLE_STORAGE_PUT_STATE 5
#define HYA_V3_BUNDLE_STORAGE_ACQUIRE_CLAIM 6
#define HYA_V3_BUNDLE_STORAGE_RENEW_CLAIM 7
#define HYA_V3_BUNDLE_STORAGE_RELEASE_CLAIM 8
#define HYA_V3_BUNDLE_STORAGE_READ_CLAIM 9
#define HYA_V3_BUNDLE_STORAGE_LIST_CLAIMS 10
#define HYA_V3_INTERFACE_TURN_RUNNER 3
#define HYA_V3_TURN_RUNNER_RUN_TURN 1
#define HYA_V3_TURN_RUNNER_RUN_TURN_WITH_ADMISSION 2
#define HYA_V3_TURN_RUNNER_STOP_FENCED_SIDECAR 3
#define HYA_V3_TURN_RUNNER_SPAWN_SESSION_AND_RUN 4
#define HYA_V3_TURN_RUNNER_CANCEL_TURN 5
#define HYA_V3_TURN_RUNNER_TURN_STATUS 6
#define HYA_V3_TURN_RUNNER_USER_TEXT 7
#define HYA_V3_TURN_RUNNER_DRAIN_CAUSE 8
#define HYA_V3_INTERFACE_MODEL_CALLER 4
#define HYA_V3_MODEL_CALLER_COMPLETE 1
#define HYA_V3_MODEL_CALLER_STREAM 2
#define HYA_V3_MODEL_CALLER_COMPACT_WINDOW 3
#define HYA_V3_MODEL_CALLER_RESOLVE_MODEL_ROUTE 4
#define HYA_V3_MODEL_CALLER_MODEL_CATALOG 5
#define HYA_V3_INTERFACE_EVENT_BUS 5
#define HYA_V3_EVENT_BUS_SUBSCRIBE 1
#define HYA_V3_EVENT_BUS_PUBLISH_EXTENSION 2
#define HYA_V3_INTERFACE_CATALOG_READER 6
#define HYA_V3_CATALOG_READER_GET_AGENT 1
#define HYA_V3_CATALOG_READER_GET_BUNDLE 2
#define HYA_V3_CATALOG_READER_BUNDLE_CONFIG 3
#define HYA_V3_CATALOG_READER_GLOBAL_CONFIG 4
#define HYA_V3_CATALOG_READER_RESOLVE_SCOPE_CATALOG 5
#define HYA_V3_CATALOG_READER_AGENT_CALL_OPTIONS 6
#define HYA_V3_CATALOG_READER_AUTHORIZE_AGENT_RUN 7
#define HYA_V3_CATALOG_READER_AUTHORIZE_PERMISSION 8
#define HYA_V3_CATALOG_READER_GET_RUNTIME_CONTEXT 9
#define HYA_V3_INTERFACE_EXTENSION_REGISTRY 7
#define HYA_V3_EXTENSION_REGISTRY_HAS_BUNDLE 1
#define HYA_V3_EXTENSION_REGISTRY_INVOKE_BUNDLE_API 2
#define HYA_V3_EXTENSION_REGISTRY_HAS_HOOK 3
#define HYA_V3_EXTENSION_REGISTRY_INVOKE_HOOK 4
#define HYA_V3_INTERFACE_DEADLINE_SERVICE 8
#define HYA_V3_DEADLINE_SERVICE_GET_WATERMARKS 1
#define HYA_V3_DEADLINE_SERVICE_TAKE_NOTICE 2
#define HYA_V3_DEADLINE_SERVICE_MARK_NOTIFIED 3
#define HYA_V3_INTERFACE_BACKGROUND_JOBS 9
#define HYA_V3_BACKGROUND_JOBS_ADMIT 1
#define HYA_V3_BACKGROUND_JOBS_CANCEL 2
#define HYA_V3_BACKGROUND_JOBS_DRAIN 3
#define HYA_V3_BACKGROUND_JOBS_REGISTER 4
#define HYA_V3_BACKGROUND_JOBS_WAIT_FOR_CANCELLATION 5
#define HYA_V3_BACKGROUND_JOBS_COMPLETE 6
#define HYA_V3_INTERFACE_BUSY_LEASES 10
#define HYA_V3_BUSY_LEASES_ACQUIRE 1
#define HYA_V3_BUSY_LEASES_RELEASE 2
#define HYA_V3_INTERFACE_STREAM_GOVERNOR 11
#define HYA_V3_STREAM_GOVERNOR_CONFIGURE 1
#define HYA_V3_INTERFACE_REWRITE_HOST 12
#define HYA_V3_REWRITE_HOST_READ_TRANSCRIPT 1
#define HYA_V3_REWRITE_HOST_BEFORE_COMPACTION 2
#define HYA_V3_REWRITE_HOST_AFTER_COMPACTION 3
#define HYA_V3_REWRITE_HOST_MEASURE 4
#define HYA_V3_REWRITE_HOST_SPILL 5
#define HYA_V3_REWRITE_HOST_APPEND 6
#define HYA_V3_REWRITE_HOST_COMPLETE 7
#define HYA_V3_REWRITE_HOST_COMPACT_WINDOW 8
#define HYA_V3_INTERFACE_TOOL_HOST 13
#define HYA_V3_TOOL_HOST_APPLY_EFFECTS 1
#define HYA_V3_TOOL_HOST_LIST_NESTED 2
#define HYA_V3_TOOL_HOST_CALL_NESTED 3
#define HYA_V3_TOOL_HOST_WORKSPACE_STATE 4
#define HYA_V3_TOOL_HOST_RUN_AGENT 5
#define HYA_V3_TOOL_HOST_READ_SKILL 6
#define HYA_V3_TOOL_HOST_READ_CONTEXT 7
#define HYA_V3_TOOL_HOST_STORE_ARTIFACT 8
#define HYA_V3_INTERFACE_PROVIDER_ACCOUNTS 14
#define HYA_V3_PROVIDER_ACCOUNTS_LIST_ACCOUNTS 1
#define HYA_V3_PROVIDER_ACCOUNTS_SET_ACTIVE_ACCOUNT 2
#define HYA_V3_PROVIDER_ACCOUNTS_PROBE_ACCOUNT 3
#define HYA_V3_INTERFACE_INTERACTIONS 15
#define HYA_V3_INTERACTIONS_LIST_INTERACTIONS 1
#define HYA_V3_INTERACTIONS_RESPOND_INTERACTION 2
#define HYA_V3_INTERFACE_CAPABILITY_DIRECTORY 16
#define HYA_V3_CAPABILITY_DIRECTORY_DISCOVER 1
#define HYA_V3_CAPABILITY_DIRECTORY_INVOKE 2
#define HYA_V3_CAPABILITY_DIRECTORY_INVOKE_NEXT 3
#define HYA_V3_CAPABILITY_DIRECTORY_OPEN_STREAM 4
#define HYA_V3_INTERFACE_HANDSHAKE 100
#define HYA_V3_HANDSHAKE_DESCRIBE 1
#define HYA_V3_HANDSHAKE_NEGOTIATE 2
#define HYA_V3_INTERFACE_SERVICE 101
#define HYA_V3_SERVICE_START 1
#define HYA_V3_SERVICE_STOP 2
#define HYA_V3_SERVICE_HEALTH 3
#define HYA_V3_SERVICE_CANCEL_SESSION 4
#define HYA_V3_SERVICE_WAIT_SESSION_IDLE 5
#define HYA_V3_INTERFACE_HOOK 102
#define HYA_V3_HOOK_INTERCEPT 1
#define HYA_V3_HOOK_INVOKE_DECLARED 2
#define HYA_V3_HOOK_AWAIT_READINESS 3
#define HYA_V3_INTERFACE_DRIVER 103
#define HYA_V3_DRIVER_RUN 1
#define HYA_V3_INTERFACE_BUNDLE_API 104
#define HYA_V3_BUNDLE_API_HANDLE 1
#define HYA_V3_INTERFACE_URI_HANDLER 105
#define HYA_V3_URI_HANDLER_READ 1
#define HYA_V3_URI_HANDLER_WRITE 2
#define HYA_V3_INTERFACE_ADMISSION 106
#define HYA_V3_ADMISSION_ADMIT 1
#define HYA_V3_INTERFACE_REDUCER 107
#define HYA_V3_REDUCER_INIT 1
#define HYA_V3_REDUCER_APPLY 2
#define HYA_V3_REDUCER_READ 3
#define HYA_V3_REDUCER_RELEASE 4
#define HYA_V3_INTERFACE_TOOL 108
#define HYA_V3_TOOL_SUBMIT_BATCH 1
#define HYA_V3_TOOL_CANCEL_OPERATION 2
#define HYA_V3_TOOL_EFFECTS 3
#define HYA_V3_TOOL_CANCEL_BATCH 4
#define HYA_V3_INTERFACE_REWRITER 109
#define HYA_V3_REWRITER_BEFORE_ROUND 1
#define HYA_V3_REWRITER_REWRITE_NOW 2
#define HYA_V3_INTERFACE_POST_WRITE 110
#define HYA_V3_POST_WRITE_NORMALIZE 1
#define HYA_V3_INTERFACE_COMMIT_OBSERVER 111
#define HYA_V3_COMMIT_OBSERVER_COMMITTED 1
#define HYA_V3_INTERFACE_CAPABILITY_PROVIDER 112
#define HYA_V3_CAPABILITY_PROVIDER_EXECUTE 1
#define HYA_V3_CAPABILITY_PROVIDER_OPEN_STREAM 2
#define HYA_V3_INTERFACE_PROTOCOL 201
#define HYA_V3_PROTOCOL_ENCODE 1
#define HYA_V3_PROTOCOL_OPEN_DECODER 2
#define HYA_V3_PROTOCOL_DECODE_READ 3
#define HYA_V3_PROTOCOL_RELEASE_DECODER 4
#define HYA_V3_PROTOCOL_RELEASE_ENCODER 5
#define HYA_V3_PROTOCOL_CATALOG_REQUEST 6
#define HYA_V3_PROTOCOL_CATALOG_PARSE 7
#define HYA_V3_PROTOCOL_COMPACT_REQUEST 8
#define HYA_V3_PROTOCOL_COMPACT_REPLY 9
#define HYA_V3_INTERFACE_OAUTH 202
#define HYA_V3_OAUTH_START 1
#define HYA_V3_OAUTH_ADVANCE 2
#define HYA_V3_OAUTH_RELEASE 3
#define HYA_V3_OAUTH_REVOKE 4
#define HYA_V3_INTERFACE_OAUTH_HOST 203
#define HYA_V3_OAUTH_HOST_POST 1
#define HYA_V3_OAUTH_HOST_SAVE_CREDENTIAL 2
/* END GENERATED DISPATCH IDS */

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
    HYA_V3_STATUS_TRY_AGAIN = 17, /* conduit backpressure */
    HYA_V3_STATUS_CLOSED = 18     /* conduit terminal state */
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
 * Callbacks enqueue work and return without waiting for I/O or an executor.
 * Rust entry points catch unwinds and C++ entry points catch exceptions.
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
/* Advisory and idempotent. Pass the opaque token returned by call.
 * Zero is not a token. Cancellation never calls complete itself. The host
 * may call it while a terminal callback for the same call is blocked, so it
 * must not wait on a lock held across complete. */
typedef void (*hya_v3_cancel_fn)(void *ctx, hya_v3_cancel_t cancel);
typedef hya_v3_status_code_t (*hya_v3_alloc_batch_buf_fn)(void *ctx, size_t size,
    hya_v3_handle_t *out_slab_id, uint8_t **out_ptr);
typedef void (*hya_v3_release_batch_buf_fn)(void *ctx, hya_v3_handle_t slab_id);

/* Invoke schedules work and returns without waiting. Reject through complete.
 * A stream starts with zero item credits. Its nonempty batches consume
 * item_count credits before delivery and are serialized per call. */
typedef void (*hya_v3_frame_batch_fn)(void *user, uint64_t call_id,
    hya_v3_bytes_t frame, const hya_v3_attachments_t *attachments, uint64_t item_count);
typedef void (*hya_v3_invoke_fn)(void *ctx, const hya_v3_call_header_t *header,
    hya_v3_complete_fn complete, void *user, hya_v3_frame_batch_fn frame);
/* Advisory and idempotent. Uses header->call_id, independently of legacy tokens.
 * The host holds no lock that complete needs while calling it, and may call it
 * after the terminal callback started; ignore ids that are no longer active. */
typedef void (*hya_v3_cancel_call_fn)(void *ctx, uint64_t call_id);

/* Add credits without invoking callbacks inline. A finished or missing call
 * returns NOT_FOUND. Overflow returns OUT_OF_RANGE without changing credit. */
typedef hya_v3_status_code_t (*hya_v3_grant_fn)(void *ctx, uint64_t call_id, uint64_t credits);
/* Borrow handles through return. len=1 releases a single handle. Unknown or
 * already released handles are ignored. Release never invokes callbacks. */
typedef void (*hya_v3_release_handles_fn)(void *ctx, const hya_v3_handle_t *handles, size_t len);
/* Called after Service.Stop and terminal callbacks. OK acknowledges that no
 * bundle thread will use the host table or ctx again and disposes of bundle
 * ctx. A non-OK result leaves both contexts valid. Never call back into host.
 * Calls still running at the host's teardown deadline skip finish and leak
 * both contexts, as does a finish that has not returned by that deadline. */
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
    hya_v3_bytes_t message_type; /* protobuf fully qualified message name */
    hya_v3_bytes_t filter;       /* hya.native.v3.stream.EventFilter */
} hya_v3_conduit_desc_t;

typedef struct hya_v3_conduit_grant {
    hya_v3_handle_t id;
    uint64_t conduit_cap;
    uint64_t max_record_bytes;
} hya_v3_conduit_grant_t;

typedef struct hya_v3_conduit_record {
    uint32_t kind;
    uint64_t seq;
    hya_v3_bytes_t conflation_key; /* empty outside conflatable delivery */
    hya_v3_attachment_t payload;
    uint64_t dropped; /* nonzero only for LAG, seq is the resync watermark */
    hya_v3_attachments_t attachments; /* record-local attachment index space */
} hya_v3_conduit_record_t;

typedef struct hya_v3_conduit_batch {
    const hya_v3_conduit_record_t *ptr;
    size_t len;
} hya_v3_conduit_batch_t;

typedef struct hya_v3_conduit_push_result {
    size_t accepted; /* input prefix consumed, including conflated records */
    size_t dropped; /* unread records evicted */
    size_t conflated; /* unread records replaced */
    uint64_t credit_bytes;
} hya_v3_conduit_push_result_t;

typedef struct hya_v3_conduit_close_result {
    uint64_t undelivered_lossless;
} hya_v3_conduit_close_result_t;

/* The prototype open, push and drain slots are reserved on production hosts.
 * Use the batch slots below.
 * Open reserves max_record_bytes of global credit, with
 * 0 < max_record_bytes <= conduit_cap. Open can fail RESOURCE_EXHAUSTED.
 * Charge the record, its descriptor array, key and inline bytes to the
 * conduit. The host slab budget covers retained slab backing bytes. */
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
/* Shared close slot for batch conduits. */
typedef hya_v3_status_code_t (*hya_v3_conduit_close_fn)(void *ctx,
    hya_v3_handle_t id, hya_v3_conduit_close_result_t *out_result);
/* For batch conduits, schedule work and return without blocking. READABLE
 * follows a session going empty -> nonempty. WRITABLE follows an armed push that can make
 * progress. CLOSED supersedes pending edges. Callbacks are asynchronous,
 * coalesced, serialized per conduit, and drained before finish. */
typedef void (*hya_v3_conduit_notify_fn)(void *ctx, hya_v3_handle_t id,
    uint32_t edge);

/* Batch conduit configuration, fixed at open. Byte caps include the fixed
 * record header and the entire backing slab. Each session cap is at most
 * half its corresponding conduit-wide cap. */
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
    uint64_t session_id; /* nonzero, peer-agreed routing key */
    uint64_t stream_id;
    uint64_t conflation_key;
    uint64_t seq;
    hya_v3_handle_t slab_id; /* zero for an empty payload */
    size_t slab_offset;
    size_t payload_len;
} hya_v3_conduit_record_header_t;

typedef struct hya_v3_conduit_push_batch_result {
    size_t consumed; /* input prefix whose slab ownership transferred */
    size_t dropped;  /* dropped inputs within consumed */
    size_t conflated; /* unread records replaced by inputs within consumed */
} hya_v3_conduit_push_batch_result_t;

typedef struct hya_v3_conduit_read {
    hya_v3_conduit_record_header_t header;
    hya_v3_bytes_t payload; /* valid until the receiver releases header.slab_id */
} hya_v3_conduit_read_t;

/* Use a live context token. The returned handle belongs to this bundle
 * generation and remains valid independently of the originating call. */
typedef hya_v3_status_code_t (*hya_v3_conduit_open_batch_fn)(void *ctx,
    hya_v3_handle_t token, const hya_v3_conduit_config_t *config,
    hya_v3_conduit_handle_t *out_id);
/* headers points to len initialized headers spaced stride bytes apart.
 * header_size is at least sizeof(hya_v3_conduit_record_header_t) and at
 * most stride. The host reads only the known prefix. A slab ID may appear
 * once in a batch. TRY_AGAIN arms a writable edge for the first unconsumed
 * record. Drop or conflation reclaims the affected slab in the host. */
typedef hya_v3_status_code_t (*hya_v3_conduit_push_batch_fn)(void *ctx,
    hya_v3_conduit_handle_t id, const void *headers, size_t len, size_t stride,
    hya_v3_conduit_push_batch_result_t *out_result);
/* Drain into caller storage. session_id=0 selects round-robin drainage;
 * any other value selects that session. On OK, out_len can be zero.
 * Each returned nonzero slab ID belongs to the caller, even for a kind it
 * skips. Release by ID through release_batch_bufs or release_batch_buf. */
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

/* Optional JSON Driver for one exact directory invocation. Independently
 * check struct_size and the pointer. Both steps obey the binary Driver's
 * lifetime, concurrency and purity rules. The only callbacks permitted here
 * are get during BEGIN and emit once on success. Never retain their pointers.
 *
 * BEGIN takes OK status, empty provider and payload, and non-null get.
 * get(user, key, out) reads a top-level member by UTF-8 key (at most
 * HYA_V3_BINARY_MAX_ROUTE bytes). It returns MISSING, TEXT, TRUE, FALSE or
 * OTHER (including null). Only TEXT writes a borrowed UTF-8 value to out.
 * Text stays live until BEGIN returns, even across subsequent lookups.
 * Call get and emit serially on the thread running this step.
 * Emit the same payload-free protobuf route and separate business payload
 * as binary BEGIN, with the same size limits. Only an unmatched BEGIN may
 * return UNIMPLEMENTED without emitting to request ordinary Driver.Run.
 *
 * FINISH takes null get. OK status carries a nonempty UTF-8 provider and
 * the reply bytes, bounded by HYA_V3_BINARY_MAX_ROUTE and HYA_V3_BUS_MAX_PAYLOAD.
 * A directory error carries its non-OK status and two empty slices. Emit
 * an empty route and UTF-8 stdout (at most HYA_V3_JSON_MAX_STDOUT bytes).
 * Never retry or fall back after selecting a route. */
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

/* Fixed v3.0 prefixes. Future fields append after these prefixes. */
#define HYA_V3_HOST_TABLE_V3_0_SIZE \
    (offsetof(hya_v3_host_table_t, log) + sizeof(hya_v3_log_fn))
#define HYA_V3_BUNDLE_TABLE_V3_0_SIZE \
    (offsetof(hya_v3_bundle_table_t, conduit_notify) + sizeof(hya_v3_conduit_notify_fn))
#define HYA_V3_CALL_HEADER_V3_0_SIZE \
    (offsetof(hya_v3_call_header_t, attachments) + sizeof(hya_v3_attachments_t))

/* Check the advertised size before reading an optional function. */
#define HYA_V3_HAS_FIELD(table, type, field) \
    ((table)->struct_size >= offsetof(type, field) + sizeof((table)->field))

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

#ifdef __cplusplus
}
#endif

#endif
