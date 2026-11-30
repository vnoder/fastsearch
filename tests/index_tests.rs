use fastsearch::index::{
    Entry, PagedEntries, PagedFrnMap, PagedParentFrns, SearchQuery, VolumeIndex,
};
use fastsearch::ntfs_sync::{UsnSyncStats, apply_usn_record};
use fastsearch::win32_ntfs::{
    FILE_ATTRIBUTE_DIRECTORY, FileId128, NTFS_ROOT_INDEX, USN_REASON_FILE_CREATE,
    USN_REASON_FILE_DELETE, USN_REASON_RENAME_NEW_NAME, VolumeKind, parse_usn_buffer,
};

fn push_usn_v2_record(
    buf: &mut Vec<u8>,
    frn: u64,
    parent_frn: u64,
    usn: i64,
    reason: u32,
    attrs: u32,
    name: &str,
) {
    let utf16: Vec<u16> = name.encode_utf16().collect();
    let name_bytes = utf16.len() * 2;
    let raw_len = 60 + name_bytes;
    let aligned_len = (raw_len + 7) & !7;

    let start = buf.len();
    buf.resize(start + aligned_len, 0);
    let rec = &mut buf[start..start + aligned_len];

    rec[0..4].copy_from_slice(&(aligned_len as u32).to_le_bytes());
    rec[4..6].copy_from_slice(&2u16.to_le_bytes());
    rec[6..8].copy_from_slice(&0u16.to_le_bytes());
    rec[8..16].copy_from_slice(&frn.to_le_bytes());
    rec[16..24].copy_from_slice(&parent_frn.to_le_bytes());
    rec[24..32].copy_from_slice(&usn.to_le_bytes());
    rec[40..44].copy_from_slice(&reason.to_le_bytes());
    rec[52..56].copy_from_slice(&attrs.to_le_bytes());
    rec[56..58].copy_from_slice(&(name_bytes as u16).to_le_bytes());
    rec[58..60].copy_from_slice(&60u16.to_le_bytes());
    for (idx, code) in utf16.iter().enumerate() {
        rec[60 + idx * 2..60 + idx * 2 + 2].copy_from_slice(&code.to_le_bytes());
    }
}

#[test]
fn test_entry_size_is_16_bytes() {
    assert_eq!(std::mem::size_of::<Entry>(), 16);
}

#[test]
fn test_parse_usn_v2_buffer_ascii_and_unicode() {
    let mut buf = Vec::new();
    buf.extend_from_slice(&9999u64.to_le_bytes());
    push_usn_v2_record(
        &mut buf,
        100,
        NTFS_ROOT_INDEX,
        1024,
        USN_REASON_FILE_CREATE,
        FILE_ATTRIBUTE_DIRECTORY,
        "Projects",
    );
    push_usn_v2_record(
        &mut buf,
        101,
        100,
        2048,
        USN_REASON_FILE_CREATE,
        0,
        "测试文档_Report.txt",
    );

    let mut decoded = Vec::new();
    let mut scratch = String::new();
    let next = parse_usn_buffer(&buf, |rec| {
        rec.decode_name_into(&mut scratch);
        decoded.push((
            rec.frn,
            rec.parent_frn,
            rec.frn_high,
            rec.parent_frn_high,
            rec.is_dir(),
            scratch.clone(),
        ));
    });

    assert_eq!(next, Some(9999));
    assert_eq!(
        decoded,
        vec![
            (
                100,
                NTFS_ROOT_INDEX,
                0,
                0,
                true,
                "Projects".to_string()
            ),
            (101, 100, 0, 0, false, "测试文档_Report.txt".to_string()),
        ]
    );
}

