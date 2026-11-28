use std::ffi::c_void;
use std::fmt;
use std::io;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};

pub const GENERIC_READ: u32 = 0x8000_0000;
pub const FILE_SHARE_READ: u32 = 0x0000_0001;
pub const FILE_SHARE_WRITE: u32 = 0x0000_0002;
pub const FILE_SHARE_DELETE: u32 = 0x0000_0004;
pub const OPEN_EXISTING: u32 = 3;
pub const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

pub const INVALID_HANDLE_VALUE: *mut c_void = -1isize as *mut c_void;
pub const ERROR_ACCESS_DENIED: i32 = 5;
pub const ERROR_HANDLE_EOF: i32 = 38;
pub const ERROR_JOURNAL_NOT_ACTIVE: i32 = 1179;
pub const ERROR_JOURNAL_ENTRY_DELETED: i32 = 1181;

pub const FSCTL_GET_NTFS_VOLUME_DATA: u32 = 0x0009_0064;
pub const FSCTL_ENUM_USN_DATA: u32 = 0x0009_00B3;
pub const FSCTL_READ_USN_JOURNAL: u32 = 0x0009_00BB;
pub const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;

pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;

pub const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
pub const USN_REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
pub const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;
pub const USN_REASON_HARD_LINK_CHANGE: u32 = 0x0001_0000;
pub const USN_REASON_CLOSE: u32 = 0x8000_0000;

/// NTFS root directory file reference number lower 48-bit index is always 5.
pub const NTFS_ROOT_INDEX: u64 = 5;

