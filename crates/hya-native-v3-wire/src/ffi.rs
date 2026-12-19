//! C-compatible types from the standalone `hya_bundle.h` header.
use core::ffi::c_void;

/// C type `hya_v3_status_code_t`.
pub type StatusCode = u32;

/// C type `hya_v3_handle_t`.
pub type Handle = u64;

/// C type `hya_v3_cancel_t`.
pub type Cancel = Handle;

/// C type `hya_v3_conduit_handle_t`.
pub type ConduitHandle = Handle;

/// C type `hya_v3_conduit_delivery_class_t`.
pub type ConduitDeliveryClass = u32;

/// C constant `HYA_V3_ABI_MAJOR`.
pub const ABI_MAJOR: u32 = 3;

/// C constant `HYA_V3_STATUS_OK`.
pub const STATUS_OK: u32 = 0;

/// C constant `HYA_V3_STATUS_CANCELLED`.
pub const STATUS_CANCELLED: u32 = 1;

/// C constant `HYA_V3_STATUS_UNKNOWN`.
pub const STATUS_UNKNOWN: u32 = 2;

/// C constant `HYA_V3_STATUS_INVALID_ARGUMENT`.
pub const STATUS_INVALID_ARGUMENT: u32 = 3;

/// C constant `HYA_V3_STATUS_DEADLINE_EXCEEDED`.
pub const STATUS_DEADLINE_EXCEEDED: u32 = 4;

/// C constant `HYA_V3_STATUS_NOT_FOUND`.
pub const STATUS_NOT_FOUND: u32 = 5;

/// C constant `HYA_V3_STATUS_ALREADY_EXISTS`.
pub const STATUS_ALREADY_EXISTS: u32 = 6;

/// C constant `HYA_V3_STATUS_PERMISSION_DENIED`.
pub const STATUS_PERMISSION_DENIED: u32 = 7;

/// C constant `HYA_V3_STATUS_RESOURCE_EXHAUSTED`.
pub const STATUS_RESOURCE_EXHAUSTED: u32 = 8;

/// C constant `HYA_V3_STATUS_FAILED_PRECONDITION`.
pub const STATUS_FAILED_PRECONDITION: u32 = 9;

/// C constant `HYA_V3_STATUS_ABORTED`.
pub const STATUS_ABORTED: u32 = 10;

/// C constant `HYA_V3_STATUS_OUT_OF_RANGE`.
pub const STATUS_OUT_OF_RANGE: u32 = 11;

/// C constant `HYA_V3_STATUS_UNIMPLEMENTED`.
pub const STATUS_UNIMPLEMENTED: u32 = 12;

/// C constant `HYA_V3_STATUS_INTERNAL`.
pub const STATUS_INTERNAL: u32 = 13;

/// C constant `HYA_V3_STATUS_UNAVAILABLE`.
pub const STATUS_UNAVAILABLE: u32 = 14;

/// C constant `HYA_V3_STATUS_DATA_LOSS`.
pub const STATUS_DATA_LOSS: u32 = 15;

/// C constant `HYA_V3_STATUS_UNAUTHENTICATED`.
pub const STATUS_UNAUTHENTICATED: u32 = 16;

/// Conduit push accepted a prefix and armed a capacity edge.
pub const STATUS_TRY_AGAIN: u32 = 17;

/// The conduit is closed.
pub const STATUS_CLOSED: u32 = 18;

/// C constant `HYA_V3_ENCODING_PROTOBUF`.
pub const ENCODING_PROTOBUF: u32 = 1;

/// C constant `HYA_V3_ENCODING_PROTOJSON`.
pub const ENCODING_PROTOJSON: u32 = 2;

/// C constant `HYA_V3_ATTACHMENT_BORROWED`.
pub const ATTACHMENT_BORROWED: u32 = 1;

/// C constant `HYA_V3_ATTACHMENT_SLAB`.
pub const ATTACHMENT_SLAB: u32 = 2;

/// C constant `HYA_V3_MEDIA_JSON`.
pub const MEDIA_JSON: u32 = 1;

/// C constant `HYA_V3_MEDIA_TEXT`.
pub const MEDIA_TEXT: u32 = 2;

/// C constant `HYA_V3_MEDIA_OPAQUE`.
pub const MEDIA_OPAQUE: u32 = 3;

/// C constant `HYA_V3_HOST_TO_BUNDLE`.
pub const HOST_TO_BUNDLE: u32 = 1;

/// C constant `HYA_V3_BUNDLE_TO_HOST`.
pub const BUNDLE_TO_HOST: u32 = 2;

