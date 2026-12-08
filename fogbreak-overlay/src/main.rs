//! Fogbreak Light — WebGL/WASM host overlay.

#![forbid(unsafe_code)]
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

#[cfg(target_arch = "wasm32")]
mod host_bridge;
#[cfg(target_arch = "wasm32")]
mod mount;
mod theme;

#[cfg(target_arch = "wasm32")]
pub use mount::mount_canvas;

#[cfg(not(target_arch = "wasm32"))]
fn main() {
    eprintln!("fogbreak-light must be compiled and served for wasm32-unknown-unknown (via Trunk)");
}

#[cfg(target_arch = "wasm32")]
fn main() {
    wasm_bindgen_futures::spawn_local(async {
        if let Err(err) = web::start().await {
            web::show_error(&err);
            host_bridge::emit_failed(&err);
        }
    });
}

#[cfg(target_arch = "wasm32")]
mod web {
    use fogbreak_craft_mount::MountOptions;

    use crate::{host_bridge, mount, theme};

    pub async fn start() -> Result<(), String> {
        let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
            return Ok(());
        };
        let Some(canvas) = host_bridge::find_canvas(&doc) else {
            // Multi-mount mode: host will invoke `mount_canvas(canvas, opts)` explicitly.
            return Ok(());
        };
        let dark = theme::initial_dark_mode();
        let opts = MountOptions {
            engine_id: host_bridge::ENGINE_ID.to_string(),
            dark,
            ..MountOptions::default()
        };
        mount::mount_with_options(canvas, opts)
            .await
            .map(|_| ())
            .map_err(|e| format!("mount failed: {e:?}"))
    }

    pub(crate) fn query_param(key: &str) -> Option<String> {
        let win = web_sys::window()?;
        let search = win.location().search().ok()?;
        let params = web_sys::UrlSearchParams::new_with_str(&search).ok()?;
        params.get(key)
    }

    pub(crate) fn hide_loading() {
        if let Some(doc) = web_sys::window().and_then(|w| w.document())
            && let Some(el) = doc.get_element_by_id("fogbreak_loading")
        {
            let _ = el.set_attribute("hidden", "true");
        }
    }

    pub fn show_error(msg: &str) {
        hide_loading();
        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
            if let Some(txt) = doc.get_element_by_id("fogbreak_error_message") {
                txt.set_text_content(Some(msg));
            }
            if let Some(box_el) = doc.get_element_by_id("fogbreak_error") {
                let _ = box_el.remove_attribute("hidden");
            }
        }
    }
}
