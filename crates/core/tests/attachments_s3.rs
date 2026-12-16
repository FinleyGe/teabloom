use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use bytes::Bytes;
use teabloom_core::{
    AttachmentCache, AttachmentItem, CellValue, ColType, ColumnOptions, ColumnUpdatePatch,
    CoreService, DataFileFormat, ExportOptions, ExportScope, FilterCombinator, FilterGroup,
    FilterOp, FilterRule, FormulaEngine, InMemoryStore, MAX_ATTACHMENT_BYTES,
    MAX_ATTACHMENTS_PER_CELL, NewColumnDef, NewTableDef, ObjectStore, StorageConfig,
    build_attachment_object_key, compute_sha256_hex, download_attachment_bytes,
    evaluate_filter_group, export_snapshot_to_bytes, is_previewable_image_mime,
    sanitize_attachment_filename, storage_cache_namespace_key, upload_attachment_bytes,
    validate_attachments, validate_storage_endpoint,
};

#[cfg(feature = "s3")]
use teabloom_core::S3ObjectStore;

#[cfg(feature = "s3")]
type MockS3Store = Arc<Mutex<HashMap<String, (String, Vec<u8>)>>>;
#[cfg(feature = "s3")]
type MockS3Requests = Arc<Mutex<Vec<(String, String, String)>>>;

#[cfg(feature = "s3")]
async fn spawn_mock_s3_server(tamper_on_get: bool) -> (String, MockS3Store, MockS3Requests) {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let store: MockS3Store = Arc::new(Mutex::new(HashMap::new()));
    let recorded_requests: MockS3Requests = Arc::new(Mutex::new(Vec::new()));

    let store_bg = Arc::clone(&store);
    let reqs_bg = Arc::clone(&recorded_requests);

    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let store_conn = Arc::clone(&store_bg);
            let reqs_conn = Arc::clone(&reqs_bg);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                let header_end;
                loop {
                    let n = match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        header_end = pos + 4;
                        break;
                    }
                }

                let header_str = String::from_utf8_lossy(&buf[..header_end]).to_string();
                let mut lines = header_str.split("\r\n");
                let req_line = lines.next().unwrap_or("");
                let mut parts = req_line.split_whitespace();
                let method = parts.next().unwrap_or("").to_string();
                let path = parts.next().unwrap_or("/").to_string();

                let mut content_len: usize = 0;
                let mut content_type = "application/octet-stream".to_string();
                let mut auth_header = String::new();
                let mut has_amz_date = false;
                let mut has_amz_sha = false;
                for line in lines {
                    if let Some((k, v)) = line.split_once(':') {
                        let kl = k.trim().to_ascii_lowercase();
                        let val = v.trim();
                        match kl.as_str() {
                            "content-length" => content_len = val.parse().unwrap_or(0),
                            "content-type" => content_type = val.to_string(),
                            "authorization" => auth_header = val.to_string(),
                            "x-amz-date" => has_amz_date = !val.is_empty(),
                            "x-amz-content-sha256" => has_amz_sha = val.len() == 64,
                            _ => {}
                        }
                    }
                }

                while buf.len() < header_end + content_len {
                    let n = match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                }
                let body = buf[header_end..buf.len().min(header_end + content_len)].to_vec();

                reqs_conn
                    .lock()
                    .unwrap()
                    .push((method.clone(), path.clone(), auth_header.clone()));

                let sig_valid = auth_header.starts_with("AWS4-HMAC-SHA256 Credential=")
                    && auth_header.contains("SignedHeaders=")
                    && auth_header.contains("Signature=")
                    && has_amz_date
                    && has_amz_sha;

                if !sig_valid {
                    let resp = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                    let _ = socket.write_all(resp.as_bytes()).await;
                    return;
                }

                match method.as_str() {
                    "HEAD" => {
                        let status = if path == "/test-bucket" {
                            "200 OK"
                        } else {
                            "404 Not Found"
                        };
                        let resp = format!(
                            "HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    }
                    "PUT" => {
                        store_conn
                            .lock()
                            .unwrap()
                            .insert(path.clone(), (content_type, body));
                        let resp = "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(resp.as_bytes()).await;
                    }
                    "GET" => {
                        let found = store_conn.lock().unwrap().get(&path).cloned();
                        if let Some((ct, mut data)) = found {
                            if tamper_on_get && !data.is_empty() {
                                data[0] ^= 0xFF;
                            }
                            let head = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                data.len()
                            );
                            let _ = socket.write_all(head.as_bytes()).await;
                            let _ = socket.write_all(&data).await;
                        } else {
                            let resp = "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                            let _ = socket.write_all(resp.as_bytes()).await;
                        }
                    }
                    "DELETE" => {
                        store_conn.lock().unwrap().remove(&path);
                        let resp = "HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(resp.as_bytes()).await;
                    }
                    _ => {
                        let resp = "HTTP/1.1 405 Method Not Allowed\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                        let _ = socket.write_all(resp.as_bytes()).await;
                    }
                }
            });
        }
    });

    (format!("http://{addr}"), store, recorded_requests)
}

