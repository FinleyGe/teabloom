//! Sets the macOS Dock icon at runtime so launching the raw binary (`./target/release/teabloom`)
//! shows the Teabloom icon instead of the generic macOS `exec` icon.

#[cfg(target_os = "macos")]
const APP_ICON_PNG: &[u8] = include_bytes!("../../../assets/icon.png");

/// Apply the embedded Teabloom icon to the running macOS `NSApplication`.
/// Must be called on the main thread after GPUI initializes the application loop.
pub fn install_app_icon() {
    #[cfg(target_os = "macos")]
    {
        use objc2::{AnyThread as _, MainThreadMarker};
        use objc2_app_kit::{NSApplication, NSImage};
        use objc2_foundation::NSData;

        let Some(mtm) = MainThreadMarker::new() else {
            return;
        };
        let data = unsafe {
            NSData::dataWithBytes_length(APP_ICON_PNG.as_ptr().cast(), APP_ICON_PNG.len())
        };
        if let Some(image) = NSImage::initWithData(NSImage::alloc(), &data) {
            let app = NSApplication::sharedApplication(mtm);
            unsafe {
                app.setApplicationIconImage(Some(&image));
            }
        }
    }
}
