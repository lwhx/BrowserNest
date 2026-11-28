//! BrowserNest 性能专项基准测试（优化前后对比使用完全一致的数据集与测量口径）
//!
//! 运行方式：
//! `cargo run --release --manifest-path crates/core/Cargo.toml --example perf_bench`

use browsernest_core::db::Database;
use browsernest_core::storage::{
    inspect_volume_for_path, StorageLocator, VerifiedStorage, LOCATOR_SCHEMA_VERSION,
    ROOT_MARKER_FILE,
};
use browsernest_core::CoreManager;
use serde_json::json;
use std::fs;
use std::path::Path;
use std::time::Instant;
use uuid::Uuid;

fn make_storage(app_data: &Path, data_root: &Path, install_id: &str) -> VerifiedStorage {
    fs::create_dir_all(app_data).unwrap();
    fs::create_dir_all(data_root.join("profiles")).unwrap();
    fs::create_dir_all(data_root.join("trash")).unwrap();
    fs::create_dir_all(data_root.join("backups")).unwrap();
    let marker = json!({
        "schema_version": LOCATOR_SCHEMA_VERSION,
        "installation_id": install_id,
        "created_at": chrono::Utc::now().to_rfc3339(),
    });
    fs::write(
        data_root.join(ROOT_MARKER_FILE),
        serde_json::to_string_pretty(&marker).unwrap(),
    )
    .unwrap();
    let vol = inspect_volume_for_path(data_root).unwrap();
    let locator = StorageLocator {
        schema_version: LOCATOR_SCHEMA_VERSION,
        installation_id: install_id.to_string(),
        data_root: data_root.to_string_lossy().to_string(),
        volume_guid: vol.volume_guid,
        volume_serial: vol.volume_serial,
    };
    VerifiedStorage {
        app_data_dir: app_data.to_path_buf(),
        locator,
        data_root: data_root.to_path_buf(),
    }
}