/// C constant `HYA_V3_DELIVERY_LOSSLESS_ORDERED`.
pub const DELIVERY_LOSSLESS_ORDERED: u32 = 1;

/// C constant `HYA_V3_DELIVERY_CONFLATABLE`.
pub const DELIVERY_CONFLATABLE: u32 = 2;

/// C constant `HYA_V3_DELIVERY_DROPPABLE`.
pub const DELIVERY_DROPPABLE: u32 = 3;

/// C constant `HYA_V3_CONDUIT_READABLE`.
pub const CONDUIT_READABLE: u32 = 1;

/// C constant `HYA_V3_CONDUIT_WRITABLE`.
pub const CONDUIT_WRITABLE: u32 = 2;

/// C constant `HYA_V3_CONDUIT_CLOSED`.
pub const CONDUIT_CLOSED: u32 = 3;

/// C constant `HYA_V3_CONDUIT_RECORD_DATA`.
pub const CONDUIT_RECORD_DATA: u32 = 1;

/// C constant `HYA_V3_CONDUIT_RECORD_LAG`.
pub const CONDUIT_RECORD_LAG: u32 = 2;

/// C constant `HYA_V3_LOG_TRACE`.
pub const LOG_TRACE: u32 = 1;

/// C constant `HYA_V3_LOG_DEBUG`.
pub const LOG_DEBUG: u32 = 2;

/// C constant `HYA_V3_LOG_INFO`.
pub const LOG_INFO: u32 = 3;

/// C constant `HYA_V3_LOG_WARN`.
pub const LOG_WARN: u32 = 4;

/// C constant `HYA_V3_LOG_ERROR`.
pub const LOG_ERROR: u32 = 5;

/// C layout `hya_v3_bytes_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Bytes {
    /// C field `ptr`.
    pub ptr: *const u8,
    /// C field `len`.
    pub len: usize,
}

/// C layout `hya_v3_attachment_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Attachment {
    /// C field `kind`.
    pub kind: u32,
    /// C field `bytes`.
    pub bytes: Bytes,
    /// C field `slab_id`.
    pub slab_id: Handle,
    /// C field `media`.
    pub media: u32,
}

/// C layout `hya_v3_attachments_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Attachments {
    /// C field `ptr`.
    pub ptr: *const Attachment,
    /// C field `len`.
    pub len: usize,
}

/// C layout `hya_v3_status_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Status {
    /// C field `code`.
    pub code: StatusCode,
    /// C field `message`.
    pub message: Bytes,
    /// C field `detail`.
    pub detail: Bytes,
}

/// C layout `hya_v3_call_header_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct CallHeader {
    /// C field `struct_size`.
    pub struct_size: u32,
    /// C field `call_id`.
    pub call_id: u64,
    /// C field `interface_id`.
    pub interface_id: u32,
    /// C field `method_id`.
    pub method_id: u32,
    /// C field `encoding`.
    pub encoding: u32,
    /// C field `deadline_mono_ns`.
    pub deadline_mono_ns: u64,
    /// C field `budget_ns`.
    pub budget_ns: u64,
    /// C field `context_token`.
    pub context_token: Handle,
    /// C field `request`.
    pub request: Bytes,
    /// C field `attachments`.
    pub attachments: Attachments,
}

/// C layout `hya_v3_conduit_desc_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConduitDesc {
    /// C field `struct_size`.
    pub struct_size: u32,
    /// C field `direction`.
    pub direction: u32,
    /// C field `delivery_class`.
    pub delivery_class: u32,
    /// C field `encoding`.
    pub encoding: u32,
    /// C field `session_byte_cap`.
    pub session_byte_cap: u64,
    /// C field `message_type`.
    pub message_type: Bytes,
    /// C field `filter`.
    pub filter: Bytes,
}

/// C layout `hya_v3_conduit_grant_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConduitGrant {
    /// C field `id`.
    pub id: Handle,
    /// C field `conduit_cap`.
    pub conduit_cap: u64,
    /// C field `max_record_bytes`.
    pub max_record_bytes: u64,
}

/// C layout `hya_v3_conduit_record_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConduitRecord {
    /// C field `kind`.
    pub kind: u32,
    /// C field `seq`.
    pub seq: u64,
    /// C field `conflation_key`.
    pub conflation_key: Bytes,
    /// C field `payload`.
    pub payload: Attachment,
    /// C field `dropped`.
    pub dropped: u64,
    /// Record-local attachment index space.
    pub attachments: Attachments,
}

/// C layout `hya_v3_conduit_batch_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConduitBatch {
    /// C field `ptr`.
    pub ptr: *const ConduitRecord,
    /// C field `len`.
    pub len: usize,
}