#[cfg(feature = "s3")]
#[tokio::test]
async fn s3_mock_sigv4_head_put_get_delete_and_sha256_verification() {
    let (endpoint, _objects, reqs) = spawn_mock_s3_server(false).await;
    let cfg = StorageConfig {
        endpoint: endpoint.clone(),
        region: "us-east-1".to_string(),
        bucket: "test-bucket".to_string(),
        prefix: Some("workspace-a".to_string()),
        access_key_id: "TESTAK123456".to_string(),
        secret_access_key: "TESTSECRETKEY7890".to_string(),
        path_style: true,
    };

    let s3 = S3ObjectStore::new(cfg.clone()).expect("build s3 client");
    s3.head_bucket().await.expect("head_bucket should succeed");

    // Minimal valid 4x4 PNG header bytes
    let mut png_bytes = vec![
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13, b'I', b'H', b'D', b'R',
    ];
    png_bytes.extend_from_slice(&4u32.to_be_bytes());
    png_bytes.extend_from_slice(&4u32.to_be_bytes());
    png_bytes.extend_from_slice(&[8, 2, 0, 0, 0]);

    let cache_dir = std::env::temp_dir().join(format!(
        "teabloom-s3-roundtrip-cache-{}",
        std::process::id()
    ));
    let cache = AttachmentCache::new(cache_dir.clone());
    let ns_key = storage_cache_namespace_key(&cfg.endpoint, &cfg.bucket);

    let item = upload_attachment_bytes(
        &s3,
        cfg.prefix.as_deref(),
        "assets",
        "../../evil/tea_photo.png",
        Bytes::from(png_bytes.clone()),
        Some((&cache, &ns_key)),
    )
    .await
    .expect("upload should succeed");

    assert_eq!(item.filename, "tea_photo.png");
    assert_eq!(item.content_type, "image/png");
    assert_eq!(item.width, Some(4));
    assert_eq!(item.height, Some(4));
    assert!(item.is_previewable_image());
    assert!(item.key.starts_with("workspace-a/attachments/assets/"));

    // Download without cache (forces GET from mock S3 + SHA-256 verification)
    let downloaded = download_attachment_bytes(&s3, &item, None)
        .await
        .expect("download should pass sha256 verification");
    assert_eq!(downloaded.as_ref(), png_bytes.as_slice());

    // DeleteObject round-trip
    s3.delete_object(&item.key)
        .await
        .expect("delete should succeed");
    assert!(s3.get_object(&item.key).await.is_err());

    // Verify SigV4 Authorization headers were sent on every request
    let recorded = reqs.lock().unwrap();
    assert!(recorded.len() >= 4);
    for (_method, _path, auth) in recorded.iter() {
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=TESTAK123456/"));
    }

    let _ = std::fs::remove_dir_all(&cache_dir);
}

