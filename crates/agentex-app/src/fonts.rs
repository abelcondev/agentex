//! Geist and Geist Mono, bundled with the app (SIL Open Font License 1.1,
//! see `assets/fonts/OFL.txt`) and registered with GPUI's text system at
//! startup. If they cannot be registered the app falls back to the system's
//! UI and monospace fonts rather than failing on its first line of text.

use std::borrow::Cow;
use std::sync::atomic::{AtomicBool, Ordering};

use gpui_kit::App;

use crate::style::{FONT_MONO, FONT_SANS};

static FILES: &[&[u8]] = &[
    include_bytes!("../assets/fonts/Geist-Regular.ttf"),
    include_bytes!("../assets/fonts/Geist-Italic.ttf"),
    include_bytes!("../assets/fonts/Geist-Medium.ttf"),
    include_bytes!("../assets/fonts/Geist-SemiBold.ttf"),
    include_bytes!("../assets/fonts/Geist-Bold.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Regular.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Italic.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Medium.ttf"),
    include_bytes!("../assets/fonts/GeistMono-Bold.ttf"),
];

static LOADED: AtomicBool = AtomicBool::new(false);

/// Registers the bundled fonts. Run once, before the first window opens.
pub fn register(cx: &App) {
    let text = cx.text_system();
    let fonts = FILES.iter().map(|b| Cow::Borrowed(*b)).collect();
    if let Err(e) = text.add_fonts(fonts) {
        eprintln!("agentex: bundled fonts not loaded, using system fonts: {e:#}");
        return;
    }
    let names = text.all_font_names();
    let has = |family: &str| names.iter().any(|n| n == family);
    if has(FONT_SANS) && has(FONT_MONO) {
        LOADED.store(true, Ordering::Relaxed);
    } else {
        eprintln!("agentex: bundled fonts not found after loading, using system fonts");
    }
}

/// The interface family: Geist, or the system UI font.
pub fn sans() -> &'static str {
    if LOADED.load(Ordering::Relaxed) {
        FONT_SANS
    } else {
        ".SystemUIFont"
    }
}

/// The code family: Geist Mono, or Menlo.
pub fn mono() -> &'static str {
    if LOADED.load(Ordering::Relaxed) {
        FONT_MONO
    } else {
        "Menlo"
    }
}
