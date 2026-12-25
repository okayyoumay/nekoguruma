/// Backing store for [`module_timestamp_us`]/[`reset_module_clock`]: the
/// `Instant` each is measured relative to. `RwLock` rather than `Mutex`
/// because `module_timestamp_us()` (many concurrent readers, on every
/// synthetic timestamp/event) vastly outnumbers `reset_module_clock()`
/// (one writer, only on `PDU_IOCTL_RESET`); both paths are synchronous, so
/// no `.await` is ever held across the lock.
static CLOCK_START: std::sync::OnceLock<std::sync::RwLock<std::time::Instant>> =
    std::sync::OnceLock::new();

/// Microseconds elapsed since this service process started, or since the
/// last [`reset_module_clock`] call, whichever is more recent (ISO 22900-2
/// §9.1.6.1: unit is microseconds, time base resets at boot and within
/// `PDU_IOCTL_RESET`). Monotonic (`Instant`), not wall-clock, so the time
/// base can never step backward. Wraps at 2^32 µs (~71.6 min); §9.1.6.1
/// states that the D-PDU API offers no way to detect a timestamp wrap and
/// leaves handling it to the application -- this is a spec-accepted
/// client-side responsibility, not a bug. Shared by every
/// synthetic timestamp source in this service (status/error events here,
/// `GetTimestamp` in rpc_module.rs, and the synthetic status/error timestamp
/// helper formerly duplicated in rpc_primitive.rs) so they can't
/// independently re-diverge (ADR-120). `PDU_IOCTL_RESET`
/// (`rpc_misc.rs::ioctl_reset`) rebases this clock to (approximately) zero
/// by calling [`reset_module_clock`].
pub(in crate::service) fn module_timestamp_us() -> u32 {
    let start = CLOCK_START.get_or_init(|| std::sync::RwLock::new(std::time::Instant::now()));
    let elapsed_us = start
        .read()
        .expect("module clock RwLock poisoned")
        .elapsed()
        .as_micros();
    // The 32-bit clock wraps on purpose (see above); the mask keeps the low 32 bits.
    u32::try_from(elapsed_us & u128::from(u32::MAX)).expect("a value masked to 32 bits fits u32")
}

/// Eagerly captures [`module_timestamp_us`]'s epoch so it is genuinely
/// service-start-relative, not first-use-relative. Must be called once,
/// early in `J2534Service::new` -- without this, `module_timestamp_us()`'s
/// own lazy `CLOCK_START.get_or_init` would otherwise capture the epoch at
/// whatever moment the first synthetic timestamp/event/`GetTimestamp` call
/// happens to land (e.g. a client's first `GetTimestamp` call, possibly
/// long after the service actually started, especially before any
/// `ModuleConnect`), silently narrowing "microseconds since service start"
/// to "microseconds since this was first read" (Codex review, PR #129).
/// Idempotent: a second call is a no-op, since `get_or_init` only runs its
/// closure once.
pub(in crate::service) fn init_module_clock() {
    CLOCK_START.get_or_init(|| std::sync::RwLock::new(std::time::Instant::now()));
}

/// Rebases [`module_timestamp_us`] to (approximately) zero by overwriting
/// the stored start `Instant` with a fresh one. Called from
/// `rpc_misc.rs::ioctl_reset` to satisfy ISO 22900-2 §9.1.6.1's requirement
/// that the time base resets "within the `PDU_IOCTL_RESET` function," the
/// half of that requirement `module_timestamp_us()`'s original
/// process-start-only capture did not implement (ADR-120 amendment).
pub(in crate::service) fn reset_module_clock() {
    let lock = CLOCK_START.get_or_init(|| std::sync::RwLock::new(std::time::Instant::now()));
    *lock.write().expect("module clock RwLock poisoned") = std::time::Instant::now();
}
