//! Browser-specific platform adapters for GPUI WASM builds (`cfg(target_family = "wasm")`),
//! with pure geometry/auth helpers compiled and unit-tested on all targets.

#![cfg_attr(not(target_family = "wasm"), allow(dead_code))]

use gpui_kit::{App, Bounds, ClipboardItem, Entity, Focusable as _, Pixels, Window};

/// Result of probing same-origin `GET /api/v1/auth/me`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WebAuthStatus {
    Authenticated,
    Unauthenticated,
    ServerError(u16),
}

/// Structured error returned by `POST /api/v1/auth/login`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WebLoginError {
    InvalidCredentials,
    RateLimited,
    Server(u16, String),
    Network(String),
}

/// File selected via browser `<input type="file">`.
#[cfg(target_family = "wasm")]
#[derive(Debug, Clone)]
pub struct BrowserPickedFile {
    pub name: String,
    #[allow(dead_code)]
    pub content_type: String,
    pub bytes: Vec<u8>,
}

/// Map an HTTP status code from `GET /api/v1/auth/me` to [`WebAuthStatus`].
pub fn parse_auth_me_status(status: u16) -> WebAuthStatus {
    match status {
        200..=299 => WebAuthStatus::Authenticated,
        401 | 403 => WebAuthStatus::Unauthenticated,
        other => WebAuthStatus::ServerError(other),
    }
}

/// Build the JSON request body for `POST /api/v1/auth/login`.
pub fn build_login_request_body(password: &str) -> String {
    serde_json::json!({ "password": password }).to_string()
}

/// Compute clamped CSS `(left, top)` viewport coordinates (in CSS pixels) for positioning
/// `gpui_platform_web`'s hidden IME `<textarea>` at the active editing caret.
pub fn compute_ime_textarea_css_position(
    canvas_left: f64,
    canvas_top: f64,
    canvas_width: f64,
    canvas_height: f64,
    caret_x: f64,
    caret_y: f64,
    line_height: f64,
) -> (f64, f64) {
    let max_x = (canvas_left + canvas_width - 2.0).max(canvas_left);
    let max_y = (canvas_top + canvas_height - 2.0).max(canvas_top);
    let raw_x = if caret_x.is_finite() {
        canvas_left + caret_x
    } else {
        canvas_left
    };
    let raw_y = if caret_y.is_finite() {
        canvas_top + caret_y
    } else {
        canvas_top
    };
    let lh = if line_height.is_finite() && line_height > 0.0 {
        line_height.min(48.0)
    } else {
        18.0
    };
    let left = raw_x.clamp(canvas_left, max_x);
    let top = raw_y.clamp(canvas_top, (max_y - lh).max(canvas_top));
    (left.round(), top.round())
}

/// Whether browser Clipboard API is usable in the current context.
pub fn web_clipboard_is_secure_context(is_secure_context: bool, has_clipboard: bool) -> bool {
    is_secure_context && has_clipboard
}

/// Check whether clipboard access is available without panicking.
/// Always `true` on native desktop; checks `window.isSecureContext && navigator.clipboard` on WASM.
pub fn is_clipboard_available() -> bool {
    #[cfg(target_family = "wasm")]
    {
        wasm_impl::is_clipboard_available()
    }
    #[cfg(not(target_family = "wasm"))]
    {
        true
    }
}

/// Write plain text to the system clipboard safely.
///
/// On WASM under non-HTTPS origins (`navigator.clipboard` undefined), returns `false` without
/// calling `gpui_platform_web::write_to_clipboard` (which would otherwise throw on `undefined`).
pub fn safe_write_clipboard(text: impl Into<String>, cx: &mut App) -> bool {
    if !is_clipboard_available() {
        return false;
    }
    cx.write_to_clipboard(ClipboardItem::new_string(text.into()));
    true
}

