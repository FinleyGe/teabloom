use std::path::PathBuf;

#[cfg(not(target_family = "wasm"))]
use gpui_kit::assets::IconName;
#[cfg(not(target_family = "wasm"))]
use gpui_kit::component::{
    ActiveTheme as _, Icon, Sizable as _,
    button::{Button, ButtonVariants as _},
    h_flex, v_flex,
};
#[cfg(not(target_family = "wasm"))]
use gpui_kit::{
    InteractiveElement as _, IntoElement, ObjectFit, ParentElement as _, PathPromptOptions,
    Styled as _, StyledImage as _, div, img, px,
};
use gpui_kit::{AnyElement, Context, Window};
use teabloom_core::{AttachmentItem, CellValue, RowId};
#[cfg(not(target_family = "wasm"))]
use teabloom_core::{
    MAX_ATTACHMENTS_PER_CELL, S3ObjectStore, download_attachment_bytes, format_bytes,
    sanitize_attachment_filename, storage_cache_namespace_key, upload_attachment_bytes,
};

use crate::i18n::current_locale;
#[cfg(not(target_family = "wasm"))]
use crate::sheets::SettingsSection;

#[cfg(not(target_family = "wasm"))]
use super::{BackendKind, DbBackend};
use super::{BannerKind, BannerMessage, WorkspaceView};

#[cfg(not(target_family = "wasm"))]
#[derive(Debug, Clone)]
pub struct AttachmentLightboxState {
    pub item: AttachmentItem,
    pub image_path: PathBuf,
}

#[cfg(not(target_family = "wasm"))]
impl WorkspaceView {
    pub fn is_storage_configured(&self) -> bool {
        self.storage_config.is_some()
    }

    pub fn can_upload_attachments(&self) -> bool {
        self.storage_config.is_some()
            && matches!(
                &self.db,
                DbBackend::Ready {
                    kind: BackendKind::Postgres,
                    ..
                }
            )
    }

    pub fn cached_thumbnail_path(&self, sha256: &str) -> Option<PathBuf> {
        self.attachment_thumb_paths.get(sha256).cloned()
    }

