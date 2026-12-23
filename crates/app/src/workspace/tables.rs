use std::collections::HashMap;

use gpui_kit::{Context, Window};
use teabloom_core::{CoreError, RefTableIndex};

use crate::i18n::current_locale;

use super::*;

#[cfg(not(target_family = "wasm"))]
use super::cache::hydrate_refs_from_disk_cache;

impl WorkspaceView {
    pub(super) fn refresh_table_summaries(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(core) = self.active_core() else {
            return;
        };
        let rx = self.tokio.spawn(async move { core.list_tables().await });
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Ok(tables)) = rx.await {
                let _ = weak.update(cx, |this, cx| {
                    this.tables = tables;
                    this.prune_removed_tables_from_cache();
                    if this.tables.is_empty() && !this.active_table_name.is_empty() {
                        this.apply_empty_tables_state(cx);
                    }
                    this.schedule_disk_flush(None, true, cx);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    // -----------------------------------------------------------------------
    // Table Switching, Refresh & Seeding
    // -----------------------------------------------------------------------

    pub fn select_table(
        &mut self,
        table_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if table_name == self.active_table_name && !self.loading_phase.is_blocking_grid() {
            return;
        }

        // Flush any dirty DetailCard Markdown editors to the outgoing table before switching away.
        self.flush_detail_card_markdown_editors(window, cx);
        if matches!(self.active_sheet, Some(ActiveSheet::MarkdownFocus(_))) {
            self.close_markdown_focus_modal(window, cx);
        }

        // Preserve current active table in memory cache before switching away.
        self.stash_active_snapshot_into_cache(cx);

        self.cancel_active_edit(window, cx);
        self.close_column_popovers(cx);
        if matches!(
            self.active_sheet,
            Some(ActiveSheet::ExportTable(_) | ActiveSheet::ImportTable(_))
        ) {
            self.active_sheet = None;
        }
        self.table_load_seq = self.table_load_seq.wrapping_add(1);
        let load_seq = self.table_load_seq;

        match &mut self.db {
            DbBackend::Connecting { cache_key, .. } => {
                let _cache_key = cache_key.clone();
                let cached_snap = self.table_cache.get(&table_name).map(|c| c.snapshot.clone());
                #[cfg(not(target_family = "wasm"))]
                let cached_snap = cached_snap.or_else(|| {
                    self.disk_cache
                        .as_ref()
                        .and_then(|c| c.load_table(&_cache_key, &table_name))
                        .map(|raw| raw.into_snapshot())
                });

                if let Some(mut snap) = cached_snap {
                    #[cfg(not(target_family = "wasm"))]
                    let (ref_index, ref_schemas) = hydrate_refs_from_disk_cache(
                        &snap.schema,
                        self.disk_cache.as_ref(),
                        &_cache_key,
                        &mut self.table_cache,
                    );
                    #[cfg(target_family = "wasm")]
                    let (ref_index, ref_schemas) = (RefTableIndex::default(), HashMap::new());
                    if snap.schema.has_formula_columns() {
                        let _ = self.formula.evaluate_snapshot(&mut snap, &ref_index);
                    }
                    self.table_cache.insert(
                        table_name.clone(),
                        CachedTable {
                            snapshot: snap.clone(),
                            dirty: true,
                        },
                    );
                    self.apply_loaded_snapshot(snap, ref_index, ref_schemas, None, cx);
                    self.sync_filter_input_from_active_view(window, cx);
                } else {
                    self.banner = Some(BannerMessage {
                        kind: BannerKind::Info,
                        text: format!(
                            "Table `{table_name}` is not cached locally yet — waiting for PostgreSQL connection."
                        ),
                    });
                }
                cx.notify();
            }
            DbBackend::Ready {
                core, cache_key, ..
            } => {
                let core = core.clone();
                let cache_key = cache_key.clone();

                // Tier 1: Clean in-memory cache hit (including clean referenced tables) -> 0ms switch!
                let clean_hit = self.table_cache.get(&table_name).and_then(|entry| {
                    if entry.dirty {
                        return None;
                    }
                    let mut ref_snaps = HashMap::new();
                    let mut ref_schemas = HashMap::new();
                    for ref_name in entry.snapshot.schema.referenced_tables() {
                        if ref_name == table_name {
                            continue;
                        }
                        let ref_entry = self.table_cache.get(&ref_name)?;
                        if ref_entry.dirty {
                            return None;
                        }
                        ref_schemas.insert(ref_name.clone(), ref_entry.snapshot.schema.clone());
                        ref_snaps.insert(ref_name, ref_entry.snapshot.clone());
                    }
                    Some((
                        entry.snapshot.clone(),
                        RefTableIndex::from_snapshots(&ref_snaps),
                        ref_schemas,
                    ))
                });

                if let Some((mut snap, ref_index, ref_schemas)) = clean_hit {
                    if snap.schema.has_formula_columns() && snap.computed.is_empty() {
                        let _ = self.formula.evaluate_snapshot(&mut snap, &ref_index);
                        self.table_cache.insert(
                            table_name.clone(),
                            CachedTable {
                                snapshot: snap.clone(),
                                dirty: false,
                            },
                        );
                    }
                    self.loading_phase = LoadingPhase::Idle;
                    self.apply_loaded_snapshot(snap, ref_index, ref_schemas, None, cx);
                    self.sync_filter_input_from_active_view(window, cx);
                    if !self.views_by_table.contains_key(&table_name) {
                        self.load_views_for_table(table_name, window, cx);
                    }
                    self.banner = None;
                    self.schedule_disk_flush(None, true, cx);
                    cx.notify();
                    return;
                }

                // Tier 2: Dirty in-memory hit OR lazy disk-cache hit -> 0ms preview + background revalidation.
                let stale_preview = self.table_cache.get(&table_name).map(|c| c.snapshot.clone());
                #[cfg(not(target_family = "wasm"))]
                let stale_preview = stale_preview.or_else(|| {
                    cache_key.as_deref().and_then(|ck| {
                        self.disk_cache
                            .as_ref()
                            .and_then(|c| c.load_table(ck, &table_name))
                            .map(|raw| raw.into_snapshot())
                    })
                });

                let is_preview = if let Some(mut snap) = stale_preview {
                    #[cfg(not(target_family = "wasm"))]
                    let (ref_index, ref_schemas) = if let Some(ck) = cache_key.as_deref() {
                        hydrate_refs_from_disk_cache(
                            &snap.schema,
                            self.disk_cache.as_ref(),
                            ck,
                            &mut self.table_cache,
                        )
                    } else {
                        (RefTableIndex::default(), HashMap::new())
                    };
                    #[cfg(target_family = "wasm")]
                    let (ref_index, ref_schemas) = {
                        let _ = &cache_key;
                        (RefTableIndex::default(), HashMap::new())
                    };
                    if snap.schema.has_formula_columns() {
                        let _ = self.formula.evaluate_snapshot(&mut snap, &ref_index);
                    }
                    self.apply_loaded_snapshot(snap, ref_index, ref_schemas, None, cx);
                    self.loading_phase = LoadingPhase::RefreshingTable {
                        table_name: table_name.clone(),
                    };
                    true
                } else {
                    // Tier 3: Complete cache miss -> blocking table skeleton + spinner until PG responds.
                    let display_name = self
                        .tables
                        .iter()
                        .find(|t| t.name == table_name)
                        .map(|t| t.display_name.clone())
                        .unwrap_or_else(|| table_name.clone());
                    let placeholder = empty_placeholder_snapshot(&table_name, &display_name);
                    self.apply_loaded_snapshot(
                        placeholder,
                        RefTableIndex::default(),
                        HashMap::new(),
                        None,
                        cx,
                    );
                    self.loading_phase = LoadingPhase::LoadingTable {
                        table_name: table_name.clone(),
                    };
                    false
                };

                self.banner = None;
                cx.notify();

                let clean_refs = self.clean_cached_ref_snapshots(&table_name);
                let name = table_name.clone();
                let rx = self.tokio.spawn(async move {
                    core.load_evaluated_snapshot_with_cache(&name, &clean_refs)
                        .await
                });

                cx.spawn_in(window, async move |weak, cx| {
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, window, cx| {
                        let is_current = this.table_load_seq == load_seq;
                        if is_current {
                            this.loading_phase = LoadingPhase::Idle;
                        }
                        match res {
                            Ok(Ok(loaded)) => {
                                this.record_loaded_into_cache(&loaded, is_current, cx);
                                if is_current {
                                    let preserved = is_preview.then(|| this.capture_view_state(cx));
                                    this.apply_loaded_snapshot(
                                        loaded.snapshot,
                                        loaded.ref_index,
                                        loaded.ref_schemas,
                                        preserved,
                                        cx,
                                    );
                                    this.sync_filter_input_from_active_view(window, cx);
                                    this.load_views_for_table(table_name.clone(), window, cx);
                                    this.banner = None;
                                }
                            }
                            Ok(Err(err)) if is_current => {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Error,
                                    text: format!("Failed to load `{table_name}`: {err}"),
                                });
                            }
                            _ => {}
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
        }
    }

    pub fn refresh_current_table(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active = self.active_table_name.clone();
        let target = active.clone();
        let load_seq = self.table_load_seq;
        let preserved = self.capture_view_state(cx);
        match &self.db {
            DbBackend::Ready {
                core,
                kind: BackendKind::Postgres | BackendKind::Sqlite { .. } | BackendKind::Remote,
                ..
            } => {
                let core = core.clone();
                // Manual refresh forces a full re-read of the active table and its referenced tables.
                for entry in self.table_cache.values_mut() {
                    entry.dirty = true;
                }
                self.loading_phase = LoadingPhase::RefreshingTable {
                    table_name: if active.is_empty() {
                        "tables".to_string()
                    } else {
                        active.clone()
                    },
                };
                cx.notify();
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
                    let res = rx.await;
                    let _ = weak.update_in(cx, |this, _window, cx| {
                        let is_current =
                            this.table_load_seq == load_seq && this.active_table_name == target;
                        if is_current {
                            this.loading_phase = LoadingPhase::Idle;
                        }
                        match res {
                            Ok(Ok((tables, loaded))) => {
                                this.tables = tables;
                                this.prune_removed_tables_from_cache();
                                if let Some(loaded) = loaded {
                                    this.record_loaded_into_cache(&loaded, true, cx);
                                    if is_current {
                                        this.apply_loaded_snapshot(
                                            loaded.snapshot,
                                            loaded.ref_index,
                                            loaded.ref_schemas,
                                            Some(preserved),
                                            cx,
                                        );
                                        this.banner = None;
                                    }
                                } else {
                                    if this.tables.is_empty() {
                                        this.apply_empty_tables_state(cx);
                                    }
                                    this.schedule_disk_flush(None, true, cx);
                                }
                                if let Some(settings) = &mut this.settings_page {
                                    settings.notice = Some(
                                        current_locale(cx).settings_refresh_done().to_string(),
                                    );
                                }
                            }
                            Ok(Err(err)) if is_current => {
                                let msg =
                                    current_locale(cx).settings_refresh_failed(&err.to_string());
                                if let Some(settings) = &mut this.settings_page {
                                    settings.notice = Some(msg);
                                } else {
                                    this.banner = Some(BannerMessage {
                                        kind: BannerKind::Error,
                                        text: msg,
                                    });
                                }
                            }
                            _ => {}
                        }
                        cx.notify();
                    });
                })
                .detach();
            }
            DbBackend::Connecting { .. }
            | DbBackend::Ready {
                kind: BackendKind::Demo { .. },
                ..
            } => {
                self.connect_postgres(window, cx);
            }
        }
    }

    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub fn seed_pg_samples(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let Some(core) = self.active_core() else {
            return;
        };
        let active = self.active_table_name.clone();
        let target = active.clone();
        let load_seq = self.table_load_seq;
        self.loading_phase = LoadingPhase::Seeding {
            message: "Seeding sample tables into PostgreSQL...".to_string(),
        };
        cx.notify();

        let rx = self.tokio.spawn(async move {
            let created = core.seed_sample_tables().await?;
            let empty_refs = HashMap::new();
            let tables_fut = core.list_tables();
            let loaded_fut = async {
                if !active.is_empty() {
                    core.load_evaluated_snapshot_with_cache(&active, &empty_refs)
                        .await
                        .ok()
                } else {
                    None
                }
            };
            let (tables_res, loaded) = crate::runtime::join2(tables_fut, loaded_fut).await;
            Ok::<_, CoreError>((created, tables_res?, loaded))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, window, cx| {
                let is_current =
                    this.table_load_seq == load_seq && this.active_table_name == target;
                if is_current {
                    this.loading_phase = LoadingPhase::Idle;
                }
                match res {
                    Ok(Ok((created, tables, loaded))) => {
                        this.tables = tables;
                        for entry in this.table_cache.values_mut() {
                            entry.dirty = true;
                        }
                        this.prune_removed_tables_from_cache();
                        if let Some(loaded) = loaded {
                            this.record_loaded_into_cache(&loaded, true, cx);
                            if is_current {
                                this.apply_loaded_snapshot(
                                    loaded.snapshot,
                                    loaded.ref_index,
                                    loaded.ref_schemas,
                                    None,
                                    cx,
                                );
                            }
                        } else if this.active_table_name.is_empty()
                            && let Some(first) = this.tables.first().map(|t| t.name.clone())
                        {
                            this.select_table(first, window, cx);
                        } else {
                            this.schedule_disk_flush(None, true, cx);
                        }
                        let locale = current_locale(cx);
                        let msg = if created.is_empty() {
                            locale.settings_seed_samples_verified().to_string()
                        } else {
                            locale.settings_seed_samples_created(&created.join(", "))
                        };
                        if let Some(settings) = &mut this.settings_page {
                            settings.notice = Some(msg);
                        } else {
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Info,
                                text: msg,
                            });
                        }
                    }
                    Ok(Err(err)) => {
                        let msg = current_locale(cx).settings_seed_failed(&err.to_string());
                        if let Some(settings) = &mut this.settings_page {
                            settings.notice = Some(msg);
                        } else {
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Error,
                                text: msg,
                            });
                        }
                    }
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    #[cfg_attr(target_family = "wasm", allow(dead_code))]
    pub fn seed_pg_stress_10k(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.guard_writable(cx) {
            return;
        }
        let Some(core) = self.active_core() else {
            self.select_table("inventory_bench_10k".to_string(), window, cx);
            return;
        };
        self.table_load_seq = self.table_load_seq.wrapping_add(1);
        let load_seq = self.table_load_seq;
        self.loading_phase = LoadingPhase::Seeding {
            message: "Seeding 10,000-row 4-level tree table into PostgreSQL...".to_string(),
        };
        self.banner = Some(BannerMessage {
            kind: BannerKind::Info,
            text: "Seeding 10,000-row 4-level tree table into PostgreSQL...".to_string(),
        });
        cx.notify();

        let rx = self.tokio.spawn(async move {
            let inserted = core.seed_stress_table("inventory_bench_10k", 10_000).await?;
            let empty_refs = HashMap::new();
            let (tables_res, loaded_res) = crate::runtime::join2(
                core.list_tables(),
                core.load_evaluated_snapshot_with_cache("inventory_bench_10k", &empty_refs),
            )
            .await;
            Ok::<_, CoreError>((inserted, tables_res?, loaded_res?))
        });

        cx.spawn_in(window, async move |weak, cx| {
            let res = rx.await;
            let _ = weak.update_in(cx, |this, _window, cx| {
                let is_current = this.table_load_seq == load_seq;
                if is_current {
                    this.loading_phase = LoadingPhase::Idle;
                }
                match res {
                    Ok(Ok((inserted, tables, loaded))) => {
                        this.tables = tables;
                        this.record_loaded_into_cache(&loaded, true, cx);
                        if is_current {
                            this.apply_loaded_snapshot(
                                loaded.snapshot,
                                loaded.ref_index,
                                loaded.ref_schemas,
                                None,
                                cx,
                            );
                            let locale = current_locale(cx);
                            let msg = if inserted == 0 {
                                locale.settings_seed_10k_loaded().to_string()
                            } else {
                                locale.settings_seed_10k_created(inserted)
                            };
                            if let Some(settings) = &mut this.settings_page {
                                settings.notice = Some(msg);
                            } else {
                                this.banner = Some(BannerMessage {
                                    kind: BannerKind::Info,
                                    text: msg,
                                });
                            }
                        }
                    }
                    Ok(Err(err)) if is_current => {
                        let msg = current_locale(cx).settings_seed_failed(&err.to_string());
                        if let Some(settings) = &mut this.settings_page {
                            settings.notice = Some(msg);
                        } else {
                            this.banner = Some(BannerMessage {
                                kind: BannerKind::Error,
                                text: msg,
                            });
                        }
                    }
                    _ => {}
                }
                cx.notify();
            });
        })
        .detach();
    }
}
