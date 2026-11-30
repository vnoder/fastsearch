use std::env;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Instant;

use fastsearch::index::{PagedParentFrns, SearchQuery, VolumeIndex};
use fastsearch::ntfs_sync::{LoadMode, open_or_build_index, sync_usn_with_handle};
use fastsearch::win32_ntfs::{NTFS_ROOT_INDEX, VolumeHandle, VolumeKind};

fn print_usage() {
    println!("fastsearch - Rust NTFS MFT + USN Journal 索引与检索速度验证工具\n");
    println!("用法:");
    println!("  fastsearch <盘符> [选项]");
    println!("  fastsearch --bench-synthetic [文件数量]\n");
    println!("选项:");
    println!("  --query <关键词>       执行单次检索并打印耗时与前 N 条结果");
    println!("  --limit <N>            最多显示的结果条数 (默认: 20)");
    println!("  --bench                运行多组检索基准测试 (全内存多线程检索耗时)");
    println!("  --snapshot <文件路径>   加载/保存索引快照以验证 USN 增量断点恢复速度");
    println!("  --offline              离线只读模式：释放 FRN 映射表并执行 shrink_to_fit()");
    println!("  --watch                开启后台 USN 实时增量监听并进入交互查询");
    println!("  --bench-synthetic [N]  离线模拟 N 条 MFT 记录并测试建库/压缩/检索速度 (默认 1000000)");
}

fn print_memory_stats(index: &VolumeIndex) {
    let mem = index.memory_stats();
    println!(
        "索引规模: 存活 {} 条 (总槽位 {}, 已删除 {}, 废字节 {:.2} MB), 内存占用约 {:.2} MB (Entries {:.2} MB + Name {:.2} MB + FRN Map {:.2} MB)",
        mem.alive_entries,
        mem.total_slots,
        mem.dead_entries,
        mem.dead_name_bytes as f64 / (1024.0 * 1024.0),
        mem.total_bytes() as f64 / (1024.0 * 1024.0),
        mem.entries_bytes as f64 / (1024.0 * 1024.0),
        mem.name_arena_bytes as f64 / (1024.0 * 1024.0),
        mem.frn_map_bytes as f64 / (1024.0 * 1024.0),
    );
}

fn run_search_once(index: &VolumeIndex, raw_query: &str, limit: usize) {
    let mut q = SearchQuery::new(raw_query);
    q.limit = limit;
    let res = index.search(&q);
    println!(
        "查询 {:?} (match_path={}): 命中 {} 条, 耗时 {:.3} ms ({} us)",
        raw_query,
        q.match_path,
        res.total_matches,
        res.elapsed_us as f64 / 1000.0,
        res.elapsed_us
    );
    for hit in &res.hits {
        let tag = if hit.is_dir { "[DIR ]" } else { "[FILE]" };
        println!("  {tag} {}", hit.full_path);
    }
}

fn run_search_benchmarks(index: &VolumeIndex, queries: &[&str], limit: usize) {
    println!("\n--- 检索速度基准测试 (纯内存多线程全量匹配) ---");
    for &raw in queries {
        let mut q = SearchQuery::new(raw);
        q.limit = limit;
        let res = index.search(&q);
        println!(
            "  query={:<28} | path={:<5} | matches={:<8} | {:.3} ms ({} us)",
            format!("{raw:?}"),
            q.match_path,
            res.total_matches,
            res.elapsed_us as f64 / 1000.0,
            res.elapsed_us
        );
    }
}

