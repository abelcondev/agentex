//! Keeps the app's timers on time during a conversation. Hidden or minimized,
//! macOS naps the app and groups its timers: the 50 ms beat was measured at up
//! to 144 ms, so the echo canceller seemed to learn slower and the user was
//! not heard over a reply.

#[cfg(target_os = "macos")]
mod mac {
    use objc2::{rc::Retained, runtime::ProtocolObject};
    use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};

    /// Until it is dropped, the app isn't napped.
    pub(crate) struct Awake(Retained<ProtocolObject<dyn NSObjectProtocol>>);

    impl Awake {
        pub(crate) fn new() -> Self {
            // GPUI's `prevent_app_nap` leaves out `LatencyCritical`, without
            // which timers are still grouped, some 95 ms apart. The Mac may
            // sleep as usual.
            let options = NSActivityOptions::UserInitiatedAllowingIdleSystemSleep
                | NSActivityOptions::LatencyCritical;
            let reason = NSString::from_str("Voice conversation");
            Self(NSProcessInfo::processInfo().beginActivityWithOptions_reason(options, &reason))
        }
    }

    impl Drop for Awake {
        fn drop(&mut self) {
            // SAFETY: the token is the one `beginActivity` gave, ended once.
            unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
        }
    }
}
#[cfg(target_os = "macos")]
pub(crate) use mac::Awake;

#[cfg(not(target_os = "macos"))]
pub(crate) struct Awake;

#[cfg(not(target_os = "macos"))]
impl Awake {
    pub(crate) fn new() -> Self {
        Self
    }
}
