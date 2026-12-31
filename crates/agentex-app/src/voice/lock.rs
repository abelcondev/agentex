//! Tells when the user leaves the Mac: its screen is locked, or another user's
//! session takes its place.

use futures::channel::mpsc::{UnboundedReceiver, unbounded};

#[cfg(target_os = "macos")]
mod mac {
    use futures::channel::mpsc::UnboundedSender;
    use objc2::{DefinedClass, define_class, msg_send, rc::Retained, sel};
    use objc2_app_kit::{NSWorkspace, NSWorkspaceSessionDidResignActiveNotification};
    use objc2_foundation::{
        NSDistributedNotificationCenter, NSNotification, NSNotificationSuspensionBehavior,
        NSObject, NSString,
    };

    /// Not in Apple's headers, but what the login window has long posted.
    const LOCKED: &str = "com.apple.screenIsLocked";

    define_class!(
        // SAFETY: NSObject has no subclassing requirements, and there is no
        // `Drop` here.
        #[unsafe(super(NSObject))]
        #[ivars = UnboundedSender<()>]
        struct Observer;

        impl Observer {
            #[unsafe(method(left:))]
            fn left(&self, _: &NSNotification) {
                let _ = self.ivars().unbounded_send(());
            }
        }
    );

    /// Listens until it is dropped.
    pub(crate) struct Watch(Retained<Observer>);

    impl Watch {
        pub(super) fn new(tx: UnboundedSender<()>) -> Self {
            use objc2::AnyThread;
            let observer = Observer::alloc().set_ivars(tx);
            // SAFETY: NSObject's `init`, with the variables set.
            let observer: Retained<Observer> = unsafe { msg_send![super(observer), init] };
            // SAFETY: `left:` takes the notification, and `drop` removes the
            // observer. Immediately, because by default macOS keeps these
            // for later while the app isn't active, and it often isn't.
            unsafe {
                NSDistributedNotificationCenter::defaultCenter()
                    .addObserver_selector_name_object_suspensionBehavior(
                        &observer,
                        sel!(left:),
                        Some(&NSString::from_str(LOCKED)),
                        None,
                        NSNotificationSuspensionBehavior::DeliverImmediately,
                    );
                NSWorkspace::sharedWorkspace()
                    .notificationCenter()
                    .addObserver_selector_name_object(
                        &observer,
                        sel!(left:),
                        Some(NSWorkspaceSessionDidResignActiveNotification),
                        None,
                    );
            }
            Self(observer)
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            // SAFETY: the observer that `new` added.
            unsafe {
                NSDistributedNotificationCenter::defaultCenter().removeObserver(&self.0);
                NSWorkspace::sharedWorkspace()
                    .notificationCenter()
                    .removeObserver(&self.0);
            }
        }
    }
}
#[cfg(target_os = "macos")]
pub(crate) use mac::Watch;

#[cfg(not(target_os = "macos"))]
pub(crate) struct Watch;

#[cfg(not(target_os = "macos"))]
impl Watch {
    fn new(_: futures::channel::mpsc::UnboundedSender<()>) -> Self {
        Self
    }
}

/// An event each time the user leaves, while the watch is kept. Unlocking
/// gives none.
pub(crate) fn watch() -> (Watch, UnboundedReceiver<()>) {
    let (tx, rx) = unbounded();
    (Watch::new(tx), rx)
}
