//! The end of the user's Windows session as a stop (design 6.5, ADR-548).
//!
//! Windows sends no console logoff or shutdown event to a process that has loaded `user32.dll`,
//! and the agent loads it through `shell32.dll`. A process with a window learns of the session's
//! end from the window messages instead, so `connect` outside the service control manager makes
//! a hidden top-level window on a thread of its own:
//!
//! - `WM_QUERYENDSESSION` is answered with consent and starts nothing, since another application
//!   may still cancel the logoff or shutdown;
//! - `WM_ENDSESSION` whose wParam is TRUE (the session really ends) resolves [`SessionEnd::ended`]
//!   and holds the message for at most [`END_WAIT`], until the [`SessionEnd`] is dropped. Windows
//!   may end the process once the message returns, so the hold gives the stop time to send its
//!   Close. A `WM_ENDSESSION` whose wParam is FALSE (the end was cancelled) changes nothing.
//!
//! A close the Restart Manager asks for (`ENDSESSION_CLOSEAPP`) is a `WM_ENDSESSION` with wParam
//! TRUE too, and stops the agent the same way.
//!
//! The window is top-level, not message-only: Windows broadcasts the session-end messages only to
//! top-level windows. It is never shown.

#![expect(
    unsafe_code,
    reason = "the window class, the window and its message loop are made through user32 calls"
)]

use std::io;
use std::sync::{Arc, Condvar, Mutex, PoisonError, mpsc};
use std::time::Duration;

use tokio::sync::oneshot;
use windows_sys::Win32::Foundation::{
    ERROR_CLASS_ALREADY_EXISTS, GetLastError, HWND, LPARAM, LRESULT, WPARAM,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, MSG, PostMessageW,
    PostQuitMessage, RegisterClassW, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_QUERYENDSESSION,
    WNDCLASSW, WS_OVERLAPPED,
};

/// The longest `WM_ENDSESSION` is held for the stop (ADR-548). Windows gives an application
/// about 5 seconds before it offers to end it, so this stays below that.
pub const END_WAIT: Duration = Duration::from_secs(4);

/// The window class's name, NUL-terminated UTF-16.
const CLASS_NAME: [u16; 26] = utf16z("NekoGurumaAgentSessionEnd");

const fn utf16z<const N: usize>(text: &str) -> [u16; N] {
    let bytes = text.as_bytes();
    assert!(
        bytes.len() + 1 == N,
        "the class name's length does not match its array"
    );
    let mut out = [0u16; N];
    let mut i = 0;
    while i < bytes.len() {
        assert!(bytes[i].is_ascii(), "the class name is ASCII");
        out[i] = bytes[i] as u16;
        i += 1;
    }
    out
}

/// What the window's thread and the owner share.
struct Shared {
    /// Taken by the first `WM_ENDSESSION` with wParam TRUE.
    ended: Mutex<Option<oneshot::Sender<()>>>,
    /// Set when the owner drops the [`SessionEnd`]: the stop is done, or nobody waits for it.
    finished: Mutex<bool>,
    done: Condvar,
}

impl Shared {
    fn wait_finished(&self) {
        let finished = self.finished.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = self
            .done
            .wait_timeout_while(finished, END_WAIT, |finished| !*finished)
            .unwrap_or_else(PoisonError::into_inner);
    }
}

thread_local! {
    /// The state of the window this thread runs. Set before the window is made.
    static SHARED: std::cell::RefCell<Option<Arc<Shared>>> = const { std::cell::RefCell::new(None) };
}

/// The hidden window and the thread that runs it. Dropping it lets a held `WM_ENDSESSION` return
/// and closes the window.
pub struct SessionEnd {
    shared: Arc<Shared>,
    /// The window, as an address: `HWND` is not `Send`.
    window: isize,
    ended: Option<oneshot::Receiver<()>>,
}