/// Synchronize the hidden browser IME `<textarea>` position to the given window-space caret bounds.
///
/// Fixes `gpui_platform_web 0.3.0`'s static `(0, 0)` `<textarea>` placement so desktop CJK IME
/// candidate popups anchor next to the active input/cell rather than the top-left corner.
/// No-op on native desktop targets.
pub fn sync_ime_from_bounds(bounds: Option<Bounds<Pixels>>) {
    #[cfg(target_family = "wasm")]
    {
        if let Some(b) = bounds {
            let x = f32::from(b.origin.x) as f64;
            let y = f32::from(b.origin.y) as f64;
            let h = f32::from(b.size.height) as f64;
            wasm_impl::sync_ime_textarea_position(x, y, h);
        }
    }
    #[cfg(not(target_family = "wasm"))]
    {
        let _ = bounds;
    }
}

/// Synchronize the browser IME `<textarea>` position to a focused `InputState`'s caret bounds
/// (falling back to text/input bounds). Returns `true` if `input` was focused.
/// No-op on native desktop targets.
pub fn sync_ime_from_input_state(
    input: &Entity<gpui_kit::component::input::InputState>,
    window: &Window,
    cx: &App,
) -> bool {
    let state = input.read(cx);
    let focused = state.focus_handle(cx).is_focused(window);
    #[cfg(target_family = "wasm")]
    if focused {
        let bounds = state
            .cursor_layout()
            .map(|(b, _)| b)
            .or_else(|| state.text_bounds())
            .or_else(|| {
                let ib = state.input_bounds();
                (f32::from(ib.size.width) > 0.0 || f32::from(ib.size.height) > 0.0).then_some(ib)
            });
        sync_ime_from_bounds(bounds);
    }
    focused
}

/// Load a non-sensitive UI preference (`theme`, `locale`) from `window.localStorage` on WASM.
#[cfg(target_family = "wasm")]
pub fn load_web_pref(key: &str) -> Option<String> {
    wasm_impl::load_web_pref(key)
}

/// Save a non-sensitive UI preference (`theme`, `locale`) to `window.localStorage` on WASM.
#[cfg(target_family = "wasm")]
pub fn save_web_pref(key: &str, value: &str) {
    wasm_impl::save_web_pref(key, value);
}

/// Detect the browser's preferred UI language (`navigator.language`).
#[cfg(target_family = "wasm")]
pub fn detect_browser_locale() -> Option<String> {
    wasm_impl::detect_browser_locale()
}

/// Probe same-origin `GET /api/v1/auth/me` with `credentials: "include"`.
#[cfg(target_family = "wasm")]
pub async fn check_auth_me() -> Result<WebAuthStatus, String> {
    wasm_impl::check_auth_me().await
}

/// Submit password login to same-origin `POST /api/v1/auth/login` with `credentials: "include"`.
#[cfg(target_family = "wasm")]
pub async fn post_auth_login(password: &str) -> Result<(), WebLoginError> {
    wasm_impl::post_auth_login(password).await
}

/// Submit logout to same-origin `POST /api/v1/auth/logout` with `credentials: "include"`.
#[cfg(target_family = "wasm")]
pub async fn post_auth_logout() -> Result<(), String> {
    wasm_impl::post_auth_logout().await
}

/// Trigger a browser file download via `Blob` + `<a download>`.
#[cfg(target_family = "wasm")]
pub fn trigger_browser_download(
    filename: &str,
    mime_type: &str,
    bytes: &[u8],
) -> Result<(), String> {
    wasm_impl::trigger_browser_download(filename, mime_type, bytes)
}

/// Open the browser file picker (`<input type="file">`) and read selected file bytes asynchronously.
#[cfg(target_family = "wasm")]
pub fn pick_browser_file(
    accept: &str,
    multiple: bool,
) -> futures::channel::oneshot::Receiver<Result<Vec<BrowserPickedFile>, String>> {
    wasm_impl::pick_browser_file(accept, multiple)
}

#[cfg(target_family = "wasm")]
mod wasm_impl {
    use std::cell::Cell;

    use futures::channel::oneshot;
    use wasm_bindgen::JsCast;
    use wasm_bindgen::closure::Closure;
    use wasm_bindgen::prelude::*;
    use wasm_bindgen_futures::JsFuture;

    use super::{
        BrowserPickedFile, WebAuthStatus, WebLoginError, build_login_request_body,
        compute_ime_textarea_css_position, parse_auth_me_status, web_clipboard_is_secure_context,
    };

    thread_local! {
        static LAST_IME_POS: Cell<(i32, i32)> = const { Cell::new((-1, -1)) };
    }