#[cfg(feature = "s3")]
#[tokio::test]
async fn s3_download_rejects_tampered_bytes_via_sha256_check() {
    let (endpoint, _objects, _reqs) = spawn_mock_s3_server(true).await;
    let cfg = StorageConfig {
        endpoint,
        region: "us-east-1".to_string(),
        bucket: "test-bucket".to_string(),
        prefix: None,
        access_key_id: "AK".to_string(),
        secret_access_key: "SK".to_string(),
        path_style: true,
    };
    let s3 = S3ObjectStore::new(cfg).unwrap();
    let item = upload_attachment_bytes(
        &s3,
        None,
        "docs",
        "spec.pdf",
        Bytes::from_static(b"%PDF-1.7 test payload"),
        None,
    )
    .await
    .unwrap();
    assert!(!item.is_previewable_image());

    let err = download_attachment_bytes(&s3, &item, None)
        .await
        .expect_err("tampered download must fail SHA-256 check");
    assert!(err.to_string().contains("SHA-256"));
}

#[tokio::test]
async fn attachment_column_lifecycle_filter_sort_formula_rollback_and_limits() {
    // Security guardrails
    assert!(validate_storage_endpoint("http://example.com:9000").is_err());
    assert!(validate_storage_endpoint("https://s3.example.com").is_ok());
    assert!(validate_storage_endpoint("http://127.0.0.1:9000").is_ok());
    assert_eq!(sanitize_attachment_filename("../a/b/c.svg"), "c.svg");
    assert!(!is_previewable_image_mime("image/svg+xml"));
    assert!(is_previewable_image_mime("image/webp"));

    let make_item = |name: &str, mime: &str, size: u64| -> AttachmentItem {
        let sha = compute_sha256_hex(name.as_bytes());
        let key = build_attachment_object_key(None, "items", &sha, name).unwrap();
        AttachmentItem {
            id: format!("att_{name}"),
            key,
            filename: sanitize_attachment_filename(name),
            content_type: mime.to_string(),
            size_bytes: size,
            sha256: sha,
            width: None,
            height: None,
            uploaded_at: "2026-12-16T10:00:00Z".to_string(),
        }
    };

    // 25 MiB limit & empty file rejection & 20-item limit
    assert!(make_item("empty.bin", "application/octet-stream", 0).validate("files").is_err());
    assert!(
        make_item("huge.bin", "application/octet-stream", MAX_ATTACHMENT_BYTES + 1)
            .validate("files")
            .is_err()
    );
    let twenty_one: Vec<AttachmentItem> = (0..=MAX_ATTACHMENTS_PER_CELL)
        .map(|i| make_item(&format!("f{i}.png"), "image/png", 1024))
        .collect();
    assert!(validate_attachments("files", &twenty_one).is_err());

    // InMemoryStore + CoreService full lifecycle
    let store = InMemoryStore::new();
    let core = CoreService::from_store(store, FormulaEngine::new());

    let schema = core
        .create_table(&NewTableDef {
            name: "items".to_string(),
            display_name: "Items".to_string(),
            primary_column_name: Some("title".to_string()),
            tree_enabled: true,
            columns: vec![
                NewColumnDef {
                    name: "title".to_string(),
                    display_name: "Title".to_string(),
                    col_type: ColType::Text,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 200.0,
                },
                NewColumnDef {
                    name: "files".to_string(),
                    display_name: "Files".to_string(),
                    col_type: ColType::Attachment,
                    is_formula: false,
                    formula_expr: None,
                    options: ColumnOptions::default(),
                    width_px: 220.0,
                },
            ],
        })
        .await
        .expect("create table with attachment column");

    // Add formula reading attachment metadata array (read-only)
    core.upsert_formula_column(
        "items",
        "file_summary",
        "File Summary",
        "Array.isArray(row.files) ? row.files.length + ':' + (row.files[0]?.filename ?? '') : '0'",
        None,
    )
    .await
    .expect("add formula over attachment column");

    let img_a = make_item("alpha.png", "image/png", 2048);
    let svg_b = make_item("vector.svg", "image/svg+xml", 512);
    assert!(img_a.is_previewable_image());
    assert!(!svg_b.is_previewable_image());

    let row1 = core
        .create_row_with_schema(
            &schema,
            &BTreeMap::from([
                ("title".to_string(), CellValue::Text("One".to_string())),
                ("files".to_string(), CellValue::Attachments(vec![img_a.clone()])),
            ]),
            None,
            1000.0,
        )
        .await
        .expect("insert row1");

    let row2 = core
        .create_row_with_schema(
            &schema,
            &BTreeMap::from([
                ("title".to_string(), CellValue::Text("Two".to_string())),
                (
                    "files".to_string(),
                    CellValue::Attachments(vec![img_a.clone(), svg_b.clone()]),
                ),
            ]),
            None,
            2000.0,
        )
        .await
        .expect("insert row2");

    let _row3 = core
        .create_row_with_schema(
            &schema,
            &BTreeMap::from([("title".to_string(), CellValue::Text("Empty".to_string()))]),
            None,
            3000.0,
        )
        .await
        .expect("insert row3");

    // Update row1 to remove attachment, then rollback via audit history!
    core.update_row(
        &schema,
        row1.id,
        &BTreeMap::from([("files".to_string(), CellValue::Attachments(Vec::new()))]),
        row1.row_version,
    )
    .await
    .expect("clear row1 files");

    let history = core
        .list_row_history("items", row1.id, 10, 0)
        .await
        .expect("list row history");
    let update_entry = history
        .iter()
        .find(|e| e.op.eq_ignore_ascii_case("update"))
        .expect("update audit entry");
    core.rollback_row_to_audit(update_entry.id, Some("test rollback"))
        .await
        .expect("rollback should restore attachment metadata");

    // Verify formula evaluation + MCP query_rows
    let queried = core
        .query_rows("items", None, None, 10, 0, true)
        .await
        .expect("query_rows");
    assert_eq!(queried.rows.len(), 3);
    let r1 = queried.rows.iter().find(|r| r.id == row1.id).unwrap();
    assert_eq!(r1.values.get("file_summary"), Some(&serde_json::json!("1:alpha.png")));
    let r2 = queried.rows.iter().find(|r| r.id == row2.id).unwrap();
    assert_eq!(r2.values.get("file_summary"), Some(&serde_json::json!("2:alpha.png")));

    // Structured filter: IsEmpty / IsNotEmpty / Contains
    let snap = core.load_table_snapshot("items").await.unwrap();
    let f_contains = FilterGroup {
        combinator: FilterCombinator::And,
        rules: vec![FilterRule {
            column: "files".to_string(),
            op: FilterOp::Contains,
            value: Some(serde_json::json!("VECTOR.SVG")),
            value_end: None,
        }],
    };
    let f_empty = FilterGroup {
        combinator: FilterCombinator::And,
        rules: vec![FilterRule {
            column: "files".to_string(),
            op: FilterOp::IsEmpty,
            value: None,
            value_end: None,
        }],
    };
    let contains_hits: Vec<_> = snap
        .rows
        .keys()
        .filter(|id| evaluate_filter_group(&snap, **id, &f_contains))
        .copied()
        .collect();
    assert_eq!(contains_hits, vec![row2.id]);
    let empty_count = snap
        .rows
        .keys()
        .filter(|id| evaluate_filter_group(&snap, **id, &f_empty))
        .count();
    assert_eq!(empty_count, 1);

    // Sorting: count first, then first filename
    assert!(
        CellValue::Attachments(vec![img_a.clone()])
            .cmp_value(&CellValue::Attachments(vec![img_a.clone(), svg_b.clone()]))
            .is_lt()
    );

    // CSV export outputs filename list
    let csv = export_snapshot_to_bytes(
        &snap,
        &ExportOptions {
            format: DataFileFormat::Csv,
            scope: ExportScope::AllRows,
            include_formulas: false,
            include_hierarchy: false,
            exclude_hidden_columns: false,
            visible_columns: Vec::new(),
            utf8_bom: false,
        },
    )
    .expect("csv export");
    let csv_str = String::from_utf8(csv.bytes).unwrap();
    assert!(csv_str.contains("alpha.png, vector.svg"));

    // Column type conversion: Attachment -> Integer rejected; Attachment -> Text allowed
    assert!(
        core.update_column(
            "items",
            "files",
            &ColumnUpdatePatch {
                col_type: Some(ColType::Integer),
                ..Default::default()
            },
        )
        .await
        .is_err()
    );
    core.update_column(
        "items",
        "files",
        &ColumnUpdatePatch {
            col_type: Some(ColType::Text),
            ..Default::default()
        },
    )
    .await
    .expect("attachment -> text conversion should succeed");
}