#[test]
fn test_mft_usn_lifecycle_compaction_and_two_stage_path_search() {
    let mut idx = VolumeIndex::with_capacity('D', 16);
    let mut p_frns = PagedParentFrns::new();
    idx.journal_id = 42;
    idx.last_usn = 1000;

    // Out-of-order MFT insertion: child added before parent.
    idx.push_mft_entry_with_parent_buf(200, 100, "Main.rs", false, &mut p_frns);
    idx.push_mft_entry_with_parent_buf(201, 100, "测试报告_Final.DOCX", false, &mut p_frns);
    idx.push_mft_entry_with_parent_buf(100, NTFS_ROOT_INDEX, "FastSearch", true, &mut p_frns);
    idx.resolve_parents(p_frns);

    let res = idx.search(&SearchQuery::new("main"));
    assert_eq!(res.total_matches, 1);
    assert_eq!(res.hits[0].full_path, "D:\\FastSearch\\Main.rs");

    // Unicode case-insensitive search without lower_arena.
    let res_uni = idx.search(&SearchQuery::new("测试报告 .docx"));
    assert_eq!(res_uni.total_matches, 1);
    assert_eq!(res_uni.hits[0].full_path, "D:\\FastSearch\\测试报告_Final.DOCX");

    // USN: create Archive dir, move & rename FastSearch -> fastsearch_v2, delete Main.rs.
    let mut stats = UsnSyncStats::default();
    apply_usn_record(
        &mut idx,
        300,
        NTFS_ROOT_INDEX,
        USN_REASON_FILE_CREATE,
        true,
        || "Archive",
        &mut stats,
    );
    apply_usn_record(
        &mut idx,
        100,
        300,
        USN_REASON_RENAME_NEW_NAME,
        true,
        || "fastsearch_v2",
        &mut stats,
    );

    // Trailing slash directory boundary query & mixed path+bare query.
    let res_dir_slash = idx.search(&SearchQuery::new("archive\\fastsearch_v2\\"));
    assert_eq!(res_dir_slash.total_matches, 2);

    let res2 = idx.search(&SearchQuery::new("fastsearch_v2\\main"));
    assert_eq!(res2.total_matches, 1);
    assert_eq!(
        res2.hits[0].full_path,
        "D:\\Archive\\fastsearch_v2\\Main.rs"
    );

    apply_usn_record(
        &mut idx,
        200,
        100,
        USN_REASON_FILE_DELETE,
        false,
        || "Main.rs",
        &mut stats,
    );
    assert_eq!(idx.search(&SearchQuery::new("main.rs")).total_matches, 0);
    assert!(idx.dead_count > 0);
    assert!(idx.dead_name_bytes > 0);

    // Compaction reclaims dead slots and dead arena bytes while preserving parent links.
    idx.compact();
    assert_eq!(idx.dead_count, 0);
    assert_eq!(idx.dead_name_bytes, 0);
    let after_compact = idx.search(&SearchQuery::new("archive\\fastsearch_v2 .docx"));
    assert_eq!(after_compact.total_matches, 1);
    assert_eq!(
        after_compact.hits[0].full_path,
        "D:\\Archive\\fastsearch_v2\\测试报告_Final.DOCX"
    );
}

#[test]
fn test_refs_128bit_ids_resolve_paths() {
    let mut idx = VolumeIndex::with_capacity('R', 16);
    idx.set_volume_kind(VolumeKind::Refs);

    let root = FileId128 {
        low: 0,
        high: 0x600,
    };
    let projects = FileId128 {
        low: 0,
        high: 0x705,
    };
    let archive = FileId128 {
        low: 0,
        high: 0x712,
    };
    // report.txt was created in Projects (high = 0x705).
    let report = FileId128 {
        low: 9,
        high: 0x705,
    };
    // moved.txt was created in Projects but now lives in Archive.
    let moved = FileId128 {
        low: 11,
        high: 0x705,
    };

    let mut p_frns = PagedParentFrns::new();
    for (id, parent, name, is_dir) in [
        (projects, root, "Projects", true),
        (archive, root, "Archive", true),
        (report, projects, "report.txt", false),
        (moved, archive, "moved.txt", false),
    ] {
        let frn = idx.intern_file_id(id);
        let parent_frn = idx.intern_parent_id(parent);
        idx.push_mft_entry_with_parent_buf(frn, parent_frn, name, is_dir, &mut p_frns);
    }
    idx.resolve_parents(p_frns);

    let res = idx.search(&SearchQuery::new("report.txt"));
    assert_eq!(res.total_matches, 1);
    assert_eq!(res.hits[0].full_path, "R:\\Projects\\report.txt");

    // Parent follows the move; the file ID keeps its creation directory.
    let res_moved = idx.search(&SearchQuery::new("archive\\moved"));
    assert_eq!(res_moved.total_matches, 1);
    assert_eq!(res_moved.hits[0].full_path, "R:\\Archive\\moved.txt");

    let internal = idx.intern_file_id(report);
    assert_eq!(idx.file_id_of(internal), report);
    let root_internal = idx.intern_parent_id(root);
    assert_eq!(idx.root_internal, root_internal);
}