#[inline]
pub const fn frn_index(frn: u64) -> u64 {
    frn & 0x0000_FFFF_FFFF_FFFF
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct NtfsVolumeData {
    pub volume_serial_number: i64,
    pub number_sectors: i64,
    pub total_clusters: i64,
    pub free_clusters: i64,
    pub total_reserved: i64,
    pub bytes_per_sector: u32,
    pub bytes_per_cluster: u32,
    pub bytes_per_file_record_segment: u32,
    pub clusters_per_file_record_segment: u32,
    pub mft_valid_data_length: i64,
    pub mft_start_lcn: i64,
    pub mft2_start_lcn: i64,
    pub mft_zone_start: i64,
    pub mft_zone_end: i64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct UsnJournalData {
    pub usn_journal_id: u64,
    pub first_usn: i64,
    pub next_usn: i64,
    pub lowest_valid_usn: i64,
    pub max_usn: i64,
    pub maximum_size: u64,
    pub allocation_delta: u64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MftEnumDataV0 {
    pub start_file_reference_number: u64,
    pub low_usn: i64,
    pub high_usn: i64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ReadUsnJournalDataV0 {
    pub start_usn: i64,
    pub reason_mask: u32,
    pub return_only_on_close: u32,
    pub timeout: u64,
    pub bytes_to_wait_for: u64,
    pub usn_journal_id: u64,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn CreateFileW(
        lp_file_name: *const u16,
        dw_desired_access: u32,
        dw_share_mode: u32,
        lp_security_attributes: *const c_void,
        dw_creation_disposition: u32,
        dw_flags_and_attributes: u32,
        h_template_file: *mut c_void,
    ) -> *mut c_void;

    fn DeviceIoControl(
        h_device: *mut c_void,
        dw_io_control_code: u32,
        lp_in_buffer: *const c_void,
        n_in_buffer_size: u32,
        lp_out_buffer: *mut c_void,
        n_out_buffer_size: u32,
        lp_bytes_returned: *mut u32,
        lp_overlapped: *mut c_void,
    ) -> i32;

    fn CloseHandle(h_object: *mut c_void) -> i32;
    fn GetLastError() -> u32;
}

#[derive(Debug)]
pub struct VolumeHandle {
    handle: *mut c_void,
    pub drive_letter: char,
}

unsafe impl Send for VolumeHandle {}
unsafe impl Sync for VolumeHandle {}

impl Drop for VolumeHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[derive(Debug)]
pub enum NtfsError {
    AccessDenied(char),
    JournalNotActive(char),
    JournalEntryDeleted,
    Io(io::Error),
}

impl fmt::Display for NtfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AccessDenied(drive) => write!(
                f,
                "拒绝访问卷 {drive}: (需要以管理员权限运行终端来读取 NTFS MFT / USN Journal)"
            ),
            Self::JournalNotActive(drive) => {
                write!(f, "卷 {drive}: 未启用 USN Journal (可运行 `fsutil usn createjournal` 启用)")
            }
            Self::JournalEntryDeleted => {
                write!(f, "USN 日志旧记录已被循环覆盖 (需要回退到 MFT 全量重建)")
            }
            Self::Io(e) => write!(f, "Windows I/O 错误: {e}"),
        }
    }
}

impl std::error::Error for NtfsError {}

impl From<io::Error> for NtfsError {
    fn from(err: io::Error) -> Self {
        match err.raw_os_error() {
            Some(ERROR_ACCESS_DENIED) => Self::AccessDenied('?'),
            Some(ERROR_JOURNAL_NOT_ACTIVE) => Self::JournalNotActive('?'),
            Some(ERROR_JOURNAL_ENTRY_DELETED) => Self::JournalEntryDeleted,
            _ => Self::Io(err),
        }
    }
}

impl VolumeHandle {
    pub fn open(drive_letter: char) -> Result<Self, NtfsError> {
        let drive = drive_letter.to_ascii_uppercase();
        let path_str = format!("\\\\.\\{drive}:");
        let wide: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();

        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };

        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            let err = io::Error::last_os_error();
            return match err.raw_os_error() {
                Some(ERROR_ACCESS_DENIED) => Err(NtfsError::AccessDenied(drive)),
                _ => Err(NtfsError::Io(err)),
            };
        }

        Ok(Self {
            handle,
            drive_letter: drive,
        })
    }

    pub fn query_ntfs_volume_data(&self) -> Result<NtfsVolumeData, NtfsError> {
        let mut out: NtfsVolumeData = unsafe { zeroed() };
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                FSCTL_GET_NTFS_VOLUME_DATA,
                null(),
                0,
                (&raw mut out).cast::<c_void>(),
                size_of::<NtfsVolumeData>() as u32,
                &raw mut bytes_returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(self.map_last_error());
        }
        Ok(out)
    }

    pub fn query_usn_journal(&self) -> Result<UsnJournalData, NtfsError> {
        let mut out: UsnJournalData = unsafe { zeroed() };
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                FSCTL_QUERY_USN_JOURNAL,
                null(),
                0,
                (&raw mut out).cast::<c_void>(),
                size_of::<UsnJournalData>() as u32,
                &raw mut bytes_returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(self.map_last_error());
        }
        Ok(out)
    }

    /// Reads one batch of MFT entries starting at `enum_data.start_file_reference_number`.
    /// Returns `Ok(Some(bytes_returned))` if data was written into `buf`,
    /// or `Ok(None)` when `ERROR_HANDLE_EOF` is reached.
    pub fn enum_usn_data(
        &self,
        enum_data: &MftEnumDataV0,
        buf: &mut [u8],
    ) -> Result<Option<usize>, NtfsError> {
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                FSCTL_ENUM_USN_DATA,
                (enum_data as *const MftEnumDataV0).cast::<c_void>(),
                size_of::<MftEnumDataV0>() as u32,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
                &raw mut bytes_returned,
                null_mut(),
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() } as i32;
            if code == ERROR_HANDLE_EOF {
                return Ok(None);
            }
            return Err(self.map_os_code(code));
        }
        Ok(Some(bytes_returned as usize))
    }

    /// Reads one batch of USN journal records starting at `read_data.start_usn`.
    pub fn read_usn_journal(
        &self,
        read_data: &ReadUsnJournalDataV0,
        buf: &mut [u8],
    ) -> Result<Option<usize>, NtfsError> {
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                FSCTL_READ_USN_JOURNAL,
                (read_data as *const ReadUsnJournalDataV0).cast::<c_void>(),
                size_of::<ReadUsnJournalDataV0>() as u32,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
                &raw mut bytes_returned,
                null_mut(),
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() } as i32;
            if code == ERROR_HANDLE_EOF {
                return Ok(None);
            }
            return Err(self.map_os_code(code));
        }
        Ok(Some(bytes_returned as usize))
    }

    fn map_last_error(&self) -> NtfsError {
        let code = unsafe { GetLastError() } as i32;
        self.map_os_code(code)
    }

    fn map_os_code(&self, code: i32) -> NtfsError {
        match code {
            ERROR_ACCESS_DENIED => NtfsError::AccessDenied(self.drive_letter),
            ERROR_JOURNAL_NOT_ACTIVE => NtfsError::JournalNotActive(self.drive_letter),
            ERROR_JOURNAL_ENTRY_DELETED => NtfsError::JournalEntryDeleted,
            _ => NtfsError::Io(io::Error::from_raw_os_error(code)),
        }
    }
}