fn run_synthetic_benchmark(count: usize) {
    println!("=== 离线合成 MFT + USN 索引/检索基准测试 (优化版, N = {count}) ===");
    let start = Instant::now();
    let mut index = VolumeIndex::with_capacity('D', count);
    let mut parent_frns = PagedParentFrns::new();

    let dir_count = (count / 100).max(10).min(10_000);
    let mut name_buf = String::with_capacity(64);
    for i in 0..count {
        let frn = (i as u64) + 100;
        let is_dir = i < dir_count;
        let parent_frn = if i < 10 {
            NTFS_ROOT_INDEX
        } else if is_dir {
            100 + (i as u64 % 10)
        } else {
            100 + (i as u64 % dir_count as u64)
        };
        name_buf.clear();
        if is_dir {
            use std::fmt::Write as _;
            let _ = write!(name_buf, "module_dir_{i:05}");
        } else {
            let ext = match i % 5 {
                0 => "rs",
                1 => "toml",
                2 => "json",
                3 => "log",
                _ => "txt",
            };
            use std::fmt::Write as _;
            let _ = write!(name_buf, "fast_search_item_{i:07}.{ext}");
        }
        index.push_mft_entry_with_parent_buf(frn, parent_frn, &name_buf, is_dir, &mut parent_frns);
    }
    let build_ms = start.elapsed().as_secs_f64() * 1000.0;

    let resolve_start = Instant::now();
    index.resolve_parents(parent_frns);
    let resolve_ms = resolve_start.elapsed().as_secs_f64() * 1000.0;

    index.shrink_to_fit();

    println!(
        "合成 MFT 入库: {:.2} ms ({:.0} 条/秒), Parent 解析: {:.2} ms",
        build_ms,
        count as f64 / (build_ms / 1000.0),
        resolve_ms
    );
    print_memory_stats(&index);

    // Simulate 10,000 USN incremental updates on files (FRNs >= 20,000 so dirs remain intact).
    let usn_start = Instant::now();
    for i in 0..4_000u64 {
        index.upsert(
            (count as u64) + 10_000 + i,
            105,
            &format!("new_usn_file_{i}.rs"),
            false,
        );
    }
    for i in 0..3_000u64 {
        index.upsert(20_000 + i, 105, &format!("renamed_item_{i}.toml"), false);
    }
    for i in 3_000..6_000u64 {
        index.remove_by_frn(20_000 + i);
    }
    let usn_ms = usn_start.elapsed().as_secs_f64() * 1000.0;
    println!("模拟 10,000 条 USN 增量变更耗时: {:.2} ms", usn_ms);

    run_search_benchmarks(
        &index,
        &[
            ".rs",
            "item_05",
            "new_usn_file",
            "renamed .toml",
            "module_dir_00005\\fast_search",
            "module_dir_00005\\ .rs",
            "unlikely_match_xyz",
        ],
        10,
    );

    // Demonstrate compact() + shrink_to_fit() + offline mode.
    let compact_start = Instant::now();
    index.compact();
    index.shrink_to_fit();
    let compact_ms = compact_start.elapsed().as_secs_f64() * 1000.0;
    println!("\n执行 compact() + shrink_to_fit() 耗时: {:.2} ms", compact_ms);
    print_memory_stats(&index);

    index.release_frn_map();
    println!("离线只读模式 (release_frn_map 后):");
    print_memory_stats(&index);
}

