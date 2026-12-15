use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Local, Utc};
use gpui_kit::{Context, Task, Window};
use teabloom_core::{
    CachedManifest, DEFAULT_STARTUP_CHECK_DELAY_SECS, DownloadProgress, ReleaseManifest,
    RuntimeInstallCapability, StagedUpdate, TeabloomConfig, UpdateAvailability, UpdateChannel,
    UpdateError, UpdateErrorKind, UpdaterClient, cleanup_stale_update_artifacts,
    current_app_version, default_updates_cache_dir, detect_current_install_capability,
    launch_detached_swap_helper, should_auto_check, validate_update_url,
};
use tokio::sync::mpsc;

use crate::i18n::{Locale, current_locale};
use crate::sheets::SettingsSection;

use super::WorkspaceView;

#[derive(Debug, Clone)]
pub enum UpdaterPhase {
    Idle,
    Checking,
    UpToDate {
        current_version: String,
    },
    UpdateAvailable {
        manifest: Box<ReleaseManifest>,
    },
    Downloading {
        manifest: Box<ReleaseManifest>,
        received_bytes: u64,
        total_bytes: Option<u64>,
        cancel: Arc<AtomicBool>,
    },
    Verifying {
        manifest: Box<ReleaseManifest>,
    },
    ReadyToRestart {
        manifest: Box<ReleaseManifest>,
        staged_app_path: PathBuf,
    },
    Installing {
        version: String,
    },
    Error {
        kind: UpdateErrorKind,
        status_code: Option<u16>,
        release_url: String,
    },
}

pub struct UpdaterState {
    pub channel: UpdateChannel,
    pub auto_check_enabled: bool,
    pub last_checked_at: Option<String>,
    pub capability: Option<RuntimeInstallCapability>,
    pub phase: UpdaterPhase,
    pub notice: Option<String>,
    check_seq: u64,
    _startup_task: Option<Task<()>>,
    _download_task: Option<Task<()>>,
}

impl UpdaterState {
    pub fn from_config() -> Self {
        let prefs = TeabloomConfig::load_update_preferences();
        Self {
            channel: UpdateChannel::from_config_str(prefs.channel.as_deref()),
            auto_check_enabled: prefs.auto_check,
            last_checked_at: prefs.last_checked_at,
            capability: None,
            phase: UpdaterPhase::Idle,
            notice: None,
            check_seq: 0,
            _startup_task: None,
            _download_task: None,
        }
    }

    pub fn is_busy_transfer(&self) -> bool {
        matches!(
            self.phase,
            UpdaterPhase::Downloading { .. }
                | UpdaterPhase::Verifying { .. }
                | UpdaterPhase::Installing { .. }
        )
    }

    pub fn has_attention_badge(&self) -> bool {
        matches!(
            self.phase,
            UpdaterPhase::UpdateAvailable { .. } | UpdaterPhase::ReadyToRestart { .. }
        )
    }

    pub fn formatted_last_checked(&self, locale: Locale) -> String {
        let Some(raw) = self
            .last_checked_at
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            return locale.settings_update_never_checked().to_string();
        };
        if let Ok(dt) = DateTime::parse_from_rfc3339(raw) {
            let local_dt = dt.with_timezone(&Local);
            return local_dt.format("%Y-%m-%d %H:%M").to_string();
        }
        raw.to_string()
    }
}

enum DownloadStreamEvent {
    Progress(DownloadProgress),
    Verifying,
    Finished(Box<Result<StagedUpdate, UpdateError>>),
}

pub fn download_percentage(received: u64, total: Option<u64>) -> Option<u8> {
    let t = total.filter(|&v| v > 0)?;
    let pct = ((received.min(t) as f64 / t as f64) * 100.0).round() as u8;
    Some(pct.min(100))
}

impl WorkspaceView {
    /// Start non-blocking updater initialization on launch:
    /// 1. Probe runtime install capability & clean up stale `.bak-*` / update cache off-thread.
    /// 2. If auto-check is enabled and 24h throttle has elapsed, wait ~5s and silently check.
    pub(super) fn init_updater_background_tasks(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let probe_rx = self.tokio.spawn(async move {
            tokio::task::spawn_blocking(move || {
                let cap = detect_current_install_capability();
                if let Some(updates_dir) = default_updates_cache_dir() {
                    cleanup_stale_update_artifacts(cap.app_bundle_path(), &updates_dir);
                }
                cap
            })
            .await
            .ok()
        });

        let should_auto = should_auto_check(
            self.updater.auto_check_enabled,
            self.updater.last_checked_at.as_deref(),
            Utc::now(),
        );
        let delay_rx = should_auto.then(|| {
            self.tokio.spawn(async move {
                tokio::time::sleep(Duration::from_secs(DEFAULT_STARTUP_CHECK_DELAY_SECS)).await;
            })
        });

        let task = cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Some(cap)) = probe_rx.await {
                let _ = weak.update(cx, |this, cx| {
                    this.updater.capability = Some(cap);
                    cx.notify();
                });
            }

