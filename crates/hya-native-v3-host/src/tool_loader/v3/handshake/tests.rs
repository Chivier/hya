#![allow(clippy::unwrap_used)]

use super::*;
include!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/build_v3.rs"
));

fn fixture(mode: u32) -> &'static [u8] {
    use std::collections::HashMap;
    use std::sync::OnceLock;

    static BYTES: OnceLock<Mutex<HashMap<u32, &'static [u8]>>> = OnceLock::new();
    let cache = BYTES.get_or_init(Default::default);
    if let Some(&bytes) = cache.lock().unwrap().get(&mode) {
        return bytes;
    }
    let compiled = compile_v3_fixture(tempfile::tempdir().unwrap().path(), mode);
    cache
        .lock()
        .unwrap()
        .entry(mode)
        .or_insert_with(|| Box::leak(compiled.into_boxed_slice()))
}

fn digest(payload: &[u8]) -> String {
    format!("{:x}", Sha256::digest(payload))
}

fn requirement(interface_id: u32, min_revision: u32) -> crate::bundle::NativeV3Interface {
    crate::bundle::NativeV3Interface {
        interface_id,
        min_revision,
    }
}

fn fixture_metadata(mode: u32) -> crate::bundle::NativeV3Metadata {
    crate::bundle::NativeV3Metadata {
        required_interfaces: match mode {
            3 | 13 | 14 => vec![requirement(dispatch::INTERFACE_SESSION_STORE, 1)],
            4 => vec![requirement(dispatch::INTERFACE_HANDSHAKE, 1)],
            _ => vec![],
        },
        optional_interfaces: if matches!(mode, 8 | 14) {
            vec![]
        } else {
            vec![requirement(dispatch::INTERFACE_CATALOG_READER, 2)]
        },
        ..Default::default()
    }
}

fn load_fixture(mode: u32) -> Result<LoadedV3, V3Failure> {
    load_entry(
        fixture_entry(mode),
        "acme/v3-demo",
        "1.0.0",
        false,
        HostRpc::default(),
        BOOTSTRAP_TIMEOUT,
        Some(&fixture_metadata(mode)),
    )
}

