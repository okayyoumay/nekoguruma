# iso22900-service Architecture

## Overview

`iso22900-service` exposes the ISO 22900-2 D-PDU API as a gRPC service by wrapping the `iso22900` safe Rust layer, which in turn loads a vendor-supplied D-PDU DLL via FFI (`iso22900-sys`). It implements all 25 RPC methods defined in `vci-service-interface/src/proto/service.proto`.

---

## Module Structure

```
iso22900-service/src/
├── main.rs              Entry point: calls vci_service_launcher::start_service::<Iso22900Service>()
├── lib.rs               Re-exports Iso22900Service and StartupConfig
├── config.rs            Startup argument parser (iso22900:<lib>?mode=<device|user>&port=<u16>)
├── error.rs             Error mapping: DPduApiError / ResolveError → gRPC Status
├── preload.rs           Design 7.2 pre-load checks and the mode's verdict on a failure
└── service/
    ├── rpc.rs           Iso22900Service struct + VciService trait impl (all 25 RPC methods)
    ├── rpc_module.rs    Module RPCs: GetModuleIds, ModuleConnect, ModuleDisconnect
    ├── rpc_link.rs      CLL RPCs: CreateCLL, DestroyCLL, ConnectCLL, DisconnectCLL,
    │                              LockResource, UnlockResource, GetComParam, SetComParam
    ├── rpc_primitive.rs COP RPCs: StartComPrimitive, CancelComPrimitive,
    │                              GetStatus, GetEventItem
    ├── rpc_misc.rs      Misc RPCs: IoCtl, GetObjectId, GetUniqueRespIdTable,
    │                              SetUniqueRespIdTable, GetVersion, GetTimestamp,
    │                              GetResourceIds, GetResourceStatus, GetConflictingResources
    ├── events.rs        SubscribeEvent streaming + callback dispatch
    ├── handles.rs       Handle type conversions (proto ↔ iso22900 handle types)
    ├── convert.rs       Deep proto ↔ Rust type conversions (ComParam, EventItem, etc.)
    └── ioctl.rs         IOCTL command name resolution and data conversion
```

---

## Service State

`Iso22900Service` is a `Clone`able struct (cheap clone via `Arc`) held inside the Tonic gRPC runtime:

```
Iso22900Service {
    startup_config: StartupConfig,          // library name, requested port
    api: Arc<Mutex<Option<DPduApi>>>,       // the live D-PDU API handle (None = not initialized)
    event_notifications: mpsc::UnboundedSender<iso22900::EventNotification>,
    subscriptions: Arc<Mutex<SubscriptionMap>>,  // (mod_handle, cll_handle) → stream sender
    cop_tags: Arc<Mutex<CopTagMap>>,        // (mod_handle, cll_handle, cop_handle) → client-supplied cop_tag (ADR-204)
    shutdown: watch::Receiver<bool>,        // signalled when stop is requested
}
```

The `DPduApi` handle is wrapped in `Option` because initialization can fail; callers receive `PDU_ERR_PDUAPI_NOT_CONSTRUCTED` when it is `None`.

---

## RPC Dispatch Flow

Each RPC handler follows this pattern:

```mermaid
flowchart TD
    Lock["1. Lock api mutex"]
    Init{"api initialized?"}
    NotInit["Return NOT_INITIALIZED error"]
    Convert["2. Convert proto request types<br/>to iso22900 Rust types<br/>(handles.rs, convert.rs)"]
    Call["3. Call iso22900 safe API"]
    Result{"Result"}
    Ok["Ok(value) → proto response"]
    Err["Err(DPduApiError) → gRPC Status<br/>(error.rs)"]
    Return["5. Return response"]

    Lock --> Init
    Init -- no --> NotInit --> Return
    Init -- yes --> Convert
    Convert --> Call
    Call --> Result
    Result -- "4." --> Ok --> Return
    Result -- "4." --> Err --> Return
```

The `api` mutex is held only for the duration of the synchronous DPduApi call. It is released before any async work.

---

## Event Subscription Architecture

```mermaid
flowchart TD
    Cb["DPduApi callback (C ABI)"]
    Queue["EventNotification queued<br/>mpsc::UnboundedSender&lt;EventNotification&gt;"]
    Chan["event_notifications channel"]
    Task["run_event_subscription_task (Tokio task)"]
    Route["route by (mod_handle, cll_handle)"]
    Map["SubscriptionMap[key] → mpsc::UnboundedSender"]
    Stream["gRPC server-streaming response to client"]

    Cb --> Queue --> Chan --> Task --> Route --> Map --> Stream
```