/// C layout `hya_v3_conduit_push_result_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConduitPushResult {
    /// C field `accepted`.
    pub accepted: usize,
    /// C field `dropped`.
    pub dropped: usize,
    /// C field `conflated`.
    pub conflated: usize,
    /// C field `credit_bytes`.
    pub credit_bytes: u64,
}

/// C layout `hya_v3_conduit_close_result_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConduitCloseResult {
    /// C field `undelivered_lossless`.
    pub undelivered_lossless: u64,
}

/// C layout `hya_v3_conduit_config_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConduitConfig {
    /// Size of the supplied configuration.
    pub struct_size: u32,
    /// Direction from the bundle's perspective.
    pub direction: u32,
    /// Delivery policy.
    pub delivery_class: ConduitDeliveryClass,
    /// Nominal record kind understood by the peers.
    pub record_kind: u32,
    /// Per-session bytes including headers and backing slabs.
    pub session_byte_cap: u64,
    /// Total bytes including headers and backing slabs.
    pub global_byte_cap: u64,
    /// Per-session record limit.
    pub session_record_cap: usize,
    /// Total record limit.
    pub global_record_cap: usize,
}

/// C layout `hya_v3_conduit_record_header_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConduitRecordHeader {
    /// Size of the supplied header, including any extension.
    pub header_size: u32,
    /// Payload kind.
    pub kind: u32,
    /// Application flags.
    pub flags: u32,
    /// Nonzero routing key.
    pub session_id: u64,
    /// Application stream ID.
    pub stream_id: u64,
    /// Key within the session for conflatable delivery.
    pub conflation_key: u64,
    /// Application sequence number.
    pub seq: u64,
    /// Host allocation ID, or zero for an empty payload.
    pub slab_id: Handle,
    /// Start of the initialized range in the slab.
    pub slab_offset: usize,
    /// Length of the initialized range.
    pub payload_len: usize,
}

/// C layout `hya_v3_conduit_push_batch_result_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConduitPushBatchResult {
    /// Length of the input prefix consumed, including drops.
    pub consumed: usize,
    /// Count of dropped inputs in the prefix.
    pub dropped: usize,
    /// Count of unread records replaced by inputs in the prefix.
    pub conflated: usize,
}

/// C layout `hya_v3_conduit_read_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct ConduitRead {
    /// Known header prefix, with a newly transferred slab ID.
    pub header: ConduitRecordHeader,
    /// Payload valid until release of the slab ID.
    pub payload: Bytes,
}

/// C layout `hya_v3_host_table_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct HostTable {
    /// C field `abi_major`.
    pub abi_major: u32,
    /// C field `struct_size`.
    pub struct_size: u32,
    /// C field `ctx`.
    pub ctx: *mut c_void,
    /// C field `call`.
    pub call: Option<CallFn>,
    /// C field `cancel`.
    pub cancel: Option<CancelFn>,
    /// C field `alloc_batch_buf`.
    pub alloc_batch_buf: Option<AllocBatchBufFn>,
    /// C field `release_batch_buf`.
    pub release_batch_buf: Option<ReleaseBatchBufFn>,
    /// C field `conduit_open`.
    pub conduit_open: Option<ConduitOpenFn>,
    /// C field `conduit_push`.
    pub conduit_push: Option<ConduitPushFn>,
    /// C field `conduit_drain`.
    pub conduit_drain: Option<ConduitDrainFn>,
    /// C field `conduit_close`.
    pub conduit_close: Option<ConduitCloseFn>,
    /// C field `log`.
    pub log: Option<LogFn>,
    /// Add RPC stream item credits by call ID.
    pub grant: Option<GrantFn>,
    /// Release host-owned instance handles.
    pub release_handles: Option<ReleaseHandlesFn>,
    /// Release multiple host slab buffers.
    pub release_batch_bufs: Option<ReleaseHandlesFn>,
    /// Start an invocation with counted frame batches.
    pub invoke: Option<InvokeFn>,
    /// Request advisory cancellation by call ID.
    pub cancel_call: Option<CancelCallFn>,
    /// Open a batch conduit and set its class and watermarks.
    pub conduit_open_batch: Option<ConduitOpenBatchFn>,
    /// Push an array of strided headers, transferring consumed slabs.
    pub conduit_push_batch: Option<ConduitPushBatchFn>,
    /// Drain into caller storage and transfer the returned slabs.
    pub conduit_drain_batch: Option<ConduitDrainBatchFn>,
}