#[test]
fn test_refs_snapshot_preserves_interner() {
    let mut idx = VolumeIndex::with_capacity('R', 16);
    idx.set_volume_kind(VolumeKind::Refs);
    idx.journal_id = 4242;
    idx.last_usn = 99;

    let root = FileId128 {
        low: 0,
        high: 0x600,
    };
    let projects = FileId128 {
        low: 0,
        high: 0x705,
    };
    let report = FileId128 {
        low: 7,
        high: 0x705,
    };

    let mut p_frns = PagedParentFrns::new();
    for (id, parent, name, is_dir) in [
        (projects, root, "Projects", true),
        (report, projects, "report.txt", false),
    ] {
        let frn = idx.intern_file_id(id);
        let parent_frn = idx.intern_parent_id(parent);
        idx.push_mft_entry_with_parent_buf(frn, parent_frn, name, is_dir, &mut p_frns);
    }
    idx.resolve_parents(p_frns);

    let tmp_path = std::env::temp_dir().join("fastsearch_test_snapshot_refs.idx");
    idx.save_to_file(&tmp_path).unwrap();
    let mut loaded = VolumeIndex::load_from_file(&tmp_path).unwrap();
    let _ = std::fs::remove_file(&tmp_path);

    assert_eq!(loaded.ids.kind(), VolumeKind::Refs);
    assert_eq!(loaded.root_internal, idx.root_internal);
    assert_eq!(loaded.ids.len(), 3); // root + Projects + report.txt
    assert_eq!(loaded.search(&SearchQuery::new("report.txt")).hits[0].full_path, "R:\\Projects\\report.txt");

    // A USN record arriving after reload must map to the same internal key space.
    let new_id = FileId128 {
        low: 12,
        high: 0x705,
    };
    let internal = loaded.intern_file_id(new_id);
    assert_eq!(loaded.file_id_of(internal), new_id);
    assert_eq!(loaded.intern_file_id(new_id), internal);
}

#[test]
fn test_refs_compact_reclaims_interner() {
    let mut idx = VolumeIndex::with_capacity('R', 16);
    idx.set_volume_kind(VolumeKind::Refs);

    let root = FileId128 {
        low: 0,
        high: 0x600,
    };
    let dir = FileId128 {
        low: 0,
        high: 0x700,
    };

    let mut p_frns = PagedParentFrns::new();
    let dir_internal = idx.intern_file_id(dir);
    let root_internal = idx.intern_parent_id(root);
    idx.push_mft_entry_with_parent_buf(dir_internal, root_internal, "Data", true, &mut p_frns);

    let mut files = Vec::new();
    for i in 0..100u64 {
        let id = FileId128 {
            low: i + 1,
            high: 0x700,
        };
        let internal = idx.intern_file_id(id);
        let parent = idx.intern_parent_id(dir);
        idx.push_mft_entry_with_parent_buf(
            internal,
            parent,
            &format!("f{i}.txt"),
            false,
            &mut p_frns,
        );
        files.push((id, internal));
    }
    idx.resolve_parents(p_frns);
    assert_eq!(idx.ids.len(), 102); // root + Data + 100 files

    for (_, internal) in files.iter().take(90) {
        assert!(idx.remove_by_frn(*internal));
    }
    idx.compact();

    // The interner is renumbered down to root + alive entries.
    assert_eq!(idx.ids.len(), idx.alive_count() + 1);
    let survivor = files[99].0;
    let internal = idx.intern_file_id(survivor);
    assert_eq!(idx.file_id_of(internal), survivor);

    let res = idx.search(&SearchQuery::new("f99.txt"));
    assert_eq!(res.total_matches, 1);
    assert_eq!(res.hits[0].full_path, "R:\\Data\\f99.txt");
}