#[test]
fn handshake_negotiates_encodings_tables_and_revisions() {
    let json = load_fixture(0).unwrap();
    assert_eq!(json.encoding, wire::Encoding::Protobuf);
    assert_eq!(
        json.description.concurrency(),
        wire::handshake::Concurrency::Concurrent
    );
    assert_eq!(
        json.registrations,
        [
            (dispatch::INTERFACE_BUNDLE_API, 9_007_199_254_740_993),
            (401, 7)
        ]
    );
    assert_eq!(load_fixture(8).unwrap().encoding, wire::Encoding::Protobuf);

    let metadata = crate::bundle::NativeV3Metadata {
        encoding: Some(crate::bundle::NativeV3Encoding::Protojson),
        optional_interfaces: vec![crate::bundle::NativeV3Interface {
            interface_id: 6,
            min_revision: 2,
        }],
        ..Default::default()
    };
    let loaded = load_entry(
        fixture_entry(21),
        "acme/v3-demo",
        "1.0.0",
        false,
        HostRpc::default(),
        BOOTSTRAP_TIMEOUT,
        Some(&metadata),
    )
    .unwrap();
    assert_eq!(loaded.encoding, wire::Encoding::Protojson);

    let name = "hya.native.v3.host.SessionStore";
    let mut describe = DescribeResponse {
        encodings: vec![wire::Encoding::Protobuf as i32],
        requires: vec![wire::handshake::InterfaceRequirement {
            interface: name.into(),
            min_revision: 2,
            min_host_release: Some("0.60.0".into()),
        }],
        ..Default::default()
    };
    let offered = [(name, dispatch::INTERFACE_SESSION_STORE, 1)];
    assert!(matches!(
        negotiate(&describe, &offered),
        Err(V3Failure::RequiredInterface {
            required: 2,
            available: Some(1),
            ..
        })
    ));
    describe.requires[0].min_revision = 1;
    assert_eq!(
        negotiate(&describe, &offered).unwrap().granted[0].revision,
        1
    );

    // Append-only tables in both directions & prefix-only writes into wider output.
    load_fixture(7).unwrap();
    #[repr(C)]
    struct WiderHost {
        prefix: ffi::HostTable,
        extra: Option<ffi::CancelFn>,
    }
    let (anchor, _inbound, _) = Anchor::open("acme/v3-demo", host_log).unwrap();
    let mut host = WiderHost {
        prefix: anchor.get().table,
        extra: None,
    };
    host.prefix.struct_size = size_of::<WiderHost>() as u32;
    let entry = fixture_entry(0);
    let loaded = unsafe {
        handshake(
            entry,
            (&raw const host).cast(),
            size_of::<WiderHost>(),
            "acme/v3-demo",
            "1.0.0",
            false,
            BOOTSTRAP_TIMEOUT,
            &[],
            &mut false,
            &anchor.get().conduits,
            Some(&fixture_metadata(0)),
        )
    }
    .unwrap();
    assert_eq!(
        loaded.table.struct_size as usize,
        ffi::BUNDLE_TABLE_V3_0_SIZE
    );
    host.prefix.struct_size = (ffi::HOST_TABLE_V3_0_SIZE - 1) as u32;
    assert!(matches!(
        unsafe {
            handshake(
                entry,
                (&raw const host).cast(),
                size_of::<WiderHost>(),
                "acme/v3-demo",
                "1.0.0",
                false,
                BOOTSTRAP_TIMEOUT,
                &[],
                &mut false,
                &anchor.get().conduits,
                None,
            )
        },
        Err(V3Failure::TableSize { table: "host", .. }),
    ));
    #[repr(C)]
    struct WiderOutput {
        prefix: ffi::BundleTable,
        tail: usize,
    }
    let mut output = WiderOutput {
        prefix: ffi::BundleTable {
            abi_major: 0,
            struct_size: size_of::<WiderOutput>() as u32,
            ctx: ptr::null_mut(),
            bootstrap_encoding: 0,
            call: None,
            cancel: None,
            conduit_notify: None,
            grant: None,
            release_handles: None,
            finish: None,
            invoke: None,
            cancel_call: None,
            binary_driver: None,
            json_driver: None,
        },
        tail: 42,
    };
    let table = unsafe {
        enter(
            entry,
            &anchor.get().table,
            size_of::<ffi::HostTable>(),
            (&raw mut output).cast(),
            size_of::<WiderOutput>(),
        )
    }
    .unwrap();
    assert_eq!(table.struct_size as usize, ffi::BUNDLE_TABLE_V3_0_SIZE);
    assert!(table.call.is_some());
    assert_eq!(output.tail, 42);

    // Reuses SHA-256 mapping after failed negotiation.
    let payload = fixture(4);
    let d = Sha256::digest(payload).into();
    let handle = pinned_library(payload, d).unwrap();
    assert!(
        load(
            payload,
            &digest(payload),
            "acme/v3-demo",
            "1.0.0",
            false,
            HostRpc::default(),
            None
        )
        .is_err()
    );
    assert_eq!(handle, pinned_library(payload, d).unwrap());
}