/// C layout `hya_v3_bundle_table_t`.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct BundleTable {
    /// C field `abi_major`.
    pub abi_major: u32,
    /// C field `struct_size`.
    pub struct_size: u32,
    /// C field `ctx`.
    pub ctx: *mut c_void,
    /// C field `bootstrap_encoding`.
    pub bootstrap_encoding: u32,
    /// C field `call`.
    pub call: Option<CallFn>,
    /// C field `cancel`.
    pub cancel: Option<CancelFn>,
    /// C field `conduit_notify`.
    pub conduit_notify: Option<ConduitNotifyFn>,
    /// Add RPC stream item credits by call ID.
    pub grant: Option<GrantFn>,
    /// Release bundle-owned instance handles.
    pub release_handles: Option<ReleaseHandlesFn>,
    /// Acknowledge quiescence and dispose of the bundle table context.
    pub finish: Option<FinishFn>,
    /// Start an invocation with counted frame batches.
    pub invoke: Option<InvokeFn>,
    /// Request advisory cancellation by call ID.
    pub cancel_call: Option<CancelCallFn>,
    /// Optional synchronous, bounded driver transforms. Check struct_size first.
    pub binary_driver: Option<BinaryDriverFn>,
    /// Optional synchronous JSON Driver transforms. Check struct_size first.
    pub json_driver: Option<JsonDriverFn>,
}

/// Request the driver's exact route and transform input bytes.
pub const BINARY_BEGIN: u32 = 1;
/// Transform the selected provider's reply.
pub const BINARY_FINISH: u32 = 2;
/// Maximum encoded routing header, excluding the payload.
pub const BINARY_MAX_ROUTE: usize = 4096;
/// Inline payload threshold for bus RPC, retained under its original ABI name.
pub const BINARY_MAX_PAYLOAD: usize = 24 * 1024;
/// Resource ceiling per hya-bus request or reply, including direct slots.
pub const BUS_MAX_PAYLOAD: usize = 16 * 1024 * 1024;

/// C function pointer `hya_v3_binary_emit_fn`. Both slices expire on return.
pub type BinaryEmitFn = unsafe extern "C" fn(user: *mut c_void, route: Bytes, payload: Bytes);

/// C function pointer `hya_v3_binary_driver_fn`. A successful step emits once
/// before returning. The host owns the session and performs the invocation.
pub type BinaryDriverFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    handle: Handle,
    phase: u32,
    schema: Bytes,
    provider: Bytes,
    payload: Bytes,
    emit: BinaryEmitFn,
    user: *mut c_void,
) -> StatusCode;

/// Select one exact route from the Driver's JSON arguments.
pub const JSON_BEGIN: u32 = 1;
/// Format a directory result as Driver stdout.
pub const JSON_FINISH: u32 = 2;
/// The object has no such key.
pub const JSON_MISSING: u32 = 0;
/// The member is a borrowed UTF-8 string.
pub const JSON_TEXT: u32 = 1;
/// The member is the boolean true.
pub const JSON_TRUE: u32 = 2;
/// The member is the boolean false.
pub const JSON_FALSE: u32 = 3;
/// Any other member, including explicit null.
pub const JSON_OTHER: u32 = 4;
/// Maximum UTF-8 output size for a JSON Driver.
pub const JSON_MAX_STDOUT: usize = 256 * 1024;

/// Read a top-level member synchronously. Text borrows expire on BEGIN return.
pub type JsonGetFn = unsafe extern "C" fn(user: *mut c_void, key: Bytes, out: *mut Bytes) -> u32;

/// Optional JSON Driver using synchronous, side-effect-free transforms.
/// Only a declined BEGIN permits fallback to ordinary Run.
pub type JsonDriverFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    handle: Handle,
    phase: u32,
    status: StatusCode,
    provider: Bytes,
    payload: Bytes,
    get: Option<JsonGetFn>,
    emit: BinaryEmitFn,
    user: *mut c_void,
) -> StatusCode;

/// C function pointer `hya_v3_frame_fn`.
pub type FrameFn = unsafe extern "C" fn(
    user: *mut c_void,
    call_id: u64,
    frame: Bytes,
    attachments: *const Attachments,
);

/// C function pointer `hya_v3_frame_batch_fn`.
pub type FrameBatchFn = unsafe extern "C" fn(
    user: *mut c_void,
    call_id: u64,
    frame: Bytes,
    attachments: *const Attachments,
    item_count: u64,
);

/// C function pointer `hya_v3_complete_fn`.
pub type CompleteFn = unsafe extern "C" fn(
    user: *mut c_void,
    call_id: u64,
    status: *const Status,
    response: Bytes,
    attachments: *const Attachments,
);