#[test]
fn test_ntfs_root_parent_with_sequence_resolves() {
    let mut idx = VolumeIndex::with_capacity('C', 8);
    let mut p_frns = PagedParentFrns::new();
    // NTFS root FRN carries a sequence number in the upper 16 bits.
    let root_with_seq = (3u64 << 48) | NTFS_ROOT_INDEX;
    idx.push_mft_entry_with_parent_buf(10, root_with_seq, "Windows", true, &mut p_frns);
    idx.resolve_parents(p_frns);

    let res = idx.search(&SearchQuery::new("windows"));
    assert_eq!(res.total_matches, 1);
    assert_eq!(res.hits[0].full_path, "C:\\Windows");
}

#[test]
fn test_paged_frn_map_seq_check_and_sparse_fallback() {
    let mut entries = PagedEntries::new();
    let mut map = PagedFrnMap::with_capacity(16);

    let frn_seq1 = (1u64 << 48) | 42;
    let frn_seq2 = (2u64 << 48) | 42;
    entries.push(Entry::new(frn_seq1, u32::MAX, 0, 3, 0b0110));
    map.insert(frn_seq1, 0);

    assert_eq!(map.get(frn_seq1, &entries), Some(0));
    assert_eq!(map.get(frn_seq2, &entries), None);

    // Sparse fallback (>= 64M MFT index).
    let sparse_frn = (5u64 << 48) | 70_000_000;
    entries.push(Entry::new(sparse_frn, u32::MAX, 0, 3, 0b0110));
    map.insert(sparse_frn, 1);
    assert_eq!(map.get(sparse_frn, &entries), Some(1));
    assert_eq!(map.remove(sparse_frn, &entries), Some(1));
    assert_eq!(map.get(sparse_frn, &entries), None);
}

#[test]
fn test_snapshot_roundtrip() {
    let mut idx = VolumeIndex::with_capacity('C', 8);
    let mut p_frns = PagedParentFrns::new();
    idx.journal_id = 778899;
    idx.last_usn = 556677;
    idx.push_mft_entry_with_parent_buf(10, NTFS_ROOT_INDEX, "Windows", true, &mut p_frns);
    idx.push_mft_entry_with_parent_buf(11, 10, "System32", true, &mut p_frns);
    idx.push_mft_entry_with_parent_buf(12, 11, "cmd.exe", false, &mut p_frns);
    idx.resolve_parents(p_frns);

    let tmp_path = std::env::temp_dir().join("fastsearch_test_snapshot_v2.idx");
    idx.save_to_file(&tmp_path).unwrap();

    let loaded = VolumeIndex::load_from_file(&tmp_path).unwrap();
    let _ = std::fs::remove_file(&tmp_path);

    assert_eq!(loaded.drive_letter, 'C');
    assert_eq!(loaded.journal_id, 778899);
    assert_eq!(loaded.last_usn, 556677);
    assert_eq!(loaded.alive_count(), 3);

    let res = loaded.search(&SearchQuery::new("windows\\system32\\cmd"));
    assert_eq!(res.total_matches, 1);
    assert_eq!(res.hits[0].full_path, "C:\\Windows\\System32\\cmd.exe");
}
