use std::collections::HashMap;
use std::sync::Arc;

use gpui_kit::{Context, Window};
#[cfg(not(target_family = "wasm"))]
use teabloom_core::{
    AuditContext, ConfigSource, PgStore, SqliteStore, TeabloomConfig, WorkspaceProfile,
    cache_key_for_database_url, sanitize_database_error,
};
use teabloom_core::{ChildDeletePolicy, CoreError, CoreService, RealtimeEvent, RefTableIndex};

#[cfg(not(target_family = "wasm"))]
use crate::i18n::current_locale;

use super::*;

#[cfg(not(target_family = "wasm"))]
use super::cache::config_source_label;

#[cfg(not(target_family = "wasm"))]
impl WorkspaceView {
    // -----------------------------------------------------------------------
    // Multi-Workspace Registry & Isolation Switching (P2-2a)
    // -----------------------------------------------------------------------

    pub(super) fn active_workspace_profile(&self) -> Option<&WorkspaceProfile> {
        let id = self.active_workspace_id.as_deref()?;
        self.workspaces.iter().find(|w| w.id == id)
    }

    pub(super) fn effective_actor_name(&self) -> Option<String> {
        if let Some(ws_actor) = self
            .active_workspace_profile()
            .and_then(|w| w.actor_name.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return Some(ws_actor.to_string());
        }
        self.global_actor_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }

    pub(super) fn reload_workspace_registry(&mut self) {
        let registry = TeabloomConfig::load_workspace_registry();
        self.workspaces = registry.effective_workspaces();
        self.active_workspace_id = registry.active_workspace().map(|w| w.id);
        self.global_actor_name = registry.actor_name;
        self.env_url_override_active =
            !self.bypass_env_url && TeabloomConfig::env_database_url().is_some();
    }

    /// Cleanly switch to a saved workspace profile: stops the previous `ChangeSubscriber`,
    /// bumps `connect_seq`/`table_load_seq` to discard in-flight tasks, clears per-workspace
    /// in-memory caches and Undo stacks, hydrates the target workspace's isolated SHA-256
    /// `DiskCache`, persists `active_workspace_id`, and reconnects PostgreSQL.
    pub fn switch_workspace(
        &mut self,
        workspace_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(target) = self
            .workspaces
            .iter()
            .find(|w| w.id == workspace_id)
            .cloned()
        else {
            return;
        };

        // Persist active_workspace_id in config.toml so next launch restores this workspace.
        let mut reg = TeabloomConfig::load_workspace_registry();
        reg.ensure_migrated_workspaces();
        if reg.set_active_workspace(&target.id).is_ok() {
            let _ = reg.save_workspace_state();
        }
        self.workspaces = reg.effective_workspaces();
        self.active_workspace_id = Some(target.id.clone());
        self.global_actor_name = reg.actor_name;
        self.bypass_env_url = true;
        self.env_url_override_active = false;
        self.url_override = Some(target.database_url.clone());

        // Stop old realtime subscriber & invalidate any in-flight table/connect/disk tasks.
        self._realtime_task = None;
        self.live_sync_active = false;
        self._disk_flush_task = None;
        self._layout_save_task = None;
        self._widgets_save_task = None;
        self._view_save_task = None;
        self.pending_disk_tables.clear();
        self.pending_disk_manifest = false;
        self.connect_seq = self.connect_seq.wrapping_add(1);
        self.table_load_seq = self.table_load_seq.wrapping_add(1);
        self.row_writes.clear_all();
        self.undo = UndoManager::new();
        self.table_cache.clear();
        self.tables.clear();
        self.active_table_name.clear();
        self.views_by_table.clear();
        self.active_view_id_by_table.clear();
        self.cached_layout = None;
        self.widgets_config = WorkspaceWidgetsConfig::default();
        self.active_sheet = None;
        self.close_column_popovers(cx);

        // Hydrate isolated SWR disk cache for the target workspace before connecting.
        let cache_key = cache_key_for_database_url(&target.database_url);
        let manifest = self
            .disk_cache
            .as_ref()
            .and_then(|c| c.load_manifest(&cache_key));
        let preferred_name = manifest.as_ref().and_then(|m| {
            m.last_active_table
                .as_ref()
                .filter(|name| m.tables.iter().any(|t| &t.name == *name))
                .cloned()
                .or_else(|| m.tables.first().map(|t| t.name.clone()))
        });
        let hydrated_cached = preferred_name.as_deref().and_then(|name| {
            self.disk_cache
                .as_ref()
                .and_then(|c| c.load_table(&cache_key, name))
                .map(|raw| (name.to_string(), raw.into_snapshot()))
        });

        let locale = current_locale(cx);
        if let Some((active_name, mut snap)) = hydrated_cached {
            let (ref_index, ref_schemas) = hydrate_refs_from_disk_cache(
                &snap.schema,
                self.disk_cache.as_ref(),
                &cache_key,
                &mut self.table_cache,
            );
            if snap.schema.has_formula_columns() {
                let _ = self.formula.evaluate_snapshot(&mut snap, &ref_index);
            }
            self.tables = manifest
                .as_ref()
                .map(|m| m.tables.clone())
                .unwrap_or_default();
            self.active_table_name = active_name.clone();
            self.table_cache.insert(
                active_name,
                CachedTable {
                    snapshot: snap.clone(),
                    dirty: true,
                },
            );
            self.set_db(DbBackend::Connecting {
                cache_key: cache_key.clone(),
                hydrated_from_cache: true,
                offline_error: None,
            });
            self.apply_loaded_snapshot(snap, ref_index, ref_schemas, None, cx);
        } else {
            let placeholder = connecting_placeholder_snapshot(locale, false);
            self.set_db(DbBackend::Connecting {
                cache_key: cache_key.clone(),
                hydrated_from_cache: false,
                offline_error: None,
            });
            self.apply_loaded_snapshot(
                placeholder,
                RefTableIndex::default(),
                HashMap::new(),
                None,
                cx,
            );
        }

        self.settings_page = None;
        self.connect_postgres(window, cx);
        self.banner = Some(BannerMessage {
            kind: BannerKind::Info,
            text: locale.ws_switched_banner(&target.name),
        });
        cx.notify();
    }