impl SessionEnd {
    /// Makes the window on a new thread and returns once it exists, or with the error that kept
    /// it from being made.
    pub fn watch() -> io::Result<SessionEnd> {
        let (sender, receiver) = oneshot::channel();
        let shared = Arc::new(Shared {
            ended: Mutex::new(Some(sender)),
            finished: Mutex::new(false),
            done: Condvar::new(),
        });
        let (made, window) = mpsc::channel();
        let thread_shared = Arc::clone(&shared);
        std::thread::Builder::new()
            .name("session-end".to_owned())
            .spawn(move || run_window(thread_shared, &made))?;
        let window = window.recv().map_err(|error| {
            io::Error::other(format!("the session-end window's thread ended: {error}"))
        })??;
        Ok(SessionEnd {
            shared,
            window,
            ended: Some(receiver),
        })
    }

    /// Resolves when the session ends (`WM_ENDSESSION` with wParam TRUE). Called once; a second
    /// call, or a window whose thread is gone, gives a future that never resolves.
    pub fn ended(&mut self) -> impl Future<Output = ()> + Send + 'static {
        let ended = self.ended.take();
        async move {
            if let Some(ended) = ended
                && ended.await.is_ok()
            {
                return;
            }
            std::future::pending().await
        }
    }

    /// The window, for the tests that send it the session-end messages.
    #[cfg(test)]
    pub(crate) fn window(&self) -> HWND {
        self.window as HWND
    }
}

impl Drop for SessionEnd {
    fn drop(&mut self) {
        *self
            .shared
            .finished
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = true;
        self.shared.done.notify_all();
        // SAFETY: posting to a window that may already be gone is harmless; the call fails then.
        unsafe { PostMessageW(self.window as HWND, WM_CLOSE, 0, 0) };
    }
}

/// The window's thread: registers the class, makes the window, reports it, and runs the loop
/// until the window is destroyed.
fn run_window(shared: Arc<Shared>, made: &mpsc::Sender<io::Result<isize>>) {
    SHARED.with(|slot| *slot.borrow_mut() = Some(shared));
    // SAFETY: a null name asks for this executable's module, which lives as long as the process.
    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class = WNDCLASSW {
        lpfnWndProc: Some(window_proc),
        hInstance: instance,
        lpszClassName: CLASS_NAME.as_ptr(),
        ..Default::default()
    };
    // SAFETY: `class` points at a static name and a procedure that lives as long as the process.
    // A second `SessionEnd` in the same process finds the class registered already.
    if unsafe { RegisterClassW(&class) } == 0 {
        // SAFETY: reads this thread's last error, set by the failed call above.
        let code = unsafe { GetLastError() };
        if code != ERROR_CLASS_ALREADY_EXISTS {
            let _ = made.send(Err(io::Error::from_raw_os_error(code.cast_signed())));
            return;
        }
    }
    // SAFETY: the class is registered above; no parent makes it a top-level window, which is
    // never shown, since `WS_VISIBLE` is not in its style.
    let window = unsafe {
        CreateWindowExW(
            0,
            CLASS_NAME.as_ptr(),
            CLASS_NAME.as_ptr(),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null(),
        )
    };
    if window.is_null() {
        let _ = made.send(Err(io::Error::last_os_error()));
        return;
    }
    if made.send(Ok(window as isize)).is_err() {
        return;
    }
    let mut message = MSG::default();
    // SAFETY: `message` is a valid buffer for the loop's lifetime; 0 ends the loop (WM_QUIT) and
    // -1 an error, after which the thread ends and the window with it.
    while unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) } > 0 {
        // SAFETY: `message` was filled by GetMessageW.
        unsafe { DispatchMessageW(&message) };
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0
                && let Some(shared) = SHARED.with(|slot| slot.borrow().clone())
            {
                let sender = shared
                    .ended
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .take();
                if let Some(sender) = sender {
                    let _ = sender.send(());
                }
                shared.wait_finished();
            }
            0
        }
        WM_DESTROY => {
            // SAFETY: ends this thread's message loop.
            unsafe { PostQuitMessage(0) };
            0
        }
        // SAFETY: the default handling for every other message, with the arguments as received.
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}
