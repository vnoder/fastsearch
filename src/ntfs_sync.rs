use std::path::Path;
use std::time::Instant;

use crate::index::{PagedParentFrns, VolumeIndex};
use crate::refs_walk;
use crate::win32_ntfs::{
    MftEnumData, NtfsError, ReadUsnJournalData, USN_REASON_BASIC_INFO_CHANGE, USN_REASON_CLOSE,
    USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE, USN_REASON_HARD_LINK_CHANGE,
    USN_REASON_RENAME_NEW_NAME, USN_REASON_RENAME_OLD_NAME, UsnJournalData, VolumeHandle,
    VolumeKind, first_usn_record_major_version, parse_usn_buffer,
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
    pub volume_kind: VolumeKind,
    /// Major version of the USN records returned by the volume (2 = NTFS, 3 = ReFS).
    pub usn_record_major_version: u16,
    /// ReFS only: the journal's first USN is non-zero, so older files may be missing.
    pub journal_truncated: bool,
    /// Whether a USN journal existed when the index was built.
    pub journal_active: bool,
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
    pub volume_kind: VolumeKind,
    /// Major version of the USN records returned by the volume (2 = NTFS, 3 = ReFS).
    pub usn_record_major_version: u16,
}

#[derive(Debug, Clone)]
pub enum LoadMode {
    MftFullBuild(MftBuildStats),
    UsnIncrementalRecovery {
        snapshot_load_ms: f64,
        usn_sync: UsnSyncStats,
    },
}

/// ReFS full build: walk the directory tree, then catch up via the USN journal.
///
/// `FSCTL_ENUM_USN_DATA` fails with `ERROR_INVALID_FUNCTION` on ReFS, and a
/// journal-only replay is lossy once the journal wraps or was created after the
/// files. The directory walk is the complete base; the journal only applies
/// changes that landed while the walk was running.
fn build_index_from_refs(
    handle: &VolumeHandle,
    drive_letter: char,
    volume_kind: VolumeKind,
) -> Result<(VolumeIndex, MftBuildStats), NtfsError> {
    let total_start = Instant::now();
    let journal_before = handle.query_usn_journal().ok();
    let journal_active = journal_before.is_some();
    let start_usn = journal_before.as_ref().map(|j| j.next_usn).unwrap_or(0);

    let mut index = VolumeIndex::with_capacity(drive_letter, 200_000);
    index.set_volume_kind(volume_kind);
    let mut parent_frns = PagedParentFrns::new();
    let mut walked = 0usize;

    let scan_start = Instant::now();
    refs_walk::walk(drive_letter, |id, parent_id, name, is_dir| {
        let frn = index.intern_file_id(id);
        let parent_frn = index.intern_parent_id(parent_id);
        index.push_mft_entry_with_parent_buf(frn, parent_frn, name, is_dir, &mut parent_frns);
        walked += 1;
    })?;
    let mft_scan_ms = scan_start.elapsed().as_secs_f64() * 1000.0;

    let resolve_start = Instant::now();
    index.resolve_parents(parent_frns);
    let resolve_parents_ms = resolve_start.elapsed().as_secs_f64() * 1000.0;

    let mut usn_catchup_records = 0usize;
    let mut usn_catchup_ms = 0.0;
    let mut usn_record_major_version = 0u16;
    let mut journal_truncated = false;

    if let Some(journal) = journal_before {
        index.journal_id = journal.usn_journal_id;
        index.last_usn = start_usn;
        match sync_usn_with_handle(handle, &mut index, false) {
            Ok(sync) => {
                usn_catchup_records = sync.records_read;
                usn_catchup_ms = sync.elapsed_ms;
                usn_record_major_version = sync.usn_record_major_version;
            }
            Err(NtfsError::JournalEntryDeleted) => {
                // The journal wrapped while walking. The walk itself is still
                // complete, but changes during the walk may be missing.
                journal_truncated = true;
                if let Ok(current) = handle.query_usn_journal() {
                    index.journal_id = current.usn_journal_id;
                    index.last_usn = current.first_usn;
                }
            }
            Err(e) => return Err(e),
        }
    }

    index.shrink_to_fit();
    let stats = MftBuildStats {
        mft_scan_ms,
        resolve_parents_ms,
        usn_catchup_ms,
        total_ms: total_start.elapsed().as_secs_f64() * 1000.0,
        mft_records_read: walked,
        usn_catchup_records,
        estimated_mft_records: index.alive_count() as u64,
        volume_kind,
        usn_record_major_version,
        journal_truncated,
        journal_active,
    };
    Ok((index, stats))
}