### SubscribeEvent Lifecycle

1. Client calls `SubscribeEvent(cll_handle)`.
2. Service registers an event callback on the native DLL via `iso22900::DPduApi::register_event_callback`.
3. An `mpsc::UnboundedSender` is inserted into `SubscriptionMap` keyed by `(module_handle, cll_handle)`.
4. The background `run_event_subscription_task` Tokio task routes incoming `EventNotification`s from the shared channel to the correct sender.
5. The stream stays open until:
   - The client cancels (gRPC deadline or explicit cancel).
   - The CLL is destroyed: `terminate_subscription` removes the sender; the stream receives `Status::Cancelled`.
   - The module is disconnected: `terminate_subscriptions_for_module` removes all senders for that module.

---

## Handle Lifecycle

Handles in the proto API map directly to `iso22900` Rust handle types:

| Proto message | iso22900 type | Notes |
|---------------|--------------|-------|
| `SystemHandle` | — | Used only for system-level GetEventItem / SubscribeEvent |
| `ModuleHandle { module_handle }` | `ModuleHandle(UNUM32)` | Opaque numeric ID from `PDUGetModuleIds` |
| `ComLogicalLinkHandle { module_handle, cll_handle }` | `ComLogicalLinkHandle(UNUM32)` | Compound: both IDs required |
| `ComPrimitiveHandle { module_handle, cll_handle, cop_handle }` | `ComPrimitiveHandle(UNUM32)` | Three-level compound |

Handle conversion is in `service/handles.rs`. Invalid or missing handles return `PDU_ERR_INVALID_HANDLE`.

`CreateComLogicalLink` answers `pending_forwarding` `PENDING_FORWARDING_NOT_ALL` for every link (ADR-355): the D-PDU library handles a response pending itself (`CP_RC78Handling`) and need not deliver it, so the service cannot promise that a client sees every pending.

---

## ComParam Conversion

ComParam values travel as `ParamItem` proto messages with a `oneof param_data` that covers all D-PDU data types:

```
ParamItem
├── com_param_id: uint32
├── com_param_class: PDUParamClass
└── param_data (oneof):
    ├── unum32         → iso22900::ComParamValue::Unum32
    ├── snum32         → iso22900::ComParamValue::Snum32
    ├── bytefield      → iso22900::ComParamValue::ByteField
    ├── longfield      → iso22900::ComParamValue::LongField
    └── structfield    → iso22900::ComParamValue::StructField
        ├── session_timing
        ├── access_timing
        ├── tls_version_and_cipher
        └── vendor_specific
```

Conversion is in `service/convert.rs`.

---

## Error Mapping