fn interactive_loop(shared_index: Arc<RwLock<VolumeIndex>>, limit: usize) {
    println!("\n进入交互检索模式 (输入关键词搜索, `:stats` 查看索引状态, `:compact` 整理碎片, `:q` 退出):");
    let stdin = io::stdin();
    let mut line = String::new();
    loop {
        print!("> ");
        let _ = io::stdout().flush();
        line.clear();
        if stdin.lock().read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let cmd = line.trim();
        if cmd.is_empty() {
            continue;
        }
        if cmd == ":q" || cmd == "exit" || cmd == "quit" {
            break;
        }
        if cmd == ":stats" {
            let guard = shared_index.read().unwrap();
            print_memory_stats(&guard);
            println!(
                "USN 状态: JournalID={}, LastUSN={}",
                guard.journal_id, guard.last_usn
            );
            continue;
        }
        if cmd == ":compact" {
            let mut guard = shared_index.write().unwrap();
            let t = Instant::now();
            guard.compact();
            guard.shrink_to_fit();
            println!("压缩整理完成, 耗时 {:.2} ms", t.elapsed().as_secs_f64() * 1000.0);
            print_memory_stats(&guard);
            continue;
        }
        let guard = shared_index.read().unwrap();
        run_search_once(&guard, cmd, limit);
    }
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() {
        print_usage();
        return;
    }

    if args[0] == "--bench-synthetic" {
        let count = args
            .get(1)
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(1_000_000);
        run_synthetic_benchmark(count);
        return;
    }

    let drive_char = args[0].chars().next().unwrap_or('C').to_ascii_uppercase();
    if !drive_char.is_ascii_alphabetic() {
        eprintln!("无效盘符: {}", args[0]);
        print_usage();
        return;
    }

    let mut query: Option<String> = None;
    let mut limit: usize = 20;
    let mut bench = false;
    let mut watch = false;
    let mut offline = false;
    let mut snapshot_path: Option<PathBuf> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--query" | "-q" => {
                i += 1;
                if i < args.len() {
                    query = Some(args[i].clone());
                }
            }
            "--limit" | "-n" => {
                i += 1;
                if i < args.len() {
                    limit = args[i].parse().unwrap_or(20);
                }
            }
            "--bench" => bench = true,
            "--watch" => watch = true,
            "--offline" => offline = true,
            "--snapshot" => {
                i += 1;
                if i < args.len() {
                    snapshot_path = Some(PathBuf::from(&args[i]));
                }
            }
            other => {
                eprintln!("未知参数: {other}");
                print_usage();
                return;
            }
        }
        i += 1;
    }

    println!("正在索引卷 {drive_char}: ...");
    let (mut index, mode) = match open_or_build_index(drive_char, snapshot_path.as_deref()) {
        Ok(res) => res,
        Err(e) => {
            eprintln!("索引失败: {e}");
            std::process::exit(1);
        }
    };

    match mode {
        LoadMode::MftFullBuild(stats) => {
            println!("=== {} 全量索引完成 ===", stats.volume_kind.as_str());
            if stats.volume_kind == VolumeKind::Refs && !stats.journal_active {
                println!(
                    "警告: 未启用 USN Journal，本次为目录全量遍历；增量恢复不可用（可运行 `fsutil usn createjournal <盘符>: 33554432 0` 启用）"
                );
            }
            if stats.journal_truncated {
                println!(
                    "警告: 索引期间 USN 日志发生回绕，遍历期间的部分变更可能未追平"
                );
            }
            println!(
                "读取记录: {} 条 (估算条目 ~{}, USN 记录版本: V{})",
                stats.mft_records_read, stats.estimated_mft_records, stats.usn_record_major_version
            );
            println!(
                "扫描耗时: {:.2} ms ({:.0} 条/秒)",
                stats.mft_scan_ms,
                stats.mft_records_read as f64 / (stats.mft_scan_ms / 1000.0).max(0.0001)
            );
            println!("Parent 指针解析耗时: {:.2} ms", stats.resolve_parents_ms);
            println!(
                "并发期间 USN 追平: {} 条, 耗时 {:.2} ms",
                stats.usn_catchup_records, stats.usn_catchup_ms
            );
            println!("总建库耗时: {:.2} ms", stats.total_ms);
        }
        LoadMode::UsnIncrementalRecovery {
            snapshot_load_ms,
            usn_sync,
        } => {
            println!(
                "=== {} USN 增量断点恢复完成 (USN 记录版本: V{}) ===",
                usn_sync.volume_kind.as_str(),
                usn_sync.usn_record_major_version
            );
            println!("加载本地快照耗时: {:.2} ms", snapshot_load_ms);
            println!(
                "USN 增量追平: 读取 {} 条 (新增/改名 {}, 删除 {}), USN {} -> {}, 耗时 {:.2} ms",
                usn_sync.records_read,
                usn_sync.creates_or_renames,
                usn_sync.deletes,
                usn_sync.start_usn,
                usn_sync.end_usn,
                usn_sync.elapsed_ms
            );
        }
    }

    if let Some(ref snap) = snapshot_path {
        let save_start = Instant::now();
        match index.save_to_file(snap) {
            Ok(()) => println!(
                "已保存索引快照到 {} (耗时 {:.2} ms)",
                snap.display(),
                save_start.elapsed().as_secs_f64() * 1000.0
            ),
            Err(e) => eprintln!("保存快照失败: {e}"),
        }
    }

    if offline && !watch {
        index.release_frn_map();
        index.shrink_to_fit();
    }

    println!(
        "USN 检查点: JournalID={}, LastUSN={}",
        index.journal_id, index.last_usn
    );
    print_memory_stats(&index);

    if let Some(ref q) = query {
        println!();
        run_search_once(&index, q, limit);
    }

    if bench {
        run_search_benchmarks(
            &index,
            &[
                ".exe",
                ".dll",
                ".rs",
                "system32",
                "config .json",
                "windows\\system32\\cmd",
                "__nonexistent_xyz_123__",
            ],
            limit,
        );
    }

    if watch {
        let running = Arc::new(AtomicBool::new(true));
        let shared = Arc::new(RwLock::new(index));
        let bg_running = Arc::clone(&running);
        let bg_index = Arc::clone(&shared);

        let watcher = thread::spawn(move || {
            let Ok(handle) = VolumeHandle::open(drive_char) else {
                return;
            };
            while bg_running.load(Ordering::Relaxed) {
                let mut guard = bg_index.write().unwrap();
                match sync_usn_with_handle(&handle, &mut guard, false) {
                    Ok(sync) if sync.records_read > 0 => {
                        println!(
                            "\n[USN 实时同步] 处理 {} 条 (新增/改名 {}, 删除 {}, compacted={}), 耗时 {:.3} ms",
                            sync.records_read,
                            sync.creates_or_renames,
                            sync.deletes,
                            sync.compacted,
                            sync.elapsed_ms
                        );
                        print!("> ");
                        let _ = io::stdout().flush();
                    }
                    Ok(_) => {}
                    Err(e) => {
                        eprintln!("\n[USN 监听异常] {e}");
                        break;
                    }
                }
                drop(guard);
                thread::sleep(std::time::Duration::from_millis(250));
            }
        });

        interactive_loop(Arc::clone(&shared), limit);
        running.store(false, Ordering::Relaxed);
        let _ = watcher.join();

        if let Some(ref snap) = snapshot_path {
            let guard = shared.read().unwrap();
            let _ = guard.save_to_file(snap);
        }
    } else if query.is_none() && !bench {
        let shared = Arc::new(RwLock::new(index));
        interactive_loop(shared, limit);
    }
}
