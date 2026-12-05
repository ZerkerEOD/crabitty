//! Probe 4: whose runner is it. The token, the window station and the
//! session of this process.

use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows_sys::Win32::System::StationsAndDesktops::{
    GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, UOI_FLAGS, UOI_NAME,
    USEROBJECTFLAGS,
};
use windows_sys::Win32::System::Threading::GetCurrentThreadId;
use windows_sys::Win32::UI::WindowsAndMessaging::WSF_VISIBLE;

use crate::util::{fact, last_error, own_token, print_token, token_facts};

fn object_name(h: *mut core::ffi::c_void) -> String {
    let mut buf = [0u16; 256];
    let mut need = 0u32;
    // SAFETY: `h` is a window station or desktop handle; the buffer's size
    // in bytes is passed.
    if unsafe {
        GetUserObjectInformationW(
            h,
            UOI_NAME,
            buf.as_mut_ptr().cast(),
            (buf.len() * 2) as u32,
            &mut need,
        )
    } == 0
    {
        return format!("error {}", last_error());
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..n])
}

pub fn run(args: &[String]) {
    let prefix = args.first().cloned().unwrap_or_else(|| "p4".into());
    match own_token() {
        Some(t) => print_token(&prefix, &token_facts(t.raw(), false)),
        None => fact(
            &format!("{prefix}.token"),
            format!("no answer (error {})", last_error()),
        ),
    }
    let mut session = 0u32;
    // SAFETY: `session` is writable.
    if unsafe { ProcessIdToSessionId(std::process::id(), &mut session) } != 0 {
        fact(&format!("{prefix}.session_id"), session);
    }
    // SAFETY: plain calls; the handles are not closed (they are not ours to
    // close).
    let (station, desktop) = unsafe {
        (
            GetProcessWindowStation(),
            GetThreadDesktop(GetCurrentThreadId()),
        )
    };
    if station.is_null() {
        fact(
            &format!("{prefix}.window_station"),
            format!("none (error {})", last_error()),
        );
    } else {
        let mut flags = USEROBJECTFLAGS::default();
        let mut need = 0u32;
        // SAFETY: the flags structure and its size.
        let ok = unsafe {
            GetUserObjectInformationW(
                station,
                UOI_FLAGS,
                (&raw mut flags).cast(),
                size_of::<USEROBJECTFLAGS>() as u32,
                &mut need,
            )
        };
        let visible = if ok == 0 {
            format!("error {}", last_error())
        } else if flags.dwFlags & WSF_VISIBLE as u32 != 0 {
            "visible".into()
        } else {
            "not visible".into()
        };
        fact(
            &format!("{prefix}.window_station"),
            format!("{} ({visible})", object_name(station)),
        );
    }
    if desktop.is_null() {
        fact(
            &format!("{prefix}.desktop"),
            format!("none (error {})", last_error()),
        );
    } else {
        fact(&format!("{prefix}.desktop"), object_name(desktop));
    }
}