    pub fn is_clipboard_available() -> bool {
        let Some(window) = web_sys::window() else {
            return false;
        };
        let secure = window.is_secure_context();
        let navigator = window.navigator();
        let has_clipboard = js_sys::Reflect::get(navigator.as_ref(), &JsValue::from_str("clipboard"))
            .is_ok_and(|val| !val.is_undefined() && !val.is_null());
        web_clipboard_is_secure_context(secure, has_clipboard)
    }

    pub fn sync_ime_textarea_position(caret_x: f64, caret_y: f64, line_height: f64) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let Some(document) = window.document() else {
            return;
        };
        let (canvas_left, canvas_top, canvas_w, canvas_h) = document
            .query_selector("canvas")
            .ok()
            .flatten()
            .map(|el| {
                let rect = el.get_bounding_client_rect();
                (rect.left(), rect.top(), rect.width(), rect.height())
            })
            .unwrap_or_else(|| {
                let w = window
                    .inner_width()
                    .ok()
                    .and_then(|v| v.as_f64())
                    .unwrap_or(1280.0);
                let h = window
                    .inner_height()
                    .ok()
                    .and_then(|v| v.as_f64())
                    .unwrap_or(800.0);
                (0.0, 0.0, w, h)
            });

        let (left, top) = compute_ime_textarea_css_position(
            canvas_left,
            canvas_top,
            canvas_w,
            canvas_h,
            caret_x,
            caret_y,
            line_height,
        );
        let key = (left as i32, top as i32);
        let unchanged = LAST_IME_POS.with(|cell| cell.get() == key);
        if unchanged {
            return;
        }

