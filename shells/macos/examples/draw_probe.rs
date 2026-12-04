//! Can a window draw here? The smallest program that answers it.
//!
//! It opens one AppKit window, lets wgpu (Metal backend) put a Metal layer
//! on the window's view, clears one frame to a known colour, presents it,
//! and then asks the system what the window shows: its own picture of the
//! window (`CGWindowListCreateImage` of this window), whose middle pixel is
//! compared with the colour drawn. With `PROBE_SHOTS=<folder>` it also saves
//! `screencapture` pictures of the window and of the whole screen there.
//!
//! It prints `probe <key> <value>` lines and exits 0 when the frame was
//! presented and the picture shows the colour, 3 when the frame was
//! presented but the picture does not show it (or could not be taken), 2
//! when no frame could be presented, and 1 when no window or device could
//! be made. It never touches anything but its own window.

#[cfg(target_os = "macos")]
fn main() -> std::process::ExitCode {
    mac::main()
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::process::ExitCode {
    eprintln!("draw_probe: macOS only");
    std::process::ExitCode::FAILURE
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod mac {
    use std::ffi::c_void;
    use std::process::ExitCode;
    use std::ptr::NonNull;
    use std::time::{Duration, Instant};

    use objc2::rc::{Allocated, Retained};
    use objc2::runtime::AnyObject;
    use objc2::{MainThreadMarker, class, msg_send};
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

    /// The colour drawn: three different values, so a picture in any
    /// channel order can still be recognised.
    const DRAWN: [u8; 3] = [0xE0, 0x20, 0x90];

    fn say(key: &str, value: impl std::fmt::Display) {
        println!("probe {key} {value}");
    }

    // CoreGraphics and CoreFoundation calls for the window's picture. Their
    // prototypes are those of Apple's CoreGraphics and CoreFoundation
    // headers (CGWindow.h, CGImage.h, CGDataProvider.h, CFData.h, CFBase.h).
    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGWindowListCreateImage(
            bounds: NSRect,
            list_option: u32,
            window_id: u32,
            image_option: u32,
        ) -> *mut c_void;
        fn CGImageGetWidth(image: *mut c_void) -> usize;
        fn CGImageGetHeight(image: *mut c_void) -> usize;
        fn CGImageGetBytesPerRow(image: *mut c_void) -> usize;
        fn CGImageGetBitsPerPixel(image: *mut c_void) -> usize;
        fn CGImageGetBitmapInfo(image: *mut c_void) -> u32;
        fn CGImageGetDataProvider(image: *mut c_void) -> *mut c_void;
        fn CGDataProviderCopyData(provider: *mut c_void) -> *mut c_void;
        fn CGPreflightScreenCaptureAccess() -> bool;
    }
    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        fn CFDataGetBytePtr(data: *mut c_void) -> *const u8;
        fn CFDataGetLength(data: *mut c_void) -> isize;
        fn CFRelease(object: *mut c_void);
    }
    // Linking AppKit makes its classes known to the runtime.
    #[link(name = "AppKit", kind = "framework")]
    unsafe extern "C" {}

    /// `NSEventMaskAny`.
    const EVENT_MASK_ANY: u64 = u64::MAX;
    /// `kCGWindowListOptionIncludingWindow`.
    const LIST_INCLUDING_WINDOW: u32 = 1 << 3;
    /// `kCGWindowImageBoundsIgnoreFraming | kCGWindowImageBestResolution`.
    const IMAGE_OPTIONS: u32 = (1 << 0) | (1 << 3);
    /// `NSWindowOcclusionStateVisible`.
    const OCCLUSION_VISIBLE: usize = 1 << 1;

    /// Runs the application's event queue for `time`.
    fn pump(app: &AnyObject, time: Duration) {
        let mode = NSString::from_str("kCFRunLoopDefaultMode");
        let end = Instant::now() + time;
        while Instant::now() < end {
            // SAFETY: `NSDate dateWithTimeIntervalSinceNow:` takes a
            // double and returns an autoreleased date; `nextEventMatchingMask:
            // untilDate:inMode:dequeue:` takes the mask, that date, a mode
            // string and a BOOL and returns an event or nil; `sendEvent:` takes
            // that event. All on the main thread, where `app` lives.
            unsafe {
                let until: Retained<AnyObject> =
                    msg_send![class!(NSDate), dateWithTimeIntervalSinceNow: 0.05f64];
                let event: Option<Retained<AnyObject>> = msg_send![
                    app,
                    nextEventMatchingMask: EVENT_MASK_ANY,
                    untilDate: &*until,
                    inMode: &*mode,
                    dequeue: true
                ];
                if let Some(e) = event {
                    let _: () = msg_send![app, sendEvent: &*e];
                }
                let _: () = msg_send![app, updateWindows];
            }
        }
    }

    pub(super) fn main() -> ExitCode {
        let Some(_mtm) = MainThreadMarker::new() else {
            say("error", "not on the main thread");
            return ExitCode::from(1);
        };
        // SAFETY: plain AppKit messages on the main thread (checked above),
        // each with the argument types its declaration in NSApplication.h,
        // NSWindow.h and NSView.h gives: `sharedApplication` returns the
        // application; `setActivationPolicy:` takes NSInteger (0 = regular);
        // `initWithContentRect:styleMask:backing:defer:` takes NSRect,
        // NSUInteger, NSUInteger (2 = buffered) and BOOL and returns the window
        // (retained, ownership passed by the `init` family); the getters return
        // what their names say.
        let (app, window, view) = unsafe {
            let app: Retained<AnyObject> = msg_send![class!(NSApplication), sharedApplication];
            let _: bool = msg_send![&*app, setActivationPolicy: 0isize];
            let _: () = msg_send![&*app, finishLaunching];
            let rect = NSRect::new(NSPoint::new(200.0, 200.0), NSSize::new(640.0, 400.0));
            // Titled, closable, miniaturizable, resizable.
            let style: usize = 1 | 2 | 4 | 8;
            let alloc: Allocated<AnyObject> = msg_send![class!(NSWindow), alloc];
            let window: Retained<AnyObject> = msg_send![
                alloc,
                initWithContentRect: rect,
                styleMask: style,
                backing: 2usize,
                defer: false
            ];
            let _: () = msg_send![&*window, setReleasedWhenClosed: false];
            let title = NSString::from_str("draw probe");
            let _: () = msg_send![&*window, setTitle: &*title];
            let view: Retained<AnyObject> = msg_send![&*window, contentView];
            let _: () = msg_send![&*view, setWantsLayer: true];
            let _: () = msg_send![&*window, makeKeyAndOrderFront: Option::<&AnyObject>::None];
            let _: () = msg_send![&*app, activateIgnoringOtherApps: true];
            (app, window, view)
        };
        pump(&app, Duration::from_millis(500));

        // SAFETY: getters on the main thread; NSScreen's `screens` is an
        // NSArray, `count` an NSUInteger, `backingScaleFactor` a CGFloat,
        // `windowNumber` an NSInteger, `occlusionState` an NSUInteger.
        let (screens, scale, number, bounds) = unsafe {
            let screens: Retained<AnyObject> = msg_send![class!(NSScreen), screens];
            let n: usize = msg_send![&*screens, count];
            let scale: f64 = msg_send![&*window, backingScaleFactor];
            let number: isize = msg_send![&*window, windowNumber];
            let bounds: NSRect = msg_send![&*view, bounds];
            (n, scale, number, bounds)
        };
        say("screens", screens);
        say("backing_scale", scale);
        say("window_number", number);
        say(
            "view_points",
            format!("{}x{}", bounds.size.width, bounds.size.height),
        );
        say("occlusion_visible_before", occlusion_visible(&window));

        // The device and the surface on the view (wgpu puts a CAMetalLayer
        // on it, raw-window-metal keeps its scale with the window's).
        let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
            backends: wgpu::Backends::METAL,
            ..wgpu::InstanceDescriptor::new_without_display_handle()
        });
        let Some(view_ptr) = NonNull::new(Retained::as_ptr(&view).cast_mut().cast::<c_void>())
        else {
            say("error", "no view");
            return ExitCode::from(1);
        };
        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
            raw_display_handle: Some(raw_window_handle::RawDisplayHandle::AppKit(
                raw_window_handle::AppKitDisplayHandle::new(),
            )),
            raw_window_handle: raw_window_handle::RawWindowHandle::AppKit(
                raw_window_handle::AppKitWindowHandle::new(view_ptr),
            ),
        };
        // SAFETY: the view is retained by this frame (`view`) and by its
        // window for longer than the surface, which is dropped at the end of
        // this function before them.
        let surface = match unsafe { instance.create_surface_unsafe(target) } {
            Ok(s) => s,
            Err(e) => {
                say("error", format!("surface: {e}"));
                return ExitCode::from(1);
            }
        };
        let adapter = match pollster_block(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: false,
            compatible_surface: Some(&surface),
            apply_limit_buckets: false,
        })) {
            Ok(a) => a,
            Err(e) => {
                say("error", format!("adapter: {e}"));
                return ExitCode::from(1);
            }
        };
        let info = adapter.get_info();
        say("adapter", format!("{} ({:?})", info.name, info.backend));
        let (device, queue) =
            match pollster_block(adapter.request_device(&wgpu::DeviceDescriptor::default())) {
                Ok(d) => d,
                Err(e) => {
                    say("error", format!("device: {e}"));
                    return ExitCode::from(1);
                }
            };
        let caps = surface.get_capabilities(&adapter);
        say("formats", format!("{:?}", caps.formats));
        let Some(format) = caps
            .formats
            .iter()
            .copied()
            .find(|f| {
                matches!(
                    f,
                    wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm
                )
            })
            .or_else(|| caps.formats.first().copied())
        else {
            say("error", "the surface offers no format");
            return ExitCode::from(1);
        };
        let width = ((bounds.size.width * scale).round() as u32).max(1);
        let height = ((bounds.size.height * scale).round() as u32).max(1);
        say("drawable_pixels", format!("{width}x{height}"));
        surface.configure(
            &device,
            &wgpu::SurfaceConfiguration {
                usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
                format,
                color_space: Default::default(),
                width,
                height,
                present_mode: wgpu::PresentMode::Fifo,
                desired_maximum_frame_latency: 1,
                alpha_mode: caps
                    .alpha_modes
                    .first()
                    .copied()
                    .unwrap_or(wgpu::CompositeAlphaMode::Auto),
                view_formats: Vec::new(),
            },
        );

        // Three frames, so a first frame lost to a late layer is not the
        // answer; each one's acquisition is reported.
        let mut presented = 0;
        for i in 0..3 {
            let texture = match surface.get_current_texture() {
                wgpu::CurrentSurfaceTexture::Success(t) => {
                    say(&format!("frame{i}"), "success");
                    t
                }
                wgpu::CurrentSurfaceTexture::Suboptimal(t) => {
                    say(&format!("frame{i}"), "suboptimal");
                    t
                }
                other => {
                    let why = match other {
                        wgpu::CurrentSurfaceTexture::Timeout => "timeout",
                        wgpu::CurrentSurfaceTexture::Occluded => "occluded",
                        wgpu::CurrentSurfaceTexture::Outdated => "outdated",
                        wgpu::CurrentSurfaceTexture::Lost => "lost",
                        _ => "validation",
                    };
                    say(&format!("frame{i}"), why);
                    pump(&app, Duration::from_millis(200));
                    continue;
                }
            };
            let tv = texture
                .texture
                .create_view(&wgpu::TextureViewDescriptor::default());
            let mut encoder = device.create_command_encoder(&Default::default());
            {
                let c = |v: u8| f64::from(v) / 255.0;
                let _pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("probe"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &tv,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu::Operations {
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: c(DRAWN[0]),
                                g: c(DRAWN[1]),
                                b: c(DRAWN[2]),
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    ..Default::default()
                });
            }
            queue.submit([encoder.finish()]);
            queue.present(texture);
            presented += 1;
            pump(&app, Duration::from_millis(200));
        }
        say("frames_presented", presented);
        pump(&app, Duration::from_millis(800));
        say("occlusion_visible_after", occlusion_visible(&window));

        // SAFETY: takes no argument and returns a C bool (CGWindow.h).
        say("screen_capture_allowed", unsafe {
            CGPreflightScreenCaptureAccess()
        });
        let seen = window_pixel(number);
        match &seen {
            Some(p) => say("window_pixel", p),
            None => say("window_pixel", "none"),
        }
        if let Some(folder) = std::env::var_os("PROBE_SHOTS") {
            shots(std::path::Path::new(&folder), number);
        }
        drop(surface);
        // SAFETY: `close` on the main thread; the window is not released
        // when closed (set above), `window` still holds it.
        unsafe {
            let _: () = msg_send![&*window, close];
        }
        if presented == 0 {
            say("verdict", "no frame presented");
            return ExitCode::from(2);
        }
        match seen {
            Some(p) if p.matches => {
                say("verdict", "drawn and seen");
                ExitCode::SUCCESS
            }
            _ => {
                say("verdict", "presented, not seen in the window's picture");
                ExitCode::from(3)
            }
        }
    }

    fn occlusion_visible(window: &AnyObject) -> bool {
        // SAFETY: `occlusionState` returns NSWindowOcclusionState
        // (NSUInteger), on the main thread.
        let state: usize = unsafe { msg_send![window, occlusionState] };
        state & OCCLUSION_VISIBLE != 0
    }

    struct Pixel {
        bytes: [u8; 4],
        size: (usize, usize),
        bits: usize,
        info: u32,
        matches: bool,
    }

    impl std::fmt::Display for Pixel {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(
                f,
                "{:02x}{:02x}{:02x}{:02x} of {}x{} ({} bits, info {:#x}) matches={}",
                self.bytes[0],
                self.bytes[1],
                self.bytes[2],
                self.bytes[3],
                self.size.0,
                self.size.1,
                self.bits,
                self.info,
                self.matches
            )
        }
    }

    /// The middle pixel of the system's picture of window `number`.
    fn window_pixel(number: isize) -> Option<Pixel> {
        let id = u32::try_from(number).ok()?;
        // `CGRectNull` asks for the window's own bounds.
        let null = NSRect::new(
            NSPoint::new(f64::INFINITY, f64::INFINITY),
            NSSize::new(0.0, 0.0),
        );
        // SAFETY: the prototypes above; the image, when not null, is owned
        // (Create rule) and released below; the data provider is borrowed
        // from it (Get rule); the copied data is owned and released; the byte
        // pointer is read only within `len` bytes while the data lives.
        unsafe {
            let image = CGWindowListCreateImage(null, LIST_INCLUDING_WINDOW, id, IMAGE_OPTIONS);
            if image.is_null() {
                return None;
            }
            let (w, h) = (CGImageGetWidth(image), CGImageGetHeight(image));
            let row = CGImageGetBytesPerRow(image);
            let bits = CGImageGetBitsPerPixel(image);
            let info = CGImageGetBitmapInfo(image);
            let data = CGDataProviderCopyData(CGImageGetDataProvider(image));
            let mut out = None;
            if !data.is_null() {
                let ptr = CFDataGetBytePtr(data);
                let len = usize::try_from(CFDataGetLength(data)).unwrap_or(0);
                let at = (h / 2) * row + (w / 2) * 4;
                if bits == 32 && !ptr.is_null() && at + 4 <= len {
                    let px = std::slice::from_raw_parts(ptr.add(at), 4);
                    let bytes = [px[0], px[1], px[2], px[3]];
                    out = Some(Pixel {
                        bytes,
                        size: (w, h),
                        bits,
                        info,
                        matches: looks_drawn(bytes),
                    });
                }
                CFRelease(data);
            }
            CFRelease(image);
            out
        }
    }

    /// Whether the four bytes hold the drawn colour in some channel order,
    /// within a margin for the display's colour conversion.
    fn looks_drawn(bytes: [u8; 4]) -> bool {
        let near = |a: u8, b: u8| a.abs_diff(b) <= 40;
        DRAWN
            .iter()
            .all(|&want| bytes.iter().any(|&have| near(have, want)))
            && bytes.iter().any(|&b| near(b, DRAWN[0]))
            && bytes.iter().any(|&b| near(b, DRAWN[1]))
    }

    fn shots(folder: &std::path::Path, number: isize) {
        let _ = std::fs::create_dir_all(folder);
        let window = folder.join("probe-window.png");
        let screen = folder.join("probe-screen.png");
        let w = std::process::Command::new("screencapture")
            .arg("-x")
            .arg(format!("-l{number}"))
            .arg(&window)
            .status();
        say("screencapture_window", format!("{w:?}"));
        let s = std::process::Command::new("screencapture")
            .arg("-x")
            .arg(&screen)
            .status();
        say("screencapture_screen", format!("{s:?}"));
    }

    /// Runs a wgpu future to completion on this thread (wgpu's native
    /// futures are ready at once or after the device is polled).
    fn pollster_block<F: std::future::Future>(future: F) -> F::Output {
        struct Unpark(std::thread::Thread);
        impl std::task::Wake for Unpark {
            fn wake(self: std::sync::Arc<Self>) {
                self.0.unpark();
            }
        }
        let waker = std::task::Waker::from(std::sync::Arc::new(Unpark(std::thread::current())));
        let mut cx = std::task::Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            if let std::task::Poll::Ready(v) = future.as_mut().poll(&mut cx) {
                return v;
            }
            std::thread::park_timeout(Duration::from_millis(10));
        }
    }
}