    // -----------------------------------------------------------------------
    // PostgreSQL Connection & Real-time PgListener
    // -----------------------------------------------------------------------

    pub fn connect_postgres(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connect_seq = self.connect_seq.wrapping_add(1);
        let connect_seq = self.connect_seq;
        self._realtime_task = None;
        self.live_sync_active = false;
        self.row_writes.clear_all();

        let cfg_res = if let Some(override_url) = self.url_override.clone() {
            Ok((
                TeabloomConfig {
                    database_url: override_url,
                    ..Default::default()
                },
                ConfigSource::File(
                    TeabloomConfig::default_config_path()
                        .unwrap_or_else(|| std::path::PathBuf::from("config.toml")),
                ),
            ))
        } else if self.bypass_env_url {
            let reg = TeabloomConfig::load_workspace_registry();
            match reg.resolved_database_url() {
                Some(url) => Ok((
                    TeabloomConfig {
                        database_url: url,
                        ..reg
                    },
                    ConfigSource::File(
                        TeabloomConfig::default_config_path()
                            .unwrap_or_else(|| std::path::PathBuf::from("config.toml")),
                    ),
                )),
                None => Err(CoreError::ConfigMissing(
                    "No workspace configured".to_string(),
                )),
            }
        } else {
            TeabloomConfig::load()
        };
        let (cfg, source) = match cfg_res {
            Ok(pair) => pair,
            Err(err) => {
                self.loading_phase = LoadingPhase::Idle;
                self.live_sync_active = false;
                if let DbBackend::Connecting {
                    hydrated_from_cache: true,
                    offline_error,
                    ..
                } = &mut self.db
                {
                    *offline_error = Some(err.to_string());
                    self.suppress_layout_save = true;
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::OfflineCached,
                        text: format!(
                            "PostgreSQL config unavailable ({err}). Showing cached data in read-only mode."
                        ),
                    });
                } else if let DbBackend::Ready {
                    kind: BackendKind::Demo { reason },
                    ..
                } = &mut self.db
                {
                    *reason = err.to_string();
                    self.suppress_layout_save = false;
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::Info,
                        text: format!("Demo mode (in-memory, QuickJS formulas active). {err}"),
                    });
                } else {
                    let banner = BannerMessage {
                        kind: BannerKind::Info,
                        text: format!("Demo mode (in-memory, QuickJS formulas active). {err}"),
                    };
                    self.fallback_to_demo(err.to_string(), banner, cx);
                }
                cx.notify();
                return;
            }
        };

        let source_label = config_source_label(&source);
        let is_sqlite = TeabloomConfig::is_sqlite_url(&cfg.database_url);
        let cache_key = if is_sqlite {
            String::new()
        } else {
            cache_key_for_database_url(&cfg.database_url)
        };

        // Preserve hydrated_from_cache if we already displayed real cached data for this DB (PG only).
        let hydrated_from_cache = if is_sqlite {
            false
        } else {
            match &self.db {
                DbBackend::Connecting {
                    cache_key: prev_key,
                    hydrated_from_cache,
                    ..
                } if prev_key == &cache_key => *hydrated_from_cache,
                DbBackend::Ready {
                    cache_key: Some(prev_key),
                    ..
                } if prev_key == &cache_key => !self.active_table_name.is_empty(),
                _ => false,
            }
        };

        let preferred_table = if hydrated_from_cache && !self.active_table_name.is_empty() {
            Some(self.active_table_name.clone())
        } else {
            None
        };

        self.set_db(DbBackend::Connecting {
            cache_key: cache_key.clone(),
            hydrated_from_cache,
            offline_error: None,
        });
        self.table_state.update(cx, |table, cx| {
            table.delegate_mut().set_read_only(true);
            table.refresh(cx);
        });
        self.suppress_layout_save = true;
        self.loading_phase = if hydrated_from_cache {
            LoadingPhase::RevalidatingCache {
                source_label: source_label.clone(),
            }
        } else {
            LoadingPhase::ConnectingInitial {
                source_label: source_label.clone(),
            }
        };
        self.banner = None;
        cx.notify();

        let formula = self.formula.clone();
        let audit_ctx = AuditContext::desktop_with_actor(self.effective_actor_name().as_deref());
        let raw_url_for_redaction = cfg.database_url.clone();
        let rx = self.tokio.spawn(async move {
            let validated_url = cfg.validate()?;
            let (core, backend_kind) = if TeabloomConfig::is_sqlite_url(&validated_url) {
                let store = SqliteStore::connect(&validated_url)
                    .await?
                    .with_audit_context(audit_ctx);
                let display_name = TeabloomConfig::sqlite_display_name(&validated_url);
                (
                    Arc::new(CoreService::from_store(store, formula)),
                    BackendKind::Sqlite { display_name },
                )
            } else {
                let store = PgStore::connect(&validated_url)
                    .await?
                    .with_audit_context(audit_ctx);
                store.run_migrations().await?;
                (
                    Arc::new(CoreService::from_store(store, formula)),
                    BackendKind::Postgres,
                )
            };
            let tables = core.list_tables().await?;
            let target_table = preferred_table
                .filter(|pref| tables.iter().any(|t| &t.name == pref))
                .or_else(|| tables.first().map(|t| t.name.clone()));

            // Eliminate serial RTTs: fetch the initial table (+ refs concurrently), saved Dock
            // layout, and table views in parallel.
            let empty_refs = HashMap::new();
            let snapshot_fut = async {
                match &target_table {
                    Some(name) => core
                        .load_evaluated_snapshot_with_cache(name, &empty_refs)
                        .await
                        .map(Some),
                    None => Ok(None),
                }
            };
            let layout_fut = async {
                core.load_page_layout(DEFAULT_LAYOUT_NAME)
                    .await
                    .ok()
                    .flatten()
                    .map(|p| p.dock_state_json)
            };
            let widgets_fut = async {
                core.load_page_layout(WORKSPACE_WIDGETS_LAYOUT_NAME)
                    .await
                    .ok()
                    .flatten()
                    .map(|p| p.dock_state_json)
            };
            let views_fut = async {
                match &target_table {
                    Some(name) => core.list_views(name).await.unwrap_or_default(),
                    None => Vec::new(),
                }
            };
            let (first_loaded_res, saved_layout, saved_widgets, first_views) =
                crate::runtime::join4(snapshot_fut, layout_fut, widgets_fut, views_fut).await;
            let first_loaded = first_loaded_res?;
            Ok::<_, CoreError>((
                core,
                backend_kind,
                tables,
                first_loaded,
                saved_layout,
                saved_widgets,
                first_views,
            ))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                if this.connect_seq != connect_seq {
                    return;
                }
                match res {
                    Ok(Ok((
                        core,
                        backend_kind,
                        tables,
                        first_loaded,
                        saved_layout,
                        saved_widgets,
                        first_views,
                    ))) => {
                        let current_active = this.active_table_name.clone();
                        let is_pg_ready = matches!(backend_kind, BackendKind::Postgres);
                        this.set_db(DbBackend::Ready {
                            core: core.clone(),
                            kind: backend_kind,
                            cache_key: if is_pg_ready {
                                Some(cache_key.clone())
                            } else {
                                None
                            },
                        });
                        this.table_state.update(cx, |table, cx| {
                            table.delegate_mut().set_read_only(false);
                            table.refresh(cx);
                        });
                        this.tables = tables;
                        this.loading_phase = LoadingPhase::Idle;
                        if !this.welcome_dismissed {
                            this.welcome_dismissed = true;
                            this.persist_welcome_dismissed(true);
                        }

                        // Mark any pre-connect cached tables dirty and drop deleted tables.
                        for entry in this.table_cache.values_mut() {
                            entry.dirty = true;
                        }
                        this.prune_removed_tables_from_cache();

                        if let Some(loaded) = first_loaded {
                            this.record_loaded_into_cache(&loaded, true, cx);
                            let loaded_name = loaded.snapshot.schema.name.clone();
                            if !first_views.is_empty() {
                                let next_vid = this
                                    .active_view_id_by_table
                                    .get(&loaded_name)
                                    .copied()
                                    .filter(|id| first_views.iter().any(|v| v.id == *id))
                                    .unwrap_or_else(|| first_views[0].id);
                                this.views_by_table.insert(loaded_name.clone(), first_views);
                                this.active_view_id_by_table
                                    .insert(loaded_name.clone(), next_vid);
                            }
                            let user_switched_elsewhere = !current_active.is_empty()
                                && current_active != loaded_name
                                && this.tables.iter().any(|t| t.name == current_active);

                            if user_switched_elsewhere {
                                // User navigated to another cached table while PG was connecting;
                                // keep their selection and immediately revalidate that table.
                                this.revalidate_active_table_from_pg(window, cx);
                                this.load_views_for_table(current_active, window, cx);
                            } else {
                                let preserved = if current_active == loaded_name {
                                    Some(this.capture_view_state(cx))
                                } else {
                                    None
                                };
                                this.apply_loaded_snapshot(
                                    loaded.snapshot,
                                    loaded.ref_index,
                                    loaded.ref_schemas,
                                    preserved,
                                    cx,
                                );
                                this.sync_filter_input_from_active_view(window, cx);
                            }
                        } else {
                            this.apply_empty_tables_state(cx);
                            this.schedule_disk_flush(None, true, cx);
                        }

                        if let Some(widgets_json) = saved_widgets {
                            this.widgets_config =
                                WorkspaceWidgetsConfig::from_json_value(widgets_json);
                        }
                        if let Some(layout_json) = saved_layout {
                            if this.cached_layout.as_ref() != Some(&layout_json) {
                                this.restore_saved_layout(layout_json.clone(), window, cx);
                            }
                            this.cached_layout = Some(layout_json);
                        }
                        this.suppress_layout_save = false;
                        if this.layout_needs_save {
                            this.layout_needs_save = false;
                            this.schedule_layout_save(window, cx);
                        }
                        this.start_realtime_listener(core, window, cx);
                        this.banner = None;
                    }
                    Ok(Err(err)) => {
                        this.loading_phase = LoadingPhase::Idle;
                        this.live_sync_active = false;
                        let locale = current_locale(cx);
                        let safe_err =
                            sanitize_database_error(&err.to_string(), &raw_url_for_redaction);
                        if hydrated_from_cache {
                            this.set_db(DbBackend::Connecting {
                                cache_key: cache_key.clone(),
                                hydrated_from_cache: true,
                                offline_error: Some(safe_err.clone()),
                            });
                            this.suppress_layout_save = true;
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::OfflineCached,
                                text: locale.banner_pg_unreachable_cached(&safe_err),
                            });
                        } else {
                            let banner = BannerMessage {
                                kind: BannerKind::Warning,
                                text: locale.banner_pg_failed_demo(&safe_err),
                            };
                            this.fallback_to_demo(safe_err, banner, cx);
                        }
                    }
                    Err(_) => {
                        this.loading_phase = LoadingPhase::Idle;
                        this.live_sync_active = false;
                        let locale = current_locale(cx);
                        if hydrated_from_cache {
                            this.set_db(DbBackend::Connecting {
                                cache_key: cache_key.clone(),
                                hydrated_from_cache: true,
                                offline_error: Some("Background worker stopped.".to_string()),
                            });
                            this.suppress_layout_save = true;
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::OfflineCached,
                                text: locale.banner_pg_worker_stopped_cached().to_string(),
                            });
                        } else {
                            let banner = BannerMessage {
                                kind: BannerKind::Error,
                                text: locale.banner_pg_worker_stopped_demo().to_string(),
                            };
                            this.fallback_to_demo(
                                "Background worker stopped".to_string(),
                                banner,
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(target_family = "wasm")]
impl WorkspaceView {
    pub fn switch_workspace(
        &mut self,
        _workspace_id: String,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
    }

    pub fn connect_postgres(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.connect_web_remote_store(window, cx);
    }
}

impl WorkspaceView {
    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub(super) fn revalidate_active_table_from_pg(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(core) = self.active_core() else {
            return;
        };
        if self.active_table_name.is_empty() {
            return;
        }
        let active = self.active_table_name.clone();
        let target = active.clone();
        let load_seq = self.table_load_seq;
        let clean_refs = self.clean_cached_ref_snapshots(&active);
        self.loading_phase = LoadingPhase::RefreshingTable {
            table_name: active.clone(),
        };
        cx.notify();

        let rx = self.tokio.spawn(async move {
            core.load_evaluated_snapshot_with_cache(&active, &clean_refs)
                .await
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update(cx, |this, cx| {
                let is_current =
                    this.table_load_seq == load_seq && this.active_table_name == target;
                if is_current {
                    this.loading_phase = LoadingPhase::Idle;
                }
                if let Ok(Ok(loaded)) = res {
                    this.record_loaded_into_cache(&loaded, true, cx);
                    if is_current {
                        let preserved = this.capture_view_state(cx);
                        this.apply_loaded_snapshot(
                            loaded.snapshot,
                            loaded.ref_index,
                            loaded.ref_schemas,
                            Some(preserved),
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn start_realtime_listener(
        &mut self,
        core: Arc<CoreService>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut rx = match self.tokio.subscribe_changes(&core) {
            Ok(Some(rx)) => rx,
            Ok(None) => {
                self.live_sync_active = false;
                self._realtime_task = None;
                return;
            }
            Err(err) => {
                tracing::warn!("Failed to subscribe to realtime changes: {err}");
                self.live_sync_active = false;
                self._realtime_task = None;
                return;
            }
        };
        self.live_sync_active = true;

        let task = cx.spawn_in(window, async move |weak, cx| {
            while let Some(event) = rx.recv().await {
                let alive = weak.update_in(cx, |this, window, cx| {
                    this.handle_realtime_event(event, window, cx);
                });
                if alive.is_err() {
                    break;
                }
            }
            let _ = weak.update(cx, |this, cx| {
                this.live_sync_active = false;
                cx.notify();
            });
        });

        self._realtime_task = Some(task);
    }

    pub(super) fn reload_referenced_table_for_active(
        &mut self,
        ref_table: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(core) = self.active_core() else {
            return;
        };
        let ref_name = ref_table.clone();
        let rx = self.tokio.spawn(async move {
            let (tables_res, ref_snap_res) =
                crate::runtime::join2(core.list_tables(), core.load_table_snapshot(&ref_name))
                    .await;
            Ok::<_, CoreError>((tables_res?, ref_snap_res?))
        });

        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Ok((tables, ref_snap))) = rx.await {
                let _ = weak.update(cx, |this, cx| {
                    this.tables = tables;
                    this.prune_removed_tables_from_cache();
                    this.table_cache.insert(
                        ref_table.clone(),
                        CachedTable {
                            snapshot: ref_snap,
                            dirty: false,
                        },
                    );
                    this.schedule_disk_flush(Some(ref_table.clone()), true, cx);

                    // If the active table still references `ref_table`, rebuild its RefTableIndex
                    // and re-evaluate formulas locally without re-fetching the active table!
                    let active_refs = this
                        .table_state
                        .read(cx)
                        .delegate()
                        .snapshot
                        .schema
                        .referenced_tables();
                    if active_refs.iter().any(|t| t == &ref_table) {
                        let mut ref_snaps = HashMap::new();
                        let mut ref_schemas = HashMap::new();
                        for rname in active_refs {
                            if let Some(entry) = this.table_cache.get(&rname) {
                                ref_schemas.insert(rname.clone(), entry.snapshot.schema.clone());
                                ref_snaps.insert(rname, entry.snapshot.clone());
                            }
                        }
                        let new_ref_index = RefTableIndex::from_snapshots(&ref_snaps);
                        let formula = this.formula.clone();
                        this.table_state.update(cx, |tbl, cx| {
                            let delegate = tbl.delegate_mut();
                            delegate.ref_index = new_ref_index;
                            for (k, v) in ref_schemas {
                                delegate.ref_schemas.insert(k, v);
                            }
                            if delegate.snapshot.schema.has_formula_columns() {
                                let _ = formula
                                    .evaluate_snapshot(&mut delegate.snapshot, &delegate.ref_index);
                            }
                            tbl.refresh(cx);
                        });
                        this.selection
                            .update(cx, |ch, cx| ch.notify_data_updated(cx));
                        this.mirror_active_snapshot_to_cache(false, cx);
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn handle_realtime_event(
        &mut self,
        event: RealtimeEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(core) = self.active_core() else {
            return;
        };

        match event {
            RealtimeEvent::RowChanges {
                table,
                upserted_ids,
                deleted_ids,
                versions,
            } => {
                if table == self.active_table_name {
                    let load_seq = self.table_load_seq;
                    // 1. Apply deletions locally while capturing parent_ids for tree rollup recalc.
                    let (schema, ids_to_fetch, deleted_parents, fallback_sel) = {
                        let mut affected_parents = Vec::new();
                        let mut fetch_ids = Vec::new();
                        let current_sel = self.selection.read(cx).active_row_id();
                        let (schema, fallback_sel) = self.table_state.update(cx, |tbl, cx| {
                            let (schema, fallback_sel) = {
                                let snap = &mut tbl.delegate_mut().snapshot;
                                for &del_id in &deleted_ids {
                                    if let Some(row) = snap.row(del_id) {
                                        if let Some(pid) = row.parent_id {
                                            affected_parents.push(pid);
                                        }
                                        let _ = snap
                                            .remove_row_local(del_id, ChildDeletePolicy::Reparent);
                                    }
                                }
                                for &uid in &upserted_ids {
                                    let incoming_ver =
                                        versions.get(&uid).copied().unwrap_or(i64::MAX);
                                    let already_applied = snap
                                        .row(uid)
                                        .is_some_and(|local| local.row_version >= incoming_ver);
                                    if !already_applied {
                                        fetch_ids.push(uid);
                                    }
                                }
                                let next_sel =
                                    if current_sel.is_some_and(|id| !snap.rows.contains_key(&id)) {
                                        Some(snap.visible_row(0).map(|v| v.row_id))
                                    } else {
                                        None
                                    };
                                (snap.schema.clone(), next_sel)
                            };
                            if !deleted_ids.is_empty() {
                                tbl.refresh(cx);
                            }
                            (schema, fallback_sel)
                        });
                        (schema, fetch_ids, affected_parents, fallback_sel)
                    };

                    if let Some(next_sel) = fallback_sel {
                        let active = self.active_table_name.clone();
                        self.selection.update(cx, |ch, cx| {
                            ch.set_selection(active, next_sel, cx);
                        });
                    }

                    if ids_to_fetch.is_empty() {
                        if !deleted_parents.is_empty() {
                            self.recompute_active_formulas_for(&deleted_parents, cx);
                        } else if !deleted_ids.is_empty() {
                            self.selection
                                .update(cx, |ch, cx| ch.notify_data_updated(cx));
                        }
                        if !deleted_ids.is_empty() {
                            self.mirror_active_snapshot_to_cache(true, cx);
                        }
                        self.refresh_table_summaries(window, cx);
                        return;
                    }

                    // 2. Batch-fetch only the changed rows from backend and incrementally recompute.
                    let rx = self.tokio.spawn(async move {
                        let (rows_res, tables_res) = crate::runtime::join2(
                            core.fetch_rows_by_ids(&schema, &ids_to_fetch),
                            core.list_tables(),
                        )
                        .await;
                        Ok::<_, CoreError>((rows_res?, tables_res?))
                    });

                    cx.spawn_in(window, async move |weak, cx| {
                        let res = rx.await;
                        let _ = weak.update(cx, |this, cx| {
                            if let Ok(Ok((rows, tables))) = res {
                                this.tables = tables;
                                this.prune_removed_tables_from_cache();
                                if this.table_load_seq == load_seq
                                    && this.active_table_name == table
                                {
                                    let mut dirty_ids = deleted_parents;
                                    this.table_state.update(cx, |tbl, _| {
                                        let snap = &mut tbl.delegate_mut().snapshot;
                                        for mut row in rows {
                                            // Never let a delayed NOTIFY fetch clobber a row that still has
                                            // in-flight/queued optimistic edits from this session.
                                            if this.row_writes.has_pending(&table, row.id) {
                                                if let Some(queued_cols) =
                                                    this.row_writes.queued_columns(&table, row.id)
                                                {
                                                    for (col, val) in queued_cols {
                                                        row.values.insert(col.clone(), val.clone());
                                                    }
                                                } else {
                                                    continue;
                                                }
                                            }
                                            if let Some(prev_parent) =
                                                snap.row(row.id).and_then(|r| r.parent_id)
                                                && prev_parent != row.parent_id.unwrap_or(-1)
                                            {
                                                dirty_ids.push(prev_parent);
                                            }
                                            dirty_ids.push(row.id);
                                            snap.upsert_row(row);
                                        }
                                    });
                                    this.recompute_active_formulas_for(&dirty_ids, cx);
                                    this.mirror_active_snapshot_to_cache(true, cx);
                                } else if let Some(entry) = this.table_cache.get_mut(&table) {
                                    entry.dirty = true;
                                }
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                } else {
                    // Mark the changed non-active table dirty in our in-memory cache.
                    if let Some(entry) = self.table_cache.get_mut(&table) {
                        entry.dirty = true;
                    }
                    // If the active table references `table`, reload ONLY the referenced table
                    // and re-evaluate active formulas locally.
                    let is_referenced = self
                        .table_state
                        .read(cx)
                        .delegate()
                        .snapshot
                        .schema
                        .referenced_tables()
                        .iter()
                        .any(|t| t == &table);
                    if is_referenced {
                        self.reload_referenced_table_for_active(table, window, cx);
                    } else {
                        self.refresh_table_summaries(window, cx);
                    }
                }
            }
            RealtimeEvent::SchemaChanged { table } => {
                if let Some(entry) = self.table_cache.get_mut(&table) {
                    entry.dirty = true;
                }
                if table == self.active_table_name {
                    let load_seq = self.table_load_seq;
                    let target = table.clone();
                    let preserved = self.capture_view_state(cx);
                    let clean_refs = self.clean_cached_ref_snapshots(&table);
                    let rx = self.tokio.spawn(async move {
                        let (tables_res, loaded_res) = crate::runtime::join2(
                            core.list_tables(),
                            core.load_evaluated_snapshot_with_cache(&table, &clean_refs),
                        )
                        .await;
                        Ok::<_, CoreError>((tables_res?, loaded_res?))
                    });
                    cx.spawn_in(window, async move |weak, cx| {
                        if let Ok(Ok((tables, loaded))) = rx.await {
                            let _ = weak.update(cx, |this, cx| {
                                this.tables = tables;
                                this.prune_removed_tables_from_cache();
                                this.record_loaded_into_cache(&loaded, true, cx);
                                if this.table_load_seq == load_seq
                                    && this.active_table_name == target
                                {
                                    this.apply_loaded_snapshot(
                                        loaded.snapshot,
                                        loaded.ref_index,
                                        loaded.ref_schemas,
                                        Some(preserved),
                                        cx,
                                    );
                                    this.banner = Some(BannerMessage {
                                        kind: BannerKind::Info,
                                        text: "Schema / formula updated live from PostgreSQL."
                                            .to_string(),
                                    });
                                }
                                cx.notify();
                            });
                        }
                    })
                    .detach();
                } else {
                    let is_referenced = self
                        .table_state
                        .read(cx)
                        .delegate()
                        .snapshot
                        .schema
                        .referenced_tables()
                        .iter()
                        .any(|t| t == &table);
                    if is_referenced {
                        self.reload_referenced_table_for_active(table, window, cx);
                    } else {
                        self.refresh_table_summaries(window, cx);
                    }
                }
            }
            RealtimeEvent::TablesChanged => {
                self.refresh_table_summaries(window, cx);
            }
            RealtimeEvent::ViewsChanged { table } => {
                self.load_views_for_table(table, window, cx);
            }
            RealtimeEvent::Reconnected => {
                // Listener missed notifications while disconnected: invalidate all cached tables.
                for entry in self.table_cache.values_mut() {
                    entry.dirty = true;
                }
                let load_seq = self.table_load_seq;
                let active = self.active_table_name.clone();
                let target = active.clone();
                let preserved = self.capture_view_state(cx);
                let rx = self.tokio.spawn(async move {
                    let empty_refs = HashMap::new();
                    let tables_fut = core.list_tables();
                    let loaded_fut = async {
                        if !active.is_empty() {
                            core.load_evaluated_snapshot_with_cache(&active, &empty_refs)
                                .await
                                .map(Some)
                        } else {
                            Ok(None)
                        }
                    };
                    let (tables_res, loaded_res) =
                        crate::runtime::join2(tables_fut, loaded_fut).await;
                    Ok::<_, CoreError>((tables_res?, loaded_res?))
                });
                cx.spawn_in(window, async move |weak, cx| {
                    if let Ok(Ok((tables, loaded))) = rx.await {
                        let _ = weak.update_in(cx, |this, window, cx| {
                            this.tables = tables;
                            this.prune_removed_tables_from_cache();
                            if let Some(loaded) = loaded {
                                this.record_loaded_into_cache(&loaded, true, cx);
                                if this.table_load_seq == load_seq
                                    && this.active_table_name == target
                                {
                                    this.apply_loaded_snapshot(
                                        loaded.snapshot,
                                        loaded.ref_index,
                                        loaded.ref_schemas,
                                        Some(preserved),
                                        cx,
                                    );
                                    this.load_views_for_table(target.clone(), window, cx);
                                }
                            } else {
                                if this.tables.is_empty() {
                                    this.apply_empty_tables_state(cx);
                                }
                                this.schedule_disk_flush(None, true, cx);
                            }
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Info,
                                text: "Live PostgreSQL listener reconnected and resynchronized."
                                    .to_string(),
                            });
                            cx.notify();
                        });
                    }
                })
                .detach();
            }
        }
    }
}