| iso22900 Error | gRPC Status |
|----------------|------------|
| `DPduApiError::PduStatus(PDU_ERR_INVALID_HANDLE)` | `INVALID_ARGUMENT` |
| `DPduApiError::PduStatus(PDU_ERR_CLL_NOT_CONNECTED)` | `FAILED_PRECONDITION` |
| `DPduApiError::PduStatus(PDU_ERR_RESOURCE_BUSY)` | `RESOURCE_EXHAUSTED` |
| `DPduApiError::PduStatus(PDU_ERR_INVALID_PARAMETERS)` | `INVALID_ARGUMENT` |
| `DPduApiError::PduStatus(PDU_ERR_SHARING_VIOLATION)` | `ALREADY_EXISTS` |
| `DPduApiError::InvalidArgument` (a vehicle ID request destination address whose length does not match its IP version, or whose version is not 4 or 6; ISO 22900-2:2022, clause 10.1.4.3.7) | `INVALID_ARGUMENT` |
| `DPduApiError::UnsupportedSize` (a length or count too large for the API's 32-bit count field, refused before any call; the message carries the cause, ADR-510) | `INVALID_ARGUMENT` |
| Other `PduStatus` | `INTERNAL` |
| `ResolveError::NotFound` (no root description file entry for the name) | `NOT_FOUND` |
| Other `ResolveError` (no or unreadable root description file, invalid entry) | `INTERNAL` |
| Failed design 7.2 pre-load check in device mode | `FAILED_PRECONDITION` |

A refused `StartComPrimitive` names its refusal reason in its `ErrorDetail` (ADR-350): the
worker's own `INVALID_ARGUMENT` checks (the operation type, an oversized tag) carry one with
`PDU_ERR_INVALID_PARAMETERS` and `INVALID_PARAMETERS`, a library's `PDU_ERR_INVALID_PARAMETERS`
is `INVALID_PARAMETERS` and its `PDU_ERR_TX_QUEUE_FULL` is `QUEUE_FULL`
(`vci_service_interface::start_refusal`). A `StartComPrimitive` expected response whose mask and
pattern differ in length is not refused: the worker cuts both to the shorter length before the call
(the J2534 worker compares the first `min(mask, pattern)` bytes, ADR-100), since the D-PDU API has
one byte count for both (ISO 22900-2:2022, clause 10.1.4.19); the library's own refusal of unequal
lengths stays as a last guard. A vehicle ID request IOCTL whose destination address does not match
its IP version (4 bytes for version 4, 16 for version 6, clause 10.1.4.3.7), or whose version is
neither, is refused `INVALID_ARGUMENT` before the library is called, as a plain status without an
`ErrorDetail` (ADR-105 item 4). An error event item passes on the library's additional
error code, `PDU_ERROR_DATA.ExtraErrorInfoId` (ISO 22900-2:2022 D.4.2), as
`ErrorData.extra_error_info` in the event item's `error_data`, with the code's name in
`ErrorData.extra_error_info_name` (ADR-351). The names come from the `ERROR_CODE` elements of the
MDF the root file entry names (Annex F, F.4), read once at startup, after the design 7.2 checks
and while the checked files are held (`ngr_library_resolver::iso22900::mdf`). An entry without an
MDF, an MDF that cannot be read (logged at warn level; the worker starts), and a code the MDF
does not name leave the name absent.

Mapping logic is in `error.rs` and `preload.rs`. `map_construct_error` and `map_resolve_error`
log the full underlying error (which may contain a local filesystem path or
raw OS error text, e.g. from a failed library load) via `tracing::error!` and
return a sanitized, generic message in the `Status` — see ADR-089.

---

## Startup and Shutdown

Startup is handled by `vci-service-launcher::start_service::<Iso22900Service>()`:

1. Parse startup argument: `iso22900:<library-name>?mode=<device|user>&port=<u16>` (`config.rs`).
2. Check `config.toml` (`vci_service_config::config_file()`) with the design
   7.2 writability rules before reading any setting from it (the launcher,
   ADR-270 Decision item 5, ADR-285). In device mode a file that fails the
   check is not read and the service does not start (step 3 is skipped); in
   user mode the findings are logged as a warning and the file is used.
   Initialize logging from the file when it may be read, otherwise with the
   defaults.
3. Call `Iso22900Service::new(config, config_file)`, where `config_file` is
   the launcher's verdict from step 2 (`vci_service_launcher::ConfigFile`):
   - Resolve `<library-name>` through `ngr_library_resolver::iso22900::resolve()`
     (design 7.1, ADR-277): the D-PDU API root description file entry with that
     short name gives the library path. The root description file is the one
     the registry names on Windows and the fixed build-time path on Linux; a
     debug build takes it from `NGR_PDU_API_ROOT_FILE` when that is set
     (ADR-228, ADR-282), which is how the tests point the service at the mock.
     No `config.toml` key names the library (ADR-281 Decision item 1).
   - Run the design 7.2 pre-load checks (`preload.rs`, through
     `ngr_library_resolver::check_library` with the system owners as the
     trusted set) on the library and the files that named it. The service
     reads its `vendor_struct_types` settings only when the verdict allows it
     (`ConfigFile::settings_apply`): when `config.toml` was missing at startup,
     a file created later passed no check and is not used. In device mode a
     failure refuses the library with `FAILED_PRECONDITION`; in user mode the
     findings are logged as a warning and the library is loaded. What the check
     opened stays open until the library is mapped (ADR-278).
   - Load the D-PDU DLL from the resolved path.
   - Call `PDUConstruct` to initialize the API.
   - Spawn the event notification routing task.
4. Start gRPC server (bind ephemeral or specified port).
5. Start JSON-RPC stdio control loop.

Shutdown is initiated via JSON-RPC `stop` method or stdin close:
1. `shutdown` watch channel is signalled.
2. Active `SubscribeEvent` streams receive `Status::Cancelled`.
3. gRPC server shuts down gracefully.
4. `PDUDestruct` is called to release the DLL handle.

---

## Related Documents

- `iso22900-service/docs/grpc-instance-spec.md` — JSON-RPC stdio contract
- `iso22900-service/docs/subscribe-event-shutdown.md` — SubscribeEvent termination details
- `vci-service-interface/src/proto/service.proto` — gRPC API definition
- `docs/rpc-api-guide.md` — complete RPC method reference