/// Builds a fresh `VolumeIndex`.
///
/// NTFS uses MFT bulk enumeration (`FSCTL_ENUM_USN_DATA`) plus a USN catch-up.
/// ReFS rejects that FSCTL with `ERROR_INVALID_FUNCTION`, so it walks the
/// directory tree and then applies USN records that landed during the walk.
pub fn build_index_from_mft(drive_letter: char) -> Result<(VolumeIndex, MftBuildStats), NtfsError> {
    let total_start = Instant::now();
    let handle = VolumeHandle::open(drive_letter)?;
    let volume_kind = handle.volume_kind();

    if volume_kind == VolumeKind::Refs {
        return build_index_from_refs(&handle, drive_letter, volume_kind);
    }

    // FSCTL_GET_NTFS_VOLUME_DATA is NTFS-only; on ReFS fall back to a
    // conservative estimate and let the index grow on demand.
    let vol_data = handle.query_ntfs_volume_data().ok();
    let estimated_mft_records = vol_data
        .filter(|v| v.bytes_per_file_record_segment > 0)
        .map(|v| (v.mft_valid_data_length as u64) / (v.bytes_per_file_record_segment as u64))
        .unwrap_or(200_000);

    let journal_before = handle.query_usn_journal().ok();
    let cap = (estimated_mft_records as usize).clamp(16_384, 4_000_000);

    let mut index = VolumeIndex::with_capacity(drive_letter, cap);
    index.set_volume_kind(volume_kind);
    let mut parent_frns = PagedParentFrns::new();

    let scan_start = Instant::now();
    let mut buf = vec![0u8; IO_BUF_SIZE];
    let mut name_scratch = String::with_capacity(260);
    let mut enum_data = MftEnumData::for_volume(volume_kind, 0);
    let mut mft_records_read = 0usize;
    let mut usn_record_major_version = 0u16;

    while let Some(bytes_returned) = handle.enum_usn_data(&enum_data, &mut buf)? {
        if bytes_returned <= 8 {
            break;
        }
        if usn_record_major_version == 0 {
            usn_record_major_version =
                first_usn_record_major_version(&buf[..bytes_returned]).unwrap_or(0);
        }
        let next_frn = parse_usn_buffer(&buf[..bytes_returned], |rec| {
            rec.decode_name_into(&mut name_scratch);
            let frn = index.intern_file_id(rec.file_id());
            let parent_frn = index.intern_parent_id(rec.parent_file_id());
            index.push_mft_entry_with_parent_buf(
                frn,
                parent_frn,
                &name_scratch,
                rec.is_dir(),
                &mut parent_frns,
            );
            mft_records_read += 1;
        });

        match next_frn {
            Some(next) if next > enum_data.start_file_reference_number() => {
                enum_data.set_start_file_reference_number(next);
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
        volume_kind,
        usn_record_major_version,
        journal_truncated: false,
        journal_active: journal_before.is_some(),
    };

    Ok((index, stats))
}

/// A snapshot checkpoint is usable only when it belongs to the same journal
/// instance and its USN still lies inside the live window.
///
/// ReFS can recreate a journal in place, keeping `UsnJournalId` but restarting
/// USNs at 0. In that case `last_usn > next_usn`, which must force a full
/// rebuild instead of silently treating the snapshot as up to date.
fn journal_checkpoint_is_compatible(
    index_journal_id: u64,
    last_usn: i64,
    journal: &UsnJournalData,
) -> bool {
    index_journal_id == journal.usn_journal_id
        && last_usn >= journal.first_usn
        && last_usn <= journal.next_usn
}

/// Applies all pending USN Journal records since `index.last_usn` and triggers
/// arena compaction if dead entries/bytes exceed thresholds.
pub fn sync_usn_with_handle(
    handle: &VolumeHandle,
    index: &mut VolumeIndex,
    wait_for_changes: bool,
) -> Result<UsnSyncStats, NtfsError> {
    let start = Instant::now();
    let volume_kind = handle.volume_kind();
    let journal = handle.query_usn_journal()?;

    if !journal_checkpoint_is_compatible(index.journal_id, index.last_usn, &journal) {
        return Err(NtfsError::JournalEntryDeleted);
    }

    let start_usn = index.last_usn;
    let mut stats = UsnSyncStats {
        start_usn,
        end_usn: start_usn,
        volume_kind,
        ..Default::default()
    };

    if !wait_for_changes && index.last_usn >= journal.next_usn {
        stats.elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        return Ok(stats);
    }

    let mut buf = vec![0u8; IO_BUF_SIZE];
    let mut name_scratch = String::with_capacity(260);
    let mut read_data = ReadUsnJournalData::for_volume(
        volume_kind,
        index.last_usn,
        INTERESTING_USN_REASONS,
        index.journal_id,
        if wait_for_changes { 1 } else { 0 },
    );

    loop {
        match handle.read_usn_journal(&read_data, &mut buf)? {
            None => break,
            Some(bytes_returned) => {
                if bytes_returned <= 8 {
                    break;
                }
                if stats.usn_record_major_version == 0 {
                    stats.usn_record_major_version =
                        first_usn_record_major_version(&buf[..bytes_returned]).unwrap_or(0);
                }
                let next_usn = parse_usn_buffer(&buf[..bytes_returned], |rec| {
                    let frn = index.intern_file_id(rec.file_id());
                    let parent_frn = index.intern_parent_id(rec.parent_file_id());
                    apply_usn_record(
                        index,
                        frn,
                        parent_frn,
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
                    if next_i <= read_data.start_usn() {
                        break;
                    }
                    read_data.set_start_usn(next_i);
                    read_data.set_bytes_to_wait_for(0);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn journal(id: u64, first: i64, next: i64) -> UsnJournalData {
        UsnJournalData {
            usn_journal_id: id,
            first_usn: first,
            next_usn: next,
            lowest_valid_usn: first,
            max_usn: next,
            maximum_size: 32 * 1024 * 1024,
            allocation_delta: 0,
        }
    }

    #[test]
    fn journal_checkpoint_accepts_live_window() {
        let j = journal(7, 100, 500);
        assert!(journal_checkpoint_is_compatible(7, 100, &j));
        assert!(journal_checkpoint_is_compatible(7, 300, &j));
        assert!(journal_checkpoint_is_compatible(7, 500, &j));
    }

    #[test]
    fn journal_checkpoint_rejects_deleted_or_foreign_journal() {
        let j = journal(7, 100, 500);
        // Older than the live window.
        assert!(!journal_checkpoint_is_compatible(7, 99, &j));
        // Different journal instance.
        assert!(!journal_checkpoint_is_compatible(8, 300, &j));
        // ReFS recreation: same id, USNs restarted at 0, snapshot is ahead.
        let recreated = journal(7, 0, 10);
        assert!(!journal_checkpoint_is_compatible(7, 500, &recreated));
    }
}