            if let Some(delay) = delay_rx
                && delay.await.is_ok()
            {
                let _ = weak.update_in(cx, |this, window, cx| {
                    if this.updater.auto_check_enabled
                        && matches!(this.updater.phase, UpdaterPhase::Idle)
                    {
                        this.check_for_updates(false, window, cx);
                    }
                });
            }
        });

        self.updater._startup_task = Some(task);
    }

    /// Invoked from the native `Teabloom → Check for Updates…` menu item.
    pub fn open_updater_and_check(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings_page(SettingsSection::General, window, cx);
        if !self.updater.is_busy_transfer()
            && !matches!(self.updater.phase, UpdaterPhase::ReadyToRestart { .. })
        {
            self.check_for_updates(true, window, cx);
        }
    }

    pub(super) fn set_update_channel(
        &mut self,
        channel: UpdateChannel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.updater.channel == channel || self.updater.is_busy_transfer() {
            return;
        }
        self.updater.channel = channel;
        self.updater.notice = None;
        self.updater.phase = UpdaterPhase::Idle;
        self.updater.check_seq = self.updater.check_seq.wrapping_add(1);
        cx.notify();

        let channel_str = channel.as_config_str().to_string();
        self.tokio.spawn_detached(async move {
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(err) =
                    TeabloomConfig::save_update_preferences(Some(&channel_str), None, None)
                {
                    tracing::warn!("Failed to persist update channel preference: {err}");
                }
            })
            .await;
        });

        self.check_for_updates(true, window, cx);
    }

    pub(super) fn set_auto_check_updates(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.updater.auto_check_enabled == enabled {
            return;
        }
        self.updater.auto_check_enabled = enabled;
        cx.notify();

        self.tokio.spawn_detached(async move {
            let _ = tokio::task::spawn_blocking(move || {
                if let Err(err) =
                    TeabloomConfig::save_update_preferences(None, Some(enabled), None)
                {
                    tracing::warn!("Failed to persist auto_check_updates preference: {err}");
                }
            })
            .await;
        });
    }

    pub(super) fn check_for_updates(
        &mut self,
        manual: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.updater.is_busy_transfer() || matches!(self.updater.phase, UpdaterPhase::Checking) {
            return;
        }

        self.updater.check_seq = self.updater.check_seq.wrapping_add(1);
        let seq = self.updater.check_seq;
        let channel = self.updater.channel;
        let current_ver = current_app_version().to_string();

        self.updater.notice = None;
        self.updater.phase = UpdaterPhase::Checking;
        cx.notify();

        let rx = self.tokio.spawn(async move {
            let client = UpdaterClient::new()?;
            client.check_for_updates(channel, &current_ver).await
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                if this.updater.check_seq != seq {
                    return;
                }
                match res {
                    Ok(Ok(avail)) => {
                        let checked_ts = Utc::now().to_rfc3339();
                        this.updater.last_checked_at = Some(checked_ts.clone());
                        this.tokio.spawn_detached(async move {
                            let _ = tokio::task::spawn_blocking(move || {
                                let _ = TeabloomConfig::save_update_preferences(
                                    None,
                                    None,
                                    Some(&checked_ts),
                                );
                            })
                            .await;
                        });
                        this.updater.phase = match avail {
                            UpdateAvailability::UpToDate {
                                current_version, ..
                            } => UpdaterPhase::UpToDate { current_version },
                            UpdateAvailability::Available { manifest, .. } => {
                                UpdaterPhase::UpdateAvailable { manifest }
                            }
                        };
                    }
                    Ok(Err(err)) => {
                        if manual {
                            this.updater.phase = UpdaterPhase::Error {
                                kind: err.kind,
                                status_code: err.status_code,
                                release_url: channel.default_releases_url().to_string(),
                            };
                        } else {
                            // Silent startup check failure must never show an error banner.
                            tracing::debug!("Silent startup update check skipped: {err}");
                            this.updater.phase = UpdaterPhase::Idle;
                        }
                    }
                    Err(_) => {
                        if manual {
                            this.updater.phase = UpdaterPhase::Error {
                                kind: UpdateErrorKind::Io,
                                status_code: None,
                                release_url: channel.default_releases_url().to_string(),
                            };
                        } else {
                            this.updater.phase = UpdaterPhase::Idle;
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn start_update_download(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Guard: in-place download/install is strictly restricted to supported writable macOS arm64 .app bundles.
        if !self
            .updater
            .capability
            .as_ref()
            .is_some_and(RuntimeInstallCapability::can_install_in_place)
        {
            return;
        }

        let manifest = match &self.updater.phase {
            UpdaterPhase::UpdateAvailable { manifest } => (**manifest).clone(),
            _ => return,
        };

        let Some(updates_dir) = default_updates_cache_dir() else {
            self.updater.phase = UpdaterPhase::Error {
                kind: UpdateErrorKind::Io,
                status_code: None,
                release_url: manifest.release_url.clone(),
            };
            cx.notify();
            return;
        };

        let total_hint = manifest.assets.macos_arm64.as_ref().map(|a| a.size_bytes);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_worker = cancel.clone();

        self.updater.notice = None;
        self.updater.phase = UpdaterPhase::Downloading {
            manifest: Box::new(manifest.clone()),
            received_bytes: 0,
            total_bytes: total_hint,
            cancel,
        };
        cx.notify();

        let (tx, mut rx) = mpsc::unbounded_channel::<DownloadStreamEvent>();
        let manifest_worker = manifest.clone();
        self.tokio.spawn_detached(async move {
            let client = match UpdaterClient::new() {
                Ok(c) => c,
                Err(err) => {
                    let _ = tx.send(DownloadStreamEvent::Finished(Box::new(Err(err))));
                    return;
                }
            };

            let mut last_emit = Instant::now() - Duration::from_secs(1);
            let tx_prog = tx.clone();
            let staged_res = client
                .download_and_stage_macos_update(
                    &manifest_worker,
                    &updates_dir,
                    cancel_worker,
                    move |progress| {
                        let done = progress
                            .total_bytes
                            .is_some_and(|t| progress.received_bytes >= t);
                        if done || last_emit.elapsed() >= Duration::from_millis(80) {
                            last_emit = Instant::now();
                            let _ = tx_prog.send(DownloadStreamEvent::Progress(progress));
                            if done {
                                let _ = tx_prog.send(DownloadStreamEvent::Verifying);
                            }
                        }
                    },
                )
                .await;

            let _ = tx.send(DownloadStreamEvent::Finished(Box::new(staged_res)));
        });

        let fallback_url = manifest.release_url.clone();
        let manifest_for_cancel = manifest.clone();
        let task = cx.spawn_in(window, async move |weak, cx| {
            while let Some(ev) = rx.recv().await {
                let keep_going = weak
                    .update(cx, |this, cx| {
                        match ev {
                            DownloadStreamEvent::Progress(p) => {
                                if let UpdaterPhase::Downloading {
                                    received_bytes,
                                    total_bytes,
                                    ..
                                } = &mut this.updater.phase
                                {
                                    *received_bytes = p.received_bytes;
                                    if p.total_bytes.is_some() {
                                        *total_bytes = p.total_bytes;
                                    }
                                    cx.notify();
                                }
                                true
                            }
                            DownloadStreamEvent::Verifying => {
                                if let UpdaterPhase::Downloading { manifest, .. } =
                                    &this.updater.phase
                                {
                                    this.updater.phase = UpdaterPhase::Verifying {
                                        manifest: manifest.clone(),
                                    };
                                    cx.notify();
                                }
                                true
                            }
                            DownloadStreamEvent::Finished(res) => match *res {
                                Ok(staged) => {
                                    this.updater.phase = UpdaterPhase::ReadyToRestart {
                                        manifest: Box::new(staged.manifest),
                                        staged_app_path: staged.staged_app_path,
                                    };
                                    cx.notify();
                                    false
                                }
                                Err(err) => {
                                    if err.kind == UpdateErrorKind::Cancelled {
                                        this.updater.phase = UpdaterPhase::UpdateAvailable {
                                            manifest: Box::new(manifest_for_cancel.clone()),
                                        };
                                    } else {
                                        this.updater.phase = UpdaterPhase::Error {
                                            kind: err.kind,
                                            status_code: err.status_code,
                                            release_url: fallback_url.clone(),
                                        };
                                    }
                                    cx.notify();
                                    false
                                }
                            },
                        }
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        });

        self.updater._download_task = Some(task);
    }

    pub(super) fn cancel_update_download(&mut self, cx: &mut Context<Self>) {
        if let UpdaterPhase::Downloading { cancel, .. } = &self.updater.phase {
            cancel.store(true, Ordering::Relaxed);
            cx.notify();
        }
    }

    pub(super) fn restart_and_apply_update(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(RuntimeInstallCapability::Supported { app_bundle_path }) =
            self.updater.capability.clone()
        else {
            return;
        };

        let (manifest, staged_app_path) = match &self.updater.phase {
            UpdaterPhase::ReadyToRestart {
                manifest,
                staged_app_path,
            } => ((**manifest).clone(), staged_app_path.clone()),
            _ => return,
        };

        if self.row_writes.has_any_pending() {
            let locale = current_locale(cx);
            self.updater.notice = Some(locale.update_status_pending_writes_wait().to_string());
            cx.notify();
            return;
        }

        let Some(updates_dir) = default_updates_cache_dir() else {
            self.updater.phase = UpdaterPhase::Error {
                kind: UpdateErrorKind::Io,
                status_code: None,
                release_url: manifest.release_url.clone(),
            };
            cx.notify();
            return;
        };

        // Snapshot any pending disk-cache writes so we flush cleanly before quitting.
        let pending_flush = self.take_pending_disk_cache_snapshot();

        self.updater.notice = None;
        self.updater.phase = UpdaterPhase::Installing {
            version: manifest.version.clone(),
        };
        cx.notify();

        let expected_version = manifest.version.clone();
        let rx = self.tokio.spawn(async move {
            tokio::task::spawn_blocking(move || {
                if let Some((disk_cache, cache_key, tables_to_write, manifest_to_write)) =
                    pending_flush
                {
                    for snap in tables_to_write {
                        let _ = disk_cache.save_table(&cache_key, &snap);
                    }
                    if let Some(m) = manifest_to_write {
                        let _ = disk_cache.save_manifest(&cache_key, &m);
                    }
                }
                launch_detached_swap_helper(
                    &app_bundle_path,
                    &staged_app_path,
                    &expected_version,
                    &updates_dir,
                )
            })
            .await
            .map_err(|err| {
                UpdateError::new(
                    UpdateErrorKind::InstallLaunchFailed,
                    format!("Install helper task failed: {err}"),
                )
            })?
        });

        let fallback_url = manifest.release_url.clone();
        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| match res {
                Ok(Ok(_script_path)) => {
                    cx.quit();
                }
                Ok(Err(err)) => {
                    this.updater.phase = UpdaterPhase::Error {
                        kind: err.kind,
                        status_code: err.status_code,
                        release_url: fallback_url,
                    };
                    cx.notify();
                }
                Err(_) => {
                    this.updater.phase = UpdaterPhase::Error {
                        kind: UpdateErrorKind::InstallLaunchFailed,
                        status_code: None,
                        release_url: fallback_url,
                    };
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn take_pending_disk_cache_snapshot(
        &mut self,
    ) -> Option<(
        teabloom_core::DiskCache,
        String,
        Vec<teabloom_core::TableSnapshot>,
        Option<CachedManifest>,
    )> {
        let disk_cache = self.disk_cache.clone()?;
        let cache_key = self.cache_key()?.to_string();
        if self.pending_disk_tables.is_empty() && !self.pending_disk_manifest {
            return None;
        }
        let table_names: Vec<String> = self.pending_disk_tables.drain().collect();
        let tables_to_write: Vec<teabloom_core::TableSnapshot> = table_names
            .iter()
            .filter_map(|name| self.table_cache.get(name).map(|c| c.snapshot.clone()))
            .collect();
        let manifest_to_write = if self.pending_disk_manifest {
            self.pending_disk_manifest = false;
            Some(CachedManifest::new(
                self.tables.clone(),
                (!self.active_table_name.is_empty()).then(|| self.active_table_name.clone()),
                self.cached_layout.clone(),
            ))
        } else {
            None
        };
        Some((disk_cache, cache_key, tables_to_write, manifest_to_write))
    }

    /// Open a release URL in the default browser after strictly verifying it against the GitHub
    /// HTTPS host allowlist.
    pub(super) fn open_update_release_url(&self, raw_url: &str, cx: &mut Context<Self>) {
        let safe_url = match validate_update_url(raw_url) {
            Ok(parsed) => parsed.to_string(),
            Err(_) => self.updater.channel.default_releases_url().to_string(),
        };
        cx.open_url(&safe_url);
    }
}