#[test]
fn handshake_rejects_invalid_major_manifest_sha_tables_and_timeouts() {
    assert!(matches!(
        load_fixture(1),
        Err(V3Failure::Major {
            table: "bundle",
            actual: 4
        })
    ));
    assert!(matches!(
        load_fixture(2),
        Err(V3Failure::Manifest {
            method: "Describe",
            ..
        })
    ));
    let Err(V3Failure::RequiredInterface {
        interface,
        required,
        available,
        min_host_release,
    }) = load_fixture(3)
    else {
        panic!("expected missing interface")
    };
    assert_eq!(
        (
            interface.as_str(),
            required,
            available,
            min_host_release.as_str()
        ),
        ("hya.native.v3.host.SessionStore", 1, None, "0.60.0")
    );
    assert!(
        matches!(load_fixture(4), Err(V3Failure::RequiredInterface { interface, required: 1, available: None, .. }) if interface == "hya.native.v3.handshake.Handshake")
    );
    assert!(matches!(
        load(
            b"not a library",
            &"0".repeat(64),
            "acme/v3-demo",
            "1.0.0",
            false,
            HostRpc::default(),
            None
        ),
        Err(V3Failure::Sha256 { .. })
    ));
    for mode in [6, 9] {
        assert!(matches!(
            load_fixture(mode),
            Err(V3Failure::TableSize {
                table: "bundle",
                ..
            })
        ));
    }
    let timeout = Duration::from_millis(10);
    for (mode, expected) in [(10, "Describe"), (11, "Negotiate")] {
        let error = load_entry(
            fixture_entry(mode),
            "acme/v3-demo",
            "1.0.0",
            false,
            HostRpc::default(),
            timeout,
            Some(&fixture_metadata(mode)),
        )
        .unwrap_err();
        assert!(
            matches!(error, V3Failure::Timeout { method, timeout: elapsed } if method == expected && elapsed == timeout)
        );
    }
}

fn fixture_entry(mode: u32) -> ffi::EntryFn {
    entry_from_fixture(fixture_library(mode))
}

fn entry_from_fixture(handle: usize) -> ffi::EntryFn {
    let symbol = crate::tool_loader::library::symbol(handle, b"hya_v3_entry\0").unwrap();
    unsafe { std::mem::transmute::<usize, ffi::EntryFn>(symbol) }
}

fn fixture_library(mode: u32) -> usize {
    use std::collections::HashMap;
    use std::sync::OnceLock;

    static HANDLES: OnceLock<Mutex<HashMap<u32, usize>>> = OnceLock::new();
    let cache = HANDLES.get_or_init(Default::default);
    if let Some(&handle) = cache.lock().unwrap().get(&mode) {
        return handle;
    }
    let payload = fixture(mode);
    let handle = pinned_library(payload, Sha256::digest(payload).into()).unwrap();
    *cache.lock().unwrap().entry(mode).or_insert(handle.raw())
}

#[test]
fn host_log_emits_on_the_calling_thread_in_order() {
    #[derive(Clone, Default)]
    struct Buf(Arc<Mutex<Vec<u8>>>);
    impl std::io::Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let buf = Buf::default();
    let w = buf.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .with_writer(move || w.clone())
        .finish();
    let (lease, _inbound, _) = Anchor::open("test/host-log", host_log).unwrap();
    let ctx = std::ptr::from_ref(lease.get()).cast_mut().cast::<c_void>();
    let b = |s: &str| ffi::Bytes {
        ptr: s.as_ptr(),
        len: s.len(),
    };
    const N: usize = 200;
    tracing::subscriber::with_default(subscriber, || {
        for i in 0..N {
            let msg = format!("seq={i};");
            unsafe { host_log(ctx, ffi::LOG_INFO, b("t"), b(&msg), b("{}")) };
        }
    });
    let seen: Vec<usize> = String::from_utf8_lossy(&buf.0.lock().unwrap())
        .lines()
        .filter_map(|l| l.split("seq=").nth(1)?.split(';').next()?.parse().ok())
        .collect();
    assert_eq!(seen, (0..N).collect::<Vec<_>>());
}

#[path = "tests/isolated.rs"]
mod isolated;
#[path = "tests/rpc.rs"]
mod rpc;

#[path = "tests/conduit.rs"]
mod conduit;
#[path = "tests/drivers.rs"]
mod drivers;
#[path = "tests/sdk.rs"]
mod sdk;