    pub fn open_storage_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_page(SettingsSection::Storage, window, cx);
    }

    /// Schedule a deduplicated, non-blocking background lookup/fetch for a previewable raster image
    /// thumbnail. Never blocks the GPUI UI thread and never previews `image/svg+xml`.
    pub fn ensure_thumbnail_cached(
        &mut self,
        item: &AttachmentItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !item.is_previewable_image() {
            return;
        }
        if self.attachment_thumb_paths.contains_key(&item.sha256)
            || self.attachment_inflight_thumbs.contains(&item.sha256)
        {
            return;
        }
        let Some(cache) = self.attachment_cache.clone() else {
            return;
        };
        let Some(cfg) = self.storage_config.clone() else {
            return;
        };

        let sha = item.sha256.clone();
        let item_owned = item.clone();
        self.attachment_inflight_thumbs.insert(sha.clone());

        let rx = self.tokio.spawn(async move {
            let ns_key = storage_cache_namespace_key(&cfg.endpoint, &cfg.bucket);
            let cache_check = cache.clone();
            let ns_check = ns_key.clone();
            let sha_check = item_owned.sha256.clone();
            if let Ok(Some(path)) = tokio::task::spawn_blocking(move || {
                cache_check.get_verified_path(&ns_check, &sha_check)
            })
            .await
            {
                return Ok::<PathBuf, String>(path);
            }

            let s3 = S3ObjectStore::new(cfg).map_err(|e| e.to_string())?;
            let _bytes = download_attachment_bytes(&s3, &item_owned, Some((&cache, &ns_key)))
                .await
                .map_err(|e| e.to_string())?;
            let path = cache
                .object_path(&ns_key, &item_owned.sha256)
                .ok_or_else(|| "invalid cache path".to_string())?;
            Ok(path)
        });

        cx.spawn_in(window, async move |weak, cx| {
            let result = rx.await.ok();
            let _ = weak.update(cx, |this, cx| {
                this.attachment_inflight_thumbs.remove(&sha);
                if let Some(Ok(path)) = result {
                    this.attachment_thumb_paths.insert(sha, path);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn pick_and_upload_attachments(
        &mut self,
        row_id: RowId,
        col_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        if self.attachment_uploading {
            return;
        }
        let Some(cfg) = self.storage_config.clone() else {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Warning,
                text: locale.attachment_unconfigured_hint().to_string(),
            });
            cx.notify();
            return;
        };
        if !self.can_upload_attachments() {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Warning,
                text: locale.attachment_demo_or_readonly_hint().to_string(),
            });
            cx.notify();
            return;
        }

        let existing_items: Vec<AttachmentItem> = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .rows
            .get(&row_id)
            .and_then(|r| r.values.get(&col_name))
            .map(|v| v.as_attachments().to_vec())
            .unwrap_or_default();
        let table_name = self.active_table_name.clone();
        let cache = self.attachment_cache.clone();

        let path_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });

        cx.spawn_in(window, async move |weak, cx| {
            let Ok(Ok(Some(paths))) = path_rx.await else {
                return;
            };
            if paths.is_empty() {
                return;
            }
            if existing_items.len() + paths.len() > MAX_ATTACHMENTS_PER_CELL {
                let _ = weak.update(cx, |this, cx| {
                    this.banner = Some(BannerMessage {
                        kind: BannerKind::Error,
                        text: format!(
                            "Cannot exceed {MAX_ATTACHMENTS_PER_CELL} attachments in a single cell."
                        ),
                    });
                    cx.notify();
                });
                return;
            }

            let tokio = match weak.update(cx, |this, cx| {
                this.attachment_uploading = true;
                cx.notify();
                this.tokio.clone()
            }) {
                Ok(t) => t,
                Err(_) => return,
            };

            let rx = tokio.spawn(async move {
                let s3 = S3ObjectStore::new(cfg.clone()).map_err(|e| e.to_string())?;
                let ns_key = storage_cache_namespace_key(&cfg.endpoint, &cfg.bucket);
                let mut uploaded = Vec::with_capacity(paths.len());
                let mut thumb_updates = Vec::new();

                for path in paths {
                    let fname = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("attachment")
                        .to_string();
                    let read_path = path.clone();
                    let raw = tokio::task::spawn_blocking(move || std::fs::read(&read_path))
                        .await
                        .map_err(|e| e.to_string())?
                        .map_err(|e| format!("Failed to read `{fname}`: {e}"))?;

                    let cache_ref = cache.as_ref().map(|c| (c, ns_key.as_str()));
                    let item = upload_attachment_bytes(
                        &s3,
                        cfg.prefix.as_deref(),
                        &table_name,
                        &fname,
                        raw,
                        cache_ref,
                    )
                    .await
                    .map_err(|e| e.to_string())?;

                    if item.is_previewable_image()
                        && let Some(c) = &cache
                        && let Some(p) = c.object_path(&ns_key, &item.sha256)
                    {
                        thumb_updates.push((item.sha256.clone(), p));
                    }
                    uploaded.push(item);
                }

                Ok::<(Vec<AttachmentItem>, Vec<(String, PathBuf)>), String>((
                    uploaded,
                    thumb_updates,
                ))
            });

            let result = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                this.attachment_uploading = false;
                let locale = current_locale(cx);
                match result {
                    Ok(Ok((new_items, thumb_updates))) => {
                        for (sha, path) in thumb_updates {
                            this.attachment_thumb_paths.insert(sha, path);
                        }
                        let added = new_items.len();
                        let mut merged = existing_items;
                        merged.extend(new_items);
                        this.commit_cell_value(
                            row_id,
                            col_name,
                            CellValue::Attachments(merged),
                            window,
                            cx,
                        );
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Info,
                            text: locale.attachment_uploaded_banner(added),
                        });
                    }
                    Ok(Err(err)) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: err,
                        });
                    }
                    Err(err) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: format!("Upload task cancelled: {err}"),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn open_attachment_preview(
        &mut self,
        item: AttachmentItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        if !item.is_previewable_image() {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Warning,
                text: locale.attachment_svg_no_inline_hint().to_string(),
            });
            cx.notify();
            return;
        }
        if let Some(path) = self.attachment_thumb_paths.get(&item.sha256).cloned() {
            self.attachment_lightbox = Some(AttachmentLightboxState {
                item,
                image_path: path,
            });
            self.focus_handle.focus(window, cx);
            cx.notify();
            return;
        }
        let Some(cfg) = self.storage_config.clone() else {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Warning,
                text: locale.attachment_unconfigured_hint().to_string(),
            });
            cx.notify();
            return;
        };
        let Some(cache) = self.attachment_cache.clone() else {
            return;
        };

        let item_bg = item.clone();
        let rx = self.tokio.spawn(async move {
            let ns_key = storage_cache_namespace_key(&cfg.endpoint, &cfg.bucket);
            let s3 = S3ObjectStore::new(cfg).map_err(|e| e.to_string())?;
            let _bytes = download_attachment_bytes(&s3, &item_bg, Some((&cache, &ns_key)))
                .await
                .map_err(|e| e.to_string())?;
            let path = cache
                .object_path(&ns_key, &item_bg.sha256)
                .ok_or_else(|| "invalid cache path".to_string())?;
            Ok::<PathBuf, String>(path)
        });

        cx.spawn_in(window, async move |weak, cx| {
            let result = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                match result {
                    Ok(Ok(path)) => {
                        this.attachment_thumb_paths
                            .insert(item.sha256.clone(), path.clone());
                        this.attachment_lightbox = Some(AttachmentLightboxState {
                            item,
                            image_path: path,
                        });
                        this.focus_handle.focus(window, cx);
                    }
                    Ok(Err(err)) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: err,
                        });
                    }
                    Err(err) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: format!("Preview task failed: {err}"),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn close_attachment_lightbox(&mut self, cx: &mut Context<Self>) {
        if self.attachment_lightbox.take().is_some() {
            cx.notify();
        }
    }

    pub fn download_attachment_to_disk(
        &mut self,
        item: AttachmentItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        let Some(cfg) = self.storage_config.clone() else {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Warning,
                text: locale.attachment_unconfigured_hint().to_string(),
            });
            cx.notify();
            return;
        };
        let cache = self.attachment_cache.clone();
        let safe_name = sanitize_attachment_filename(&item.filename);
        let initial_dir = std::env::var_os("HOME")
            .map(|h| {
                let dl = PathBuf::from(&h).join("Downloads");
                if dl.is_dir() { dl } else { PathBuf::from(h) }
            })
            .unwrap_or_else(|| PathBuf::from("."));
        let path_rx = cx.prompt_for_new_path(&initial_dir, Some(&safe_name));
        let tokio = self.tokio.clone();

        cx.spawn_in(window, async move |weak, cx| {
            let Ok(Ok(Some(dest_path))) = path_rx.await else {
                return;
            };
            let item_bg = item.clone();
            let rx = tokio.spawn(async move {
                let ns_key = storage_cache_namespace_key(&cfg.endpoint, &cfg.bucket);
                let s3 = S3ObjectStore::new(cfg).map_err(|e| e.to_string())?;
                let cache_ref = cache.as_ref().map(|c| (c, ns_key.as_str()));
                let bytes = download_attachment_bytes(&s3, &item_bg, cache_ref)
                    .await
                    .map_err(|e| e.to_string())?;
                let write_path = dest_path.clone();
                tokio::task::spawn_blocking(move || std::fs::write(&write_path, &bytes))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| format!("Failed to write file: {e}"))?;
                Ok::<(), String>(())
            });

            let result = rx.await;
            let _ = weak.update(cx, |this, cx| {
                let locale = current_locale(cx);
                match result {
                    Ok(Ok(())) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Info,
                            text: locale.attachment_downloaded_banner(&safe_name),
                        });
                    }
                    Ok(Err(err)) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: err,
                        });
                    }
                    Err(err) => {
                        this.banner = Some(BannerMessage {
                            kind: BannerKind::Error,
                            text: format!("Download cancelled: {err}"),
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Remove an attachment reference from a cell without sending `DeleteObject`, so Undo/Redo
    /// and row audit rollback can cleanly restore the attachment.
    pub fn remove_attachment_reference(
        &mut self,
        row_id: RowId,
        col_name: String,
        attachment_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        let existing: Vec<AttachmentItem> = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .rows
            .get(&row_id)
            .and_then(|r| r.values.get(&col_name))
            .map(|v| v.as_attachments().to_vec())
            .unwrap_or_default();

        let removed_name = existing
            .iter()
            .find(|a| a.id == attachment_id)
            .map(|a| a.filename.clone());
        let next: Vec<AttachmentItem> = existing
            .into_iter()
            .filter(|a| a.id != attachment_id)
            .collect();

        let next_val = if next.is_empty() {
            CellValue::Null
        } else {
            CellValue::Attachments(next)
        };
        self.commit_cell_value(row_id, col_name, next_val, window, cx);
        if let Some(name) = removed_name {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: locale.attachment_removed_banner(&name),
            });
            cx.notify();
        }
    }

    pub(super) fn render_attachment_lightbox(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let lb = self.attachment_lightbox.as_ref()?;
        let locale = current_locale(cx);
        let theme = cx.theme();
        let item_for_dl = lb.item.clone();
        let meta_label = match (lb.item.width, lb.item.height) {
            (Some(w), Some(h)) => {
                format!("{}×{} · {}", w, h, format_bytes(lb.item.size_bytes))
            }
            _ => format_bytes(lb.item.size_bytes),
        };

        Some(
            div()
                .id("attachment-lightbox-backdrop")
                .absolute()
                .inset_0()
                .bg(gpui_kit::hsla(0.0, 0.0, 0.0, 0.72))
                .flex()
                .items_center()
                .justify_center()
                .on_mouse_down(gpui_kit::MouseButton::Left, cx.listener(|this, _, _, cx| {
                    this.close_attachment_lightbox(cx);
                }))
                .child(
                    v_flex()
                        .id("attachment-lightbox-dialog")
                        .w(px(760.0))
                        .max_w(px(900.0))
                        .max_h(px(720.0))
                        .bg(theme.popover)
                        .border_1()
                        .border_color(theme.border)
                        .rounded(px(10.0))
                        .overflow_hidden()
                        .on_mouse_down(gpui_kit::MouseButton::Left, |_, _, cx| {
                            cx.stop_propagation();
                        })
                        .child(
                            h_flex()
                                .px(px(14.0))
                                .py(px(10.0))
                                .border_b_1()
                                .border_color(theme.border)
                                .items_center()
                                .justify_between()
                                .gap(px(10.0))
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .min_w_0()
                                        .child(
                                            Icon::new(IconName::Image)
                                                .size(px(15.0))
                                                .text_color(theme.muted_foreground),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(13.0))
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                                .text_color(theme.foreground)
                                                .truncate()
                                                .child(lb.item.filename.clone()),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.0))
                                                .text_color(theme.muted_foreground)
                                                .child(meta_label),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .items_center()
                                        .gap(px(6.0))
                                        .child(
                                            Button::new("lightbox-download")
                                                .xsmall()
                                                .ghost()
                                                .icon(Icon::new(IconName::Download).size(px(13.0)))
                                                .label(locale.attachment_download_btn())
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.download_attachment_to_disk(
                                                        item_for_dl.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                })),
                                        )
                                        .child(
                                            Button::new("lightbox-close")
                                                .xsmall()
                                                .ghost()
                                                .icon(Icon::new(IconName::Close).size(px(13.0)))
                                                .label(locale.attachment_lightbox_close())
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.close_attachment_lightbox(cx);
                                                })),
                                        ),
                                ),
                        )
                        .child(
                            div()
                                .p(px(16.0))
                                .flex()
                                .items_center()
                                .justify_center()
                                .bg(theme.background)
                                .min_h(px(320.0))
                                .max_h(px(620.0))
                                .child(
                                    img(lb.image_path.clone())
                                        .max_w(px(720.0))
                                        .max_h(px(580.0))
                                        .object_fit(ObjectFit::Contain)
                                        .rounded(px(6.0)),
                                ),
                        ),
                )
                .into_any_element(),
        )
    }
}