/// Zero-copy parsed view over a `USN_RECORD_V2` or `USN_RECORD_V3` inside an I/O buffer.
#[derive(Debug, Clone, Copy)]
pub struct ParsedUsnRecord<'a> {
    pub frn: u64,
    pub parent_frn: u64,
    pub usn: i64,
    pub reason: u32,
    pub file_attributes: u32,
    pub name_utf16_bytes: &'a [u8],
}

impl<'a> ParsedUsnRecord<'a> {
    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.file_attributes & FILE_ATTRIBUTE_DIRECTORY) != 0
    }

    /// Decodes UTF-16LE filename bytes into `out` (clearing `out` first).
    /// Fast-paths pure ASCII names to avoid extra overhead.
    #[inline]
    pub fn decode_name_into(&self, out: &mut String) {
        out.clear();
        let bytes = self.name_utf16_bytes;
        let char_count = bytes.len() / 2;
        out.reserve(char_count);

        // Fast path: check if all UTF-16 code units are ASCII (< 0x80).
        let mut all_ascii = true;
        let mut i = 0;
        while i + 1 < bytes.len() {
            if bytes[i] >= 0x80 || bytes[i + 1] != 0 {
                all_ascii = false;
                break;
            }
            i += 2;
        }

        if all_ascii {
            // SAFETY: every byte pushed is < 0x80, valid UTF-8.
            let vec = unsafe { out.as_mut_vec() };
            let mut j = 0;
            while j + 1 < bytes.len() {
                vec.push(bytes[j]);
                j += 2;
            }
        } else {
            let units = bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]));
            for ch in std::char::decode_utf16(units) {
                out.push(ch.unwrap_or('\u{FFFD}'));
            }
        }
    }
}

#[inline]
fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

#[inline]
fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

#[inline]
fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

#[inline]
fn read_i64_le(buf: &[u8], off: usize) -> i64 {
    read_u64_le(buf, off) as i64
}

/// Iterates `(next_cursor_u64, record_iterator)` over an output buffer returned by
/// `FSCTL_ENUM_USN_DATA` or `FSCTL_READ_USN_JOURNAL`.
pub fn parse_usn_buffer<'a, F>(buf: &'a [u8], mut on_record: F) -> Option<u64>
where
    F: FnMut(ParsedUsnRecord<'a>),
{
    if buf.len() < 8 {
        return None;
    }
    let next_cursor = read_u64_le(buf, 0);
    let mut offset = 8usize;

    while offset + 8 <= buf.len() {
        let record_len = read_u32_le(buf, offset) as usize;
        if record_len < 60 || offset + record_len > buf.len() {
            break;
        }
        let rec = &buf[offset..offset + record_len];
        let major_version = read_u16_le(rec, 4);

        match major_version {
            2 if record_len >= 60 => {
                let frn = read_u64_le(rec, 8);
                let parent_frn = read_u64_le(rec, 16);
                let usn = read_i64_le(rec, 24);
                let reason = read_u32_le(rec, 40);
                let file_attributes = read_u32_le(rec, 52);
                let name_len = read_u16_le(rec, 56) as usize;
                let name_off = read_u16_le(rec, 58) as usize;
                if name_off + name_len <= record_len {
                    on_record(ParsedUsnRecord {
                        frn,
                        parent_frn,
                        usn,
                        reason,
                        file_attributes,
                        name_utf16_bytes: &rec[name_off..name_off + name_len],
                    });
                }
            }
            3 if record_len >= 76 => {
                let frn = read_u64_le(rec, 8);
                let parent_frn = read_u64_le(rec, 24);
                let usn = read_i64_le(rec, 40);
                let reason = read_u32_le(rec, 56);
                let file_attributes = read_u32_le(rec, 68);
                let name_len = read_u16_le(rec, 72) as usize;
                let name_off = read_u16_le(rec, 74) as usize;
                if name_off + name_len <= record_len {
                    on_record(ParsedUsnRecord {
                        frn,
                        parent_frn,
                        usn,
                        reason,
                        file_attributes,
                        name_utf16_bytes: &rec[name_off..name_off + name_len],
                    });
                }
            }
            _ => {}
        }

        offset += record_len;
    }

    Some(next_cursor)
}