/// 快速填充 N 个模拟环境（每环境含 `tags_per_profile` 个账号标签，可选写入模拟嵌套目录文件树）
fn seed_profiles(
    storage: &VerifiedStorage,
    count: usize,
    tags_per_profile: usize,
    files_per_profile: usize,
) -> Vec<String> {
    let db = Database::open(&storage.db_path()).unwrap();
    let now = chrono::Utc::now().to_rfc3339();
    let mut ids = Vec::with_capacity(count);
    let mut conn = db.connect().unwrap();
    let tx = conn.transaction().unwrap();
    for i in 0..count {
        let id = Uuid::new_v4().hyphenated().to_string();
        let name = format!("矩阵环境-{i:04}");
        let name_key = browsernest_core::validation::normalize_search_text(&name);
        let notes = format!("模拟业务备注-{i:04}-全角ＡＢＣ");
        let search_notes_key = browsernest_core::validation::normalize_search_text(&notes);
        tx.execute(
            "INSERT INTO profiles (id, name, name_key, notes, search_notes_key, default_url, theme_color, locked, pinned, lifecycle, created_at, updated_at, last_opened_at)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, '#E11D48', ?6, ?7, 'active', ?8, ?8, ?8)",
            rusqlite::params![
                id,
                name,
                name_key,
                notes,
                search_notes_key,
                if i % 10 == 0 { 1 } else { 0 },
                if i % 25 == 0 { 1 } else { 0 },
                now
            ],
        )
        .unwrap();
        for t in 0..tags_per_profile {
            let platform = match t % 4 {
                0 => "小红书",
                1 => "抖音",
                2 => "视频号",
                _ => "快手",
            };
            let label = format!("{platform}-{i:04}-{t:02}");
            let label_key = label.to_lowercase();
            tx.execute(
                "INSERT INTO profile_accounts (profile_id, label, label_key, created_at) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![id, label, label_key, now],
            )
            .unwrap();
        }
        ids.push(id);
    }
    tx.commit().unwrap();
    drop(conn);

    // 写入模拟磁盘目录（必须有 Default/Preferences 才能通过 CoreManager 绑定校验）
    let payload = vec![b'x'; 2048];
    for id in &ids {
        let ud = storage.profile_user_data_dir(id);
        let def = ud.join("Default");
        fs::create_dir_all(&def).unwrap();
        fs::write(def.join("Preferences"), br#"{"profile":{"name":"bench"}}"#).unwrap();
        if files_per_profile > 0 {
            let sub = def.join("IndexedDB").join("bucket_0");
            fs::create_dir_all(&sub).unwrap();
            for f in 0..files_per_profile {
                fs::write(sub.join(format!("blob_{f:02}.dat")), &payload).unwrap();
            }
        }
    }
    ids
}

fn percentile_ms(samples: &mut [f64], pct: f64) -> f64 {
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let idx = ((samples.len() as f64 - 1.0) * pct).round() as usize;
    samples[idx.min(samples.len() - 1)]
}

fn measure<F: FnMut()>(runs: usize, mut f: F) -> (f64, f64) {
    let mut ms = Vec::with_capacity(runs);
    for _ in 0..runs {
        let t0 = Instant::now();
        f();
        ms.push(t0.elapsed().as_secs_f64() * 1000.0);
    }
    (percentile_ms(&mut ms, 0.50), percentile_ms(&mut ms, 0.95))
}

fn main() {
    println!("=== BrowserNest 性能基准测试 ===");

    // 场景 A：100 环境（每环境 30 个模拟文件 + 20 个账号标签）测首次列表加载与普通刷新
    let base_a = std::env::temp_dir().join(format!("bn-bench-a-{}", Uuid::new_v4()));
    let st_a = make_storage(&base_a.join("app"), &base_a.join("root"), "bench-a");
    let _ids_a = seed_profiles(&st_a, 100, 20, 30);

    let mut first_load_samples = Vec::new();
    for _ in 0..5 {
        // 清理持久化体积缓存，确保每次均为真实冷启动首次列表加载
        let _ = fs::remove_file(st_a.app_data_dir.join("disk-usage-cache.json"));
        let mgr = CoreManager::new(st_a.clone()).unwrap();
        let t0 = Instant::now();
        let list = mgr.list_profiles_with_options(false).unwrap();
        let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(list.len(), 100);
        first_load_samples.push(elapsed);
        mgr.shutdown_background_services();
    }
    let first_p50 = percentile_ms(&mut first_load_samples, 0.50);
    let first_p95 = percentile_ms(&mut first_load_samples, 0.95);
    println!("100 环境首次列表加载: P50={first_p50:.2} ms, P95={first_p95:.2} ms");

    let mgr_a = CoreManager::new(st_a.clone()).unwrap();
    let _ = mgr_a.list_profiles_with_options(false).unwrap(); // 预热
    let (ref_p50, ref_p95) = measure(15, || {
        let list = mgr_a.list_profiles_with_options(false).unwrap();
        assert_eq!(list.len(), 100);
    });
    println!("100 环境普通列表刷新: P50={ref_p50:.2} ms, P95={ref_p95:.2} ms");

    let (page100_p50, page100_p95) = measure(15, || {
        let page = mgr_a
            .list_cli_profiles_filtered(Some(2), Some(20), Some("小红书"))
            .unwrap();
        assert_eq!(page.len(), 20);
    });
    println!("100 环境分页+搜索查询: P50={page100_p50:.2} ms, P95={page100_p95:.2} ms");
    mgr_a.shutdown_background_services();
    drop(mgr_a);
    let _ = fs::remove_dir_all(&base_a);

    // 场景 B：500 环境（每环境 20 个账号标签）
    let base_b = std::env::temp_dir().join(format!("bn-bench-b-{}", Uuid::new_v4()));
    let st_b = make_storage(&base_b.join("app"), &base_b.join("root"), "bench-b");
    let _ids_b = seed_profiles(&st_b, 500, 20, 4);
    let mgr_b = CoreManager::new(st_b.clone()).unwrap();
    let _ = mgr_b.list_profiles_with_options(false).unwrap(); // 预热 RuntimeMonitor 共享快照
    let (page500_p50, page500_p95) = measure(15, || {
        let page = mgr_b
            .list_cli_profiles_filtered(Some(2), Some(50), Some("小红书"))
            .unwrap();
        assert_eq!(page.len(), 50);
    });
    println!("500 环境分页+搜索查询: P50={page500_p50:.2} ms, P95={page500_p95:.2} ms");
    mgr_b.shutdown_background_services();
    drop(mgr_b);
    let _ = fs::remove_dir_all(&base_b);

    // 场景 C：2000 环境（每环境 20 个账号标签 = 40,000 标签行）
    let base_c = std::env::temp_dir().join(format!("bn-bench-c-{}", Uuid::new_v4()));
    let st_c = make_storage(&base_c.join("app"), &base_c.join("root"), "bench-c");
    let ids_c = seed_profiles(&st_c, 2000, 20, 0);
    let mgr_c = CoreManager::new(st_c.clone()).unwrap();

    let t_first2k = Instant::now();
    let list2k = mgr_c.list_profiles_with_options(false).unwrap();
    let first2k_ms = t_first2k.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(list2k.len(), 2000);
    println!("2000 环境首次列表加载: {first2k_ms:.2} ms");

    let enum_before_queries = mgr_c.runtime_monitor_metrics().total_enumerations;

    let (ref2k_p50, ref2k_p95) = measure(10, || {
        let list = mgr_c.list_profiles_with_options(false).unwrap();
        assert_eq!(list.len(), 2000);
    });
    println!("2000 环境普通列表刷新: P50={ref2k_p50:.2} ms, P95={ref2k_p95:.2} ms");

    let (page2k_p50, page2k_p95) = measure(15, || {
        let page = mgr_c
            .list_cli_profiles_filtered(Some(5), Some(50), Some("小红书"))
            .unwrap();
        assert_eq!(page.len(), 50);
    });
    println!("2000 环境分页+搜索查询: P50={page2k_p50:.2} ms, P95={page2k_p95:.2} ms");

    // 游标翻页（无 OFFSET）对比
    let seed_page = mgr_c
        .list_cli_profiles_page(None, Some(50), None, Some("小红书"), true)
        .unwrap();
    let cur_str = seed_page.next_cursor.clone().unwrap();
    let (cur2k_p50, cur2k_p95) = measure(15, || {
        let page = mgr_c
            .list_cli_profiles_page(None, Some(50), Some(&cur_str), Some("小红书"), false)
            .unwrap();
        assert_eq!(page.items.len(), 50);
    });
    println!("2000 环境游标分页+搜索查询: P50={cur2k_p50:.2} ms, P95={cur2k_p95:.2} ms");

    let target_id = &ids_c[1000];
    let (status_p50, status_p95) = measure(15, || {
        let s = mgr_c.get_profile_status(target_id).unwrap();
        assert_eq!(s.id, *target_id);
    });
    println!("2000 环境 CLI status 查询: P50={status_p50:.2} ms, P95={status_p95:.2} ms");

    let (active_p50, active_p95) = measure(15, || {
        let a = mgr_c.get_active_profile().unwrap();
        assert_eq!(a["ok"], json!(true));
    });
    println!("2000 环境 CLI active 查询: P50={active_p50:.2} ms, P95={active_p95:.2} ms");

    let enum_after_queries = mgr_c.runtime_monitor_metrics().total_enumerations;
    println!(
        "2000 环境连续 70 次查询期间 Windows 进程枚举增量: {} 次（优化前需 >=70 次）",
        enum_after_queries.saturating_sub(enum_before_queries)
    );

    // 验证静态空闲 7 秒内的监控枚举频率（全部停止状态应为 ~6s 周期，仅 1~2 次）
    let idle_before = mgr_c.runtime_monitor_metrics().total_enumerations;
    std::thread::sleep(std::time::Duration::from_secs(7));
    let idle_after = mgr_c.runtime_monitor_metrics().total_enumerations;
    println!(
        "静态空闲 7 秒内 RuntimeMonitor 进程枚举次数: {} 次（托盘模式 20s/次，桌面可见空闲 6s/次）",
        idle_after.saturating_sub(idle_before)
    );

    mgr_c.shutdown_background_services();
    drop(mgr_c);
    let _ = fs::remove_dir_all(&base_c);
}