#[cfg(target_family = "wasm")]
impl WorkspaceView {
    pub fn is_storage_configured(&self) -> bool {
        false
    }

    pub fn can_upload_attachments(&self) -> bool {
        false
    }

    pub fn cached_thumbnail_path(&self, _sha256: &str) -> Option<PathBuf> {
        None
    }

    pub fn open_storage_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_page(crate::sheets::SettingsSection::General, window, cx);
    }

    pub fn ensure_thumbnail_cached(
        &mut self,
        _item: &AttachmentItem,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    pub fn pick_and_upload_attachments(
        &mut self,
        _row_id: RowId,
        _col_name: String,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.banner = Some(BannerMessage {
            kind: BannerKind::Warning,
            text: current_locale(cx)
                .attachment_unconfigured_hint()
                .to_string(),
        });
        cx.notify();
    }

    pub fn open_attachment_preview(
        &mut self,
        item: AttachmentItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.download_attachment_to_disk(item, window, cx);
    }

    #[allow(dead_code)]
    pub fn close_attachment_lightbox(&mut self, _cx: &mut Context<Self>) {}

    pub fn download_attachment_to_disk(
        &mut self,
        item: AttachmentItem,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        let safe_name = item.filename.clone();
        if let Some(window) = web_sys::window()
            && let Some(document) = window.document()
            && let Ok(el) = document.create_element("a")
            && let Ok(anchor) = wasm_bindgen::JsCast::dyn_into::<web_sys::HtmlAnchorElement>(el)
        {
            let href = format!("/api/v1/attachments/{}", item.key);
            anchor.set_href(&href);
            anchor.set_download(&safe_name);
            let _ = anchor.style().set_property("display", "none");
            if let Some(body) = document.body() {
                let _ = body.append_child(&anchor);
                anchor.click();
                let _ = body.remove_child(&anchor);
            } else {
                anchor.click();
            }
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: locale.web_attachment_download_started(&safe_name),
            });
            cx.notify();
            return;
        }
        self.banner = Some(BannerMessage {
            kind: BannerKind::Warning,
            text: locale.attachment_unconfigured_hint().to_string(),
        });
        cx.notify();
    }

    pub fn remove_attachment_reference(
        &mut self,
        row_id: RowId,
        col_name: String,
        attachment_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let locale = current_locale(cx);
        let existing: Vec<AttachmentItem> = self
            .table_state
            .read(cx)
            .delegate()
            .snapshot
            .rows
            .get(&row_id)
            .and_then(|r| r.values.get(&col_name))
            .map(|v| v.as_attachments().to_vec())
            .unwrap_or_default();

        let removed_name = existing
            .iter()
            .find(|a| a.id == attachment_id)
            .map(|a| a.filename.clone());
        let next: Vec<AttachmentItem> = existing
            .into_iter()
            .filter(|a| a.id != attachment_id)
            .collect();

        let next_val = if next.is_empty() {
            CellValue::Null
        } else {
            CellValue::Attachments(next)
        };
        self.commit_cell_value(row_id, col_name, next_val, window, cx);
        if let Some(name) = removed_name {
            self.banner = Some(BannerMessage {
                kind: BannerKind::Info,
                text: locale.attachment_removed_banner(&name),
            });
            cx.notify();
        }
    }

    pub(super) fn render_attachment_lightbox(&self, _cx: &mut Context<Self>) -> Option<AnyElement> {
        None
    }
}
