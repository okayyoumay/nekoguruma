use std::ffi::CStr;
use std::os::raw::c_char;

use j2534_0404_sys::bindings::J2534Api0404;

fn usage(bin: &str) {
    eprintln!("Usage: {bin} <path-to-j2534-dll>");
    eprintln!("Example: {bin} C:\\Vendor\\J2534.dll");
}

/// The text of `buf` up to its first NUL; the whole buffer when it has none.
fn c_buf_to_string(buf: &[c_char]) -> String {
    // J2534 version APIs are expected to write NUL-terminated ASCII strings.
    let bytes: Vec<u8> = buf
        .iter()
        .map(|&c| u8::from_ne_bytes(c.to_ne_bytes()))
        .collect();
    match CStr::from_bytes_until_nul(&bytes) {
        Ok(text) => text.to_string_lossy().into_owned(),
        Err(_) => String::from_utf8_lossy(&bytes).into_owned(),
    }
}

#[expect(
    unsafe_code,
    reason = "loads a vendor J2534 library and calls its PassThru entry points; this example exists to show those calls (ADR-502)"
)]
fn main() {
    let mut args = std::env::args();
    let bin = args.next().unwrap_or_else(|| "read_version".to_string());
    let dll_path = match args.next() {
        Some(path) => path,
        None => {
            usage(&bin);
            std::process::exit(2);
        }
    };

    // SAFETY: `dll_path` is the library the user named on the command line, which this example
    // takes to be a J2534 v04.04 library with a 4-byte `unsigned long`, the width the generated
    // bindings declare each symbol with; loading it runs its initialisation code. `api` owns the
    // library and outlives every call below.
    let api = match unsafe { J2534Api0404::new(&dll_path) } {
        Ok(api) => api,
        Err(err) => {
            eprintln!("failed to load DLL {dll_path}: {err}");
            std::process::exit(1);
        }
    };

    let mut device_id = 0_u32;
    // SAFETY: the name is null, which `PassThruOpen` accepts as the default device, and
    // `device_id` is a live local valid for the one `u32` write it makes.
    let open_status =
        unsafe { api.PassThruOpen(core::ptr::null_mut(), &mut device_id as *mut u32) };
    if open_status != 0 {
        eprintln!("PassThruOpen failed with status: {open_status:#010x}");
        std::process::exit(1);
    }

    let mut firmware = [0; 80];
    let mut dll = [0; 80];
    let mut api_version = [0; 80];
    // SAFETY: `firmware`, `dll` and `api_version` are live 80-byte arrays, the buffer size J2534-1
    // 7.2.12 gives the version strings, so the library writes inside each; `device_id` is the ID
    // `PassThruOpen` returned above.
    let version_status = unsafe {
        api.PassThruReadVersion(
            device_id,
            firmware.as_mut_ptr(),
            dll.as_mut_ptr(),
            api_version.as_mut_ptr(),
        )
    };

    if version_status != 0 {
        eprintln!("PassThruReadVersion failed with status: {version_status:#010x}");
        // SAFETY: `PassThruClose` takes only the device ID `PassThruOpen` returned above.
        let _ = unsafe { api.PassThruClose(device_id) };
        std::process::exit(1);
    }

    println!("device_id: {device_id}");
    println!("firmware: {}", c_buf_to_string(&firmware));
    println!("dll: {}", c_buf_to_string(&dll));
    println!("api: {}", c_buf_to_string(&api_version));

    // SAFETY: `PassThruClose` takes only the device ID `PassThruOpen` returned above, still open.
    let close_status = unsafe { api.PassThruClose(device_id) };
    if close_status != 0 {
        eprintln!("PassThruClose failed with status: {close_status:#010x}");
        std::process::exit(1);
    }
}