        // Locate gpui_platform_web's hidden ImeMirror `<textarea>` (position: fixed, opacity: 0).
        let Ok(nodes) = document.query_selector_all("body > textarea") else {
            return;
        };
        for idx in 0..nodes.length() {
            let Some(node) = nodes.item(idx) else {
                continue;
            };
            let Ok(textarea) = node.dyn_into::<web_sys::HtmlTextAreaElement>() else {
                continue;
            };
            let style = textarea.style();
            let pos = style.get_property_value("position").unwrap_or_default();
            let opacity = style.get_property_value("opacity").unwrap_or_default();
            if pos == "fixed" && opacity == "0" {
                let _ = style.set_property("left", &format!("{left}px"));
                let _ = style.set_property("top", &format!("{top}px"));
                let clamped_h = line_height.clamp(16.0, 40.0).round();
                let _ = style.set_property("height", &format!("{clamped_h}px"));
                LAST_IME_POS.with(|cell| cell.set(key));
                break;
            }
        }
    }

    pub fn load_web_pref(key: &str) -> Option<String> {
        let storage = web_sys::window()?.local_storage().ok()??;
        storage.get_item(&format!("teabloom.{key}")).ok()?
    }

    pub fn save_web_pref(key: &str, value: &str) {
        if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
            let _ = storage.set_item(&format!("teabloom.{key}"), value);
        }
    }

    pub fn detect_browser_locale() -> Option<String> {
        web_sys::window()?.navigator().language()
    }

    async fn fetch_json(
        method: &str,
        url: &str,
        body: Option<String>,
    ) -> Result<(u16, String), String> {
        let window = web_sys::window().ok_or_else(|| "browser window unavailable".to_string())?;
        let opts = web_sys::RequestInit::new();
        opts.set_method(method);
        opts.set_credentials(web_sys::RequestCredentials::Include);

        let headers = web_sys::Headers::new().map_err(|e| format!("{e:?}"))?;
        headers
            .set("Accept", "application/json")
            .map_err(|e| format!("{e:?}"))?;
        // Include a non-simple custom header so cookie-authenticated state-changing
        // requests (e.g. POST /api/v1/auth/logout) satisfy teabloom-server's CSRF check.
        headers
            .set("X-Requested-With", "Teabloom-Web")
            .map_err(|e| format!("{e:?}"))?;
        if let Some(json_body) = body {
            headers
                .set("Content-Type", "application/json")
                .map_err(|e| format!("{e:?}"))?;
            opts.set_body(&JsValue::from_str(&json_body));
        }
        opts.set_headers(headers.as_ref());

        let request =
            web_sys::Request::new_with_str_and_init(url, &opts).map_err(|e| format!("{e:?}"))?;
        let resp_val = JsFuture::from(window.fetch_with_request(&request))
            .await
            .map_err(|e| format!("network error: {e:?}"))?;
        let resp: web_sys::Response = resp_val
            .dyn_into()
            .map_err(|_| "invalid fetch Response".to_string())?;
        let status = resp.status();
        let text = match resp.text() {
            Ok(promise) => JsFuture::from(promise)
                .await
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_default(),
            Err(_) => String::new(),
        };
        Ok((status, text))
    }

    pub async fn check_auth_me() -> Result<WebAuthStatus, String> {
        let (status, _) = fetch_json("GET", "/api/v1/auth/me", None).await?;
        Ok(parse_auth_me_status(status))
    }

    pub async fn post_auth_login(password: &str) -> Result<(), WebLoginError> {
        let body = build_login_request_body(password);
        let (status, text) = fetch_json("POST", "/api/v1/auth/login", Some(body))
            .await
            .map_err(WebLoginError::Network)?;
        match status {
            200..=299 => Ok(()),
            401 | 403 => Err(WebLoginError::InvalidCredentials),
            429 => Err(WebLoginError::RateLimited),
            other => Err(WebLoginError::Server(other, text)),
        }
    }

    pub async fn post_auth_logout() -> Result<(), String> {
        let (status, text) = fetch_json("POST", "/api/v1/auth/logout", None).await?;
        if (200..=299).contains(&status) || status == 401 {
            Ok(())
        } else {
            Err(format!("HTTP {status}: {text}"))
        }
    }

    pub fn trigger_browser_download(
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
    ) -> Result<(), String> {
        let window = web_sys::window().ok_or_else(|| "browser window unavailable".to_string())?;
        let document = window
            .document()
            .ok_or_else(|| "document unavailable".to_string())?;
        let array = js_sys::Uint8Array::from(bytes);
        let parts = js_sys::Array::new();
        parts.push(&array.buffer());

        let bag = web_sys::BlobPropertyBag::new();
        bag.set_type(mime_type);
        let blob = web_sys::Blob::new_with_u8_array_sequence_and_options(&parts, &bag)
            .map_err(|e| format!("failed to create Blob: {e:?}"))?;
        let object_url = web_sys::Url::create_object_url_with_blob(&blob)
            .map_err(|e| format!("failed to create object URL: {e:?}"))?;

        let anchor: web_sys::HtmlAnchorElement = document
            .create_element("a")
            .map_err(|e| format!("failed to create anchor: {e:?}"))?
            .dyn_into()
            .map_err(|_| "created element is not an anchor".to_string())?;
        anchor.set_href(&object_url);
        anchor.set_download(filename);
        let _ = anchor.style().set_property("display", "none");

        if let Some(body) = document.body() {
            let _ = body.append_child(&anchor);
            anchor.click();
            let _ = body.remove_child(&anchor);
        } else {
            anchor.click();
        }
        // Delay revoking the Blob URL so Safari/Firefox can start fetching it asynchronously.
        let url_for_timer = object_url.clone();
        let revoke_cb = Closure::once(move || {
            let _ = web_sys::Url::revoke_object_url(&url_for_timer);
        });
        if window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                revoke_cb.as_ref().unchecked_ref(),
                1_000,
            )
            .is_ok()
        {
            revoke_cb.forget();
        } else {
            let _ = web_sys::Url::revoke_object_url(&object_url);
        }
        Ok(())
    }

    pub fn pick_browser_file(
        accept: &str,
        multiple: bool,
    ) -> oneshot::Receiver<Result<Vec<BrowserPickedFile>, String>> {
        let (tx, rx) = oneshot::channel();
        let Some(window) = web_sys::window() else {
            let _ = tx.send(Err("browser window unavailable".to_string()));
            return rx;
        };
        let Some(document) = window.document() else {
            let _ = tx.send(Err("document unavailable".to_string()));
            return rx;
        };
        let Ok(el) = document.create_element("input") else {
            let _ = tx.send(Err("failed to create file input".to_string()));
            return rx;
        };
        let Ok(input) = el.dyn_into::<web_sys::HtmlInputElement>() else {
            let _ = tx.send(Err("element is not HtmlInputElement".to_string()));
            return rx;
        };
        input.set_type("file");
        if !accept.is_empty() {
            input.set_accept(accept);
        }
        input.set_multiple(multiple);
        let _ = input.style().set_property("display", "none");

        if let Some(body) = document.body() {
            let _ = body.append_child(&input);
        }

        let tx_cell = std::rc::Rc::new(std::cell::RefCell::new(Some(tx)));
        let tx_change = tx_cell.clone();
        let input_change = input.clone();
        let on_change = Closure::once(move |_event: web_sys::Event| {
            let files_list = input_change.files();
            input_change.remove();
            let Some(sender) = tx_change.borrow_mut().take() else {
                return;
            };
            let Some(files) = files_list else {
                let _ = sender.send(Ok(Vec::new()));
                return;
            };
            let mut collected = Vec::new();
            for idx in 0..files.length() {
                if let Some(file) = files.get(idx) {
                    collected.push(file);
                }
            }
            wasm_bindgen_futures::spawn_local(async move {
                let mut results = Vec::with_capacity(collected.len());
                for file in collected {
                    let name = file.name();
                    let content_type = file.type_();
                    let buf_val = match JsFuture::from(file.array_buffer()).await {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = sender.send(Err(format!("failed to read {name}: {e:?}")));
                            return;
                        }
                    };
                    let u8_arr = js_sys::Uint8Array::new(&buf_val);
                    let mut bytes = vec![0u8; u8_arr.length() as usize];
                    u8_arr.copy_to(&mut bytes);
                    results.push(BrowserPickedFile {
                        name,
                        content_type,
                        bytes,
                    });
                }
                let _ = sender.send(Ok(results));
            });
        });

        let tx_cancel = tx_cell;
        let input_cancel = input.clone();
        let on_cancel = Closure::once(move |_event: web_sys::Event| {
            input_cancel.remove();
            if let Some(sender) = tx_cancel.borrow_mut().take() {
                let _ = sender.send(Ok(Vec::new()));
            }
        });

        let _ = input.add_event_listener_with_callback("change", on_change.as_ref().unchecked_ref());
        let _ = input.add_event_listener_with_callback("cancel", on_cancel.as_ref().unchecked_ref());
        on_change.forget();
        on_cancel.forget();

        input.click();
        rx
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ime_position_clamps_within_canvas_and_offsets_from_canvas_origin() {
        assert_eq!(
            compute_ime_textarea_css_position(10.0, 20.0, 1200.0, 800.0, 150.4, 240.6, 20.0),
            (160.0, 261.0)
        );
        // Out-of-bounds negative / overflowing values clamp inside the canvas
        assert_eq!(
            compute_ime_textarea_css_position(0.0, 0.0, 1000.0, 600.0, -50.0, 999.0, 24.0),
            (0.0, 574.0)
        );
        // Non-finite inputs fall back safely to canvas origin
        assert_eq!(
            compute_ime_textarea_css_position(5.0, 8.0, 800.0, 600.0, f64::NAN, f64::INFINITY, 0.0),
            (5.0, 8.0)
        );
    }

    #[test]
    fn auth_me_status_maps_http_codes_cleanly() {
        assert_eq!(parse_auth_me_status(200), WebAuthStatus::Authenticated);
        assert_eq!(parse_auth_me_status(204), WebAuthStatus::Authenticated);
        assert_eq!(parse_auth_me_status(401), WebAuthStatus::Unauthenticated);
        assert_eq!(parse_auth_me_status(403), WebAuthStatus::Unauthenticated);
        assert_eq!(parse_auth_me_status(500), WebAuthStatus::ServerError(500));
    }

    #[test]
    fn login_request_body_serializes_password_json() {
        let body = build_login_request_body("s3cr\"et");
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("valid json");
        assert_eq!(parsed["password"], "s3cr\"et");
    }

    #[test]
    fn clipboard_requires_secure_context_and_api_presence() {
        assert!(web_clipboard_is_secure_context(true, true));
        assert!(!web_clipboard_is_secure_context(false, true));
        assert!(!web_clipboard_is_secure_context(true, false));
        assert!(!web_clipboard_is_secure_context(false, false));
    }
}
