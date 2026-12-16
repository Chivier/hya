#include "hya_bundle.h"

static hya_v3_bytes_t bytes(const char *p, size_t n) {
    return {reinterpret_cast<const uint8_t *>(p), n};
}

extern "C" {
static void call(void *, const hya_v3_call_header_t *h, hya_v3_complete_fn complete,
                 void *user, hya_v3_frame_fn, hya_v3_cancel_t *cancel) {
    if (cancel) *cancel = 0;
    hya_v3_status_t status{};
    hya_v3_bytes_t reply{};
    try {
        if (h->interface_id == HYA_V3_INTERFACE_HANDSHAKE) {
            static constexpr char description[] = R"({"bundleId":"acme/cpp","bundleVersion":"1.0.0","encodings":["ENCODING_PROTOJSON"]})";
            reply = h->method_id == HYA_V3_HANDSHAKE_DESCRIBE
                ? bytes(description, sizeof(description) - 1)
                : bytes("{}", 2);
        } else if (h->request.len != 0) {
            throw 7;
        }
    } catch (...) {
        static constexpr char message[] = "panic in bundle acme/cpp: C++ exception";
        status.code = HYA_V3_STATUS_INTERNAL;
        status.message = bytes(message, sizeof(message) - 1);
    }
    complete(user, h->call_id, &status, reply, nullptr);
}

static hya_v3_status_code_t finish(void *) {
    try {
        return HYA_V3_STATUS_OK;
    } catch (...) {
        return HYA_V3_STATUS_INTERNAL;
    }
}

hya_v3_status_code_t hya_v3_entry(const hya_v3_host_table_t *host,
                                  hya_v3_bundle_table_t *bundle) {
    try {
        if (host->abi_major != HYA_V3_ABI_MAJOR ||
            bundle->struct_size < sizeof(*bundle))
            return HYA_V3_STATUS_FAILED_PRECONDITION;
        *bundle = {};
        bundle->struct_size = sizeof(*bundle);
        bundle->abi_major = HYA_V3_ABI_MAJOR;
        bundle->bootstrap_encoding = HYA_V3_ENCODING_PROTOJSON;
        bundle->call = call;
        bundle->finish = finish;
        return HYA_V3_STATUS_OK;
    } catch (...) {
        return HYA_V3_STATUS_INTERNAL;
    }
}
}
