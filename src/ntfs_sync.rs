use std::path::Path;
use std::time::Instant;

use crate::index::{PagedParentFrns, VolumeIndex};
use crate::win32_ntfs::{
    MftEnumDataV0, NtfsError, ReadUsnJournalDataV0, USN_REASON_BASIC_INFO_CHANGE,
    USN_REASON_CLOSE, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_HARD_LINK_CHANGE, USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME,
    VolumeHandle, parse_usn_buffer,
};

const IO_BUF_SIZE: usize = 1024 * 1024;

const INTERESTING_USN_REASONS: u32 = USN_REASON_FILE_CREATE
    | USN_REASON_FILE_DELETE
    | USN_REASON_RENAME_OLD_NAME
    | USN_REASON_RENAME_NEW_NAME
    | USN_REASON_BASIC_INFO_CHANGE
    | USN_REASON_HARD_LINK_CHANGE
    | USN_REASON_CLOSE;

#[derive(Debug, Clone)]
pub struct MftBuildStats {
    pub mft_scan_ms: f64,
    pub resolve_parents_ms: f64,
    pub usn_catchup_ms: f64,
    pub total_ms: f64,
    pub mft_records_read: usize,
    pub usn_catchup_records: usize,
    pub estimated_mft_records: u64,
}

#[derive(Debug, Clone, Default)]
pub struct UsnSyncStats {
    pub elapsed_ms: f64,
    pub records_read: usize,
    pub creates_or_renames: usize,
    pub deletes: usize,
    pub compacted: bool,
    pub start_usn: i64,
    pub end_usn: i64,
}

#[derive(Debug, Clone)]
pub enum LoadMode {
    MftFullBuild(MftBuildStats),
    UsnIncrementalRecovery {
        snapshot_load_ms: f64,
        usn_sync: UsnSyncStats,
    },
}

/// Builds a fresh `VolumeIndex` using MFT bulk enumeration (`FSCTL_ENUM_USN_DATA`),
/// temporary `parent_frns` resolution, `shrink_to_fit()`, and USN catch-up.
pub fn build_index_from_mft(drive_letter: char) -> Result<(VolumeIndex, MftBuildStats), NtfsError> {
    let total_start = Instant::now();
    let handle = VolumeHandle::open(drive_letter)?;

    let vol_data = handle.query_ntfs_volume_data()?;
    let estimated_mft_records = if vol_data.bytes_per_file_record_segment > 0 {
        (vol_data.mft_valid_data_length as u64) / (vol_data.bytes_per_file_record_segment as u64)
    } else {
        200_000
    };

    let journal_before = handle.query_usn_journal().ok();
    let cap = (estimated_mft_records as usize).clamp(16_384, 4_000_000);

    let mut index = VolumeIndex::with_capacity(drive_letter, cap);
    let mut parent_frns = PagedParentFrns::new();

    let scan_start = Instant::now();
    let mut buf = vec![0u8; IO_BUF_SIZE];
    let mut name_scratch = String::with_capacity(260);
    let mut enum_data = MftEnumDataV0 {
        start_file_reference_number: 0,
        low_usn: 0,
        high_usn: i64::MAX,
    };
    let mut mft_records_read = 0usize;

    while let Some(bytes_returned) = handle.enum_usn_data(&enum_data, &mut buf)? {
        if bytes_returned <= 8 {
            break;
        }
        let next_frn = parse_usn_buffer(&buf[..bytes_returned], |rec| {
            rec.decode_name_into(&mut name_scratch);
            index.push_mft_entry_with_parent_buf(
                rec.frn,
                rec.parent_frn,
                &name_scratch,
                rec.is_dir(),
                &mut parent_frns,
            );
            mft_records_read += 1;
        });

        match next_frn {
            Some(next) if next > enum_data.start_file_reference_number => {
                enum_data.start_file_reference_number = next;
            }
            _ => break,
        }
    }
    let mft_scan_ms = scan_start.elapsed().as_secs_f64() * 1000.0;

    let resolve_start = Instant::now();
    index.resolve_parents(parent_frns);
    let resolve_parents_ms = resolve_start.elapsed().as_secs_f64() * 1000.0;

    let mut usn_catchup_ms = 0.0;
    let mut usn_catchup_records = 0usize;

    if let Some(j) = journal_before {
        index.journal_id = j.usn_journal_id;
        index.last_usn = j.next_usn;
        if let Ok(sync) = sync_usn_with_handle(&handle, &mut index, false) {
            usn_catchup_ms = sync.elapsed_ms;
            usn_catchup_records = sync.records_read;
        }
    }

    index.shrink_to_fit();

    let stats = MftBuildStats {
        mft_scan_ms,
        resolve_parents_ms,
        usn_catchup_ms,
        total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
        mft_records_read,
        usn_catchup_records,
        estimated_mft_records,
    };

    Ok((index, stats))
}