/// C function pointer `hya_v3_call_fn`.
pub type CallFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    header: *const CallHeader,
    complete: CompleteFn,
    user: *mut c_void,
    frame: Option<FrameFn>,
    out_cancel: *mut Cancel,
);

/// C function pointer `hya_v3_cancel_fn`.
pub type CancelFn = unsafe extern "C" fn(ctx: *mut c_void, cancel: Cancel);

/// C function pointer `hya_v3_invoke_fn`.
pub type InvokeFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    header: *const CallHeader,
    complete: CompleteFn,
    user: *mut c_void,
    frame: Option<FrameBatchFn>,
);

/// C function pointer `hya_v3_cancel_call_fn`.
pub type CancelCallFn = unsafe extern "C" fn(ctx: *mut c_void, call_id: u64);

/// C function pointer `hya_v3_grant_fn`.
pub type GrantFn = unsafe extern "C" fn(ctx: *mut c_void, call_id: u64, credits: u64) -> StatusCode;

/// C function pointer `hya_v3_release_handles_fn`.
pub type ReleaseHandlesFn =
    unsafe extern "C" fn(ctx: *mut c_void, handles: *const Handle, len: usize);

/// C function pointer `hya_v3_finish_fn`.
pub type FinishFn = unsafe extern "C" fn(ctx: *mut c_void) -> StatusCode;

/// C function pointer `hya_v3_alloc_batch_buf_fn`.
pub type AllocBatchBufFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    size: usize,
    out_slab_id: *mut Handle,
    out_ptr: *mut *mut u8,
) -> StatusCode;

/// C function pointer `hya_v3_release_batch_buf_fn`.
pub type ReleaseBatchBufFn = unsafe extern "C" fn(ctx: *mut c_void, slab_id: Handle);

/// C function pointer `hya_v3_conduit_open_fn`.
pub type ConduitOpenFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    token: Handle,
    desc: *const ConduitDesc,
    out_grant: *mut ConduitGrant,
) -> StatusCode;

/// C function pointer `hya_v3_conduit_push_fn`.
pub type ConduitPushFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    id: Handle,
    batch: *const ConduitBatch,
    out_result: *mut ConduitPushResult,
) -> StatusCode;

/// C function pointer `hya_v3_conduit_drain_fn`.
pub type ConduitDrainFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    id: Handle,
    max_bytes: u64,
    out_batch: *mut ConduitBatch,
) -> StatusCode;

/// C function pointer `hya_v3_conduit_close_fn`.
pub type ConduitCloseFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    id: Handle,
    out_result: *mut ConduitCloseResult,
) -> StatusCode;

/// C function pointer `hya_v3_conduit_open_batch_fn`.
pub type ConduitOpenBatchFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    token: Handle,
    config: *const ConduitConfig,
    out_id: *mut ConduitHandle,
) -> StatusCode;

/// C function pointer `hya_v3_conduit_push_batch_fn`.
pub type ConduitPushBatchFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    id: ConduitHandle,
    headers: *const c_void,
    len: usize,
    stride: usize,
    out_result: *mut ConduitPushBatchResult,
) -> StatusCode;

/// C function pointer `hya_v3_conduit_drain_batch_fn`.
pub type ConduitDrainBatchFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    id: ConduitHandle,
    session_id: u64,
    out: *mut ConduitRead,
    capacity: usize,
    out_len: *mut usize,
) -> StatusCode;

/// C function pointer `hya_v3_conduit_notify_fn`.
pub type ConduitNotifyFn = unsafe extern "C" fn(ctx: *mut c_void, id: Handle, edge: u32);

/// C function pointer `hya_v3_log_fn`.
pub type LogFn = unsafe extern "C" fn(
    ctx: *mut c_void,
    level: u32,
    target: Bytes,
    message: Bytes,
    fields_json: Bytes,
);

/// C function pointer `hya_v3_entry_fn`.
pub type EntryFn =
    unsafe extern "C" fn(host: *const HostTable, bundle: *mut BundleTable) -> StatusCode;

/// Minimum byte length of the v3.0 HostTable prefix.
pub const HOST_TABLE_V3_0_SIZE: usize =
    core::mem::offset_of!(HostTable, log) + core::mem::size_of::<Option<LogFn>>();

/// Minimum byte length of the v3.0 BundleTable prefix.
pub const BUNDLE_TABLE_V3_0_SIZE: usize = core::mem::offset_of!(BundleTable, conduit_notify)
    + core::mem::size_of::<Option<ConduitNotifyFn>>();

/// Minimum byte length of the v3.0 CallHeader prefix.
pub const CALL_HEADER_V3_0_SIZE: usize =
    core::mem::offset_of!(CallHeader, attachments) + core::mem::size_of::<Attachments>();
