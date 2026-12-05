/// The raw value of a D-PDU API enum newtype as the `i32` a proto enum field holds.
///
/// The bindings' enum newtypes wrap `c_int` on msvc and `u32` elsewhere (ADR-108), so a plain
/// `as` is the one conversion that compiles for both: a no-op on msvc, and elsewhere a
/// reinterpretation of the same 32 bits, which is what the proto field carries.
macro_rules! raw_i32 {
    ($value:expr) => {{
        #[allow(
            clippy::unnecessary_cast,
            clippy::cast_possible_wrap,
            reason = "the newtype wraps c_int on msvc and u32 elsewhere; the field keeps its 32 bits"
        )]
        let raw = $value as i32;
        raw
    }};
}

pub mod config;
pub mod error;
pub mod preload;
pub mod service;
#[cfg(all(test, debug_assertions))]
mod test_support;