/// Applies all pending USN Journal records since `index.last_usn` and triggers
/// arena compaction if dead entries/bytes exceed thresholds.
pub fn sync_usn_with_handle(
    handle: &VolumeHandle,
    index: &mut VolumeIndex,
    wait_for_changes: bool,
) -> Result<UsnSyncStats, NtfsError> {
    let start = Instant::now();
    let journal = handle.query_usn_journal()?;

    if index.journal_id != journal.usn_journal_id || index.last_usn < journal.first_usn {
        return Err(NtfsError::JournalEntryDeleted);
    }

    let start_usn = index.last_usn;
    let mut stats = UsnSyncStats {
        start_usn,
        end_usn: start_usn,
        ..Default::default()
    };

    if !wait_for_changes && index.last_usn >= journal.next_usn {
        stats.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        return Ok(stats);
    }

    let mut buf = vec![0u8; IO_BUF_SIZE];
    let mut name_scratch = String::with_capacity(260);
    let mut read_data = ReadUsnJournalDataV0 {
        start_usn: index.last_usn,
        reason_mask: INTERESTING_USN_REASONS,
        return_only_on_close: 0,
        timeout: 0,
        bytes_to_wait_for: if wait_for_changes { 1 } else { 0 },
        usn_journal_id: index.journal_id,
    };

    loop {
        match handle.read_usn_journal(&read_data, &mut buf)? {
            None => break,
            Some(bytes_returned) => {
                if bytes_returned <= 8 {
                    break;
                }
                let next_usn = parse_usn_buffer(&buf[..bytes_returned], |rec| {
                    apply_usn_record(
                        index,
                        rec.frn,
                        rec.parent_frn,
                        rec.reason,
                        rec.is_dir(),
                        || {
                            rec.decode_name_into(&mut name_scratch);
                            name_scratch.as_str()
                        },
                        &mut stats,
                    );
                });

                if let Some(next_u) = next_usn {
                    let next_i = next_u as i64;
                    index.last_usn = next_i;
                    stats.end_usn = next_i;
                    if next_i <= read_data.start_usn {
                        break;
                    }
                    read_data.start_usn = next_i;
                    read_data.bytes_to_wait_for = 0;
                    if next_i >= journal.next_usn && !wait_for_changes {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
    }

    stats.compacted = index.maybe_compact();
    stats.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
    Ok(stats)
}

#[inline]
pub fn apply_usn_record<'a, F>(
    index: &mut VolumeIndex,
    frn: u64,
    parent_frn: u64,
    reason: u32,
    is_dir: bool,
    decode_name: F,
    stats: &mut UsnSyncStats,
) where
    F: FnOnce() -> &'a str,
{
    stats.records_read += 1;

    if (reason & USN_REASON_FILE_DELETE) != 0 {
        if index.remove_by_frn(frn) {
            stats.deletes += 1;
        }
    } else if (reason
        & (USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME | USN_REASON_HARD_LINK_CHANGE))
        != 0
    {
        let name = decode_name();
        index.upsert(frn, parent_frn, name, is_dir);
        stats.creates_or_renames += 1;
    } else if (reason & USN_REASON_CLOSE) != 0 && !index.frn_map.contains_key(frn, &index.entries) {
        let name = decode_name();
        if !name.is_empty() {
            index.upsert(frn, parent_frn, name, is_dir);
            stats.creates_or_renames += 1;
        }
    }
}

/// Loads snapshot if valid and catches up via USN Journal; otherwise rebuilds from MFT.
pub fn open_or_build_index(
    drive_letter: char,
    snapshot_path: Option<&Path>,
) -> Result<(VolumeIndex, LoadMode), NtfsError> {
    if let Some(path) = snapshot_path {
        if path.exists() {
            let load_start = Instant::now();
            if let Ok(mut idx) = VolumeIndex::load_from_file(path) {
                let snapshot_load_ms = load_start.elapsed().as_secs_f64() * 1000.0;
                if idx.drive_letter == drive_letter.to_ascii_uppercase() {
                    let handle = VolumeHandle::open(drive_letter)?;
                    match sync_usn_with_handle(&handle, &mut idx, false) {
                        Ok(usn_sync) => {
                            return Ok((
                                idx,
                                LoadMode::UsnIncrementalRecovery {
                                    snapshot_load_ms,
                                    usn_sync,
                                },
                            ));
                        }
                        Err(NtfsError::JournalEntryDeleted) => {}
                        Err(e) => return Err(e),
                    }
                }
            }
        }
    }

    let (idx, stats) = build_index_from_mft(drive_letter)?;
    Ok((idx, LoadMode::MftFullBuild(stats)))
}
