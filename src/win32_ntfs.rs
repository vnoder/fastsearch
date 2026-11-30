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
pub const FSCTL_CREATE_USN_JOURNAL: u32 = 0x0009_00E7;
pub const FSCTL_QUERY_USN_JOURNAL: u32 = 0x0009_00F4;

pub const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x0000_0010;
pub const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

pub const FILE_LIST_DIRECTORY: u32 = 0x0000_0001;
pub const FILE_READ_ATTRIBUTES: u32 = 0x0000_0080;
pub const ERROR_NO_MORE_FILES: i32 = 18;

/// `FILE_INFO_BY_HANDLE_CLASS` values used for ReFS directory walks.
const FILE_ID_INFO_CLASS: u32 = 0x12;
const FILE_ID_EXTD_DIRECTORY_INFO_CLASS: u32 = 0x13;

/// Filesystem flavour of a mounted volume, as reported by `GetVolumeInformationW`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VolumeKind {
    #[default]
    Ntfs,
    Refs,
    Other,
}

impl VolumeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ntfs => "NTFS",
            Self::Refs => "ReFS",
            Self::Other => "unknown",
        }
    }

    /// Classifies a `GetVolumeInformationW` filesystem name.
    pub fn classify(name: &str) -> Self {
        if name.eq_ignore_ascii_case("NTFS") {
            Self::Ntfs
        } else if name.eq_ignore_ascii_case("ReFS") {
            Self::Refs
        } else {
            Self::Other
        }
    }
}

pub const USN_REASON_FILE_CREATE: u32 = 0x0000_0100;
pub const USN_REASON_FILE_DELETE: u32 = 0x0000_0200;
pub const USN_REASON_RENAME_OLD_NAME: u32 = 0x0000_1000;
pub const USN_REASON_RENAME_NEW_NAME: u32 = 0x0000_2000;
pub const USN_REASON_BASIC_INFO_CHANGE: u32 = 0x0000_8000;
pub const USN_REASON_HARD_LINK_CHANGE: u32 = 0x0001_0000;
pub const USN_REASON_CLOSE: u32 = 0x8000_0000;

/// NTFS root directory file reference number lower 48-bit index is always 5.
pub const NTFS_ROOT_INDEX: u64 = 5;

/// ReFS root directory object ID (`REFS_ROOT_DIRECTORY_ID`).
pub const REFS_ROOT_DIRECTORY_ID: u64 = 0x600;

/// ReFS 128-bit file ID, in the byte order it appears on disk.
///
/// `USN_RECORD_V3` stores two 8-byte halves: the first (offset `0x08`) is the
/// per-directory entry ordinal, the second (`0x10`) is the creation-directory
/// object ID. Reading it as a native `u128` swaps these conceptually, so keep
/// them as two named halves. NTFS records are widened with `high = 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FileId128 {
    /// First 8 bytes on disk: per-directory entry ordinal.
    pub low: u64,
    /// Second 8 bytes on disk: creation-directory OID (0 for NTFS).
    pub high: u64,
}

impl FileId128 {
    pub const fn from_u64(value: u64) -> Self {
        Self { low: value, high: 0 }
    }

    pub const fn to_u128(self) -> u128 {
        ((self.high as u128) << 64) | (self.low as u128)
    }

    pub const fn from_u128(value: u128) -> Self {
        Self {
            low: value as u64,
            high: (value >> 64) as u64,
        }
    }

    /// ReFS addresses a directory's own entry with ordinal 0.
    pub const fn is_directory_self_reference(self) -> bool {
        self.low == 0
    }
}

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
#[derive(Debug, Clone, Copy, Default)]
pub struct CreateUsnJournalData {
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

/// `MFT_ENUM_DATA_V1` — the ReFS-capable variant of [`MftEnumDataV0`].
///
/// `max_major_version = 3` asks the filesystem for `USN_RECORD_V3` records
/// (128-bit file IDs). On NTFS this still returns V2 records.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct MftEnumDataV1 {
    pub start_file_reference_number: u64,
    pub low_usn: i64,
    pub high_usn: i64,
    pub min_major_version: u16,
    pub max_major_version: u16,
}

/// `READ_USN_JOURNAL_DATA_V1` — the ReFS-capable variant of
/// [`ReadUsnJournalDataV0`].
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ReadUsnJournalDataV1 {
    pub start_usn: i64,
    pub reason_mask: u32,
    pub return_only_on_close: u32,
    pub timeout: u64,
    pub bytes_to_wait_for: u64,
    pub usn_journal_id: u64,
    pub min_major_version: u16,
    pub max_major_version: u16,
}

/// Input buffer for `FSCTL_ENUM_USN_DATA`, selected by volume flavour.
#[derive(Debug, Clone, Copy)]
pub enum MftEnumData {
    V0(MftEnumDataV0),
    V1(MftEnumDataV1),
}

impl MftEnumData {
    /// ReFS needs `MFT_ENUM_DATA_V1` with a version range that allows V3
    /// records; NTFS keeps the legacy V0 buffer.
    pub fn for_volume(kind: VolumeKind, start_file_reference_number: u64) -> Self {
        match kind {
            VolumeKind::Refs => Self::V1(MftEnumDataV1 {
                start_file_reference_number,
                low_usn: 0,
                high_usn: i64::MAX,
                min_major_version: 2,
                max_major_version: 3,
            }),
            _ => Self::V0(MftEnumDataV0 {
                start_file_reference_number,
                low_usn: 0,
                high_usn: i64::MAX,
            }),
        }
    }

    pub fn start_file_reference_number(&self) -> u64 {
        match self {
            Self::V0(d) => d.start_file_reference_number,
            Self::V1(d) => d.start_file_reference_number,
        }
    }

    pub fn set_start_file_reference_number(&mut self, value: u64) {
        match self {
            Self::V0(d) => d.start_file_reference_number = value,
            Self::V1(d) => d.start_file_reference_number = value,
        }
    }
}

/// Input buffer for `FSCTL_READ_USN_JOURNAL`, selected by volume flavour.
#[derive(Debug, Clone, Copy)]
pub enum ReadUsnJournalData {
    V0(ReadUsnJournalDataV0),
    V1(ReadUsnJournalDataV1),
}

impl ReadUsnJournalData {
    pub fn for_volume(
        kind: VolumeKind,
        start_usn: i64,
        reason_mask: u32,
        usn_journal_id: u64,
        bytes_to_wait_for: u64,
    ) -> Self {
        match kind {
            VolumeKind::Refs => Self::V1(ReadUsnJournalDataV1 {
                start_usn,
                reason_mask,
                return_only_on_close: 0,
                timeout: 0,
                bytes_to_wait_for,
                usn_journal_id,
                min_major_version: 2,
                max_major_version: 3,
            }),
            _ => Self::V0(ReadUsnJournalDataV0 {
                start_usn,
                reason_mask,
                return_only_on_close: 0,
                timeout: 0,
                bytes_to_wait_for,
                usn_journal_id,
            }),
        }
    }

    pub fn start_usn(&self) -> i64 {
        match self {
            Self::V0(d) => d.start_usn,
            Self::V1(d) => d.start_usn,
        }
    }

    pub fn set_start_usn(&mut self, value: i64) {
        match self {
            Self::V0(d) => d.start_usn = value,
            Self::V1(d) => d.start_usn = value,
        }
    }

    pub fn set_bytes_to_wait_for(&mut self, value: u64) {
        match self {
            Self::V0(d) => d.bytes_to_wait_for = value,
            Self::V1(d) => d.bytes_to_wait_for = value,
        }
    }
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

    fn GetVolumeInformationW(
        lp_root_path_name: *const u16,
        lp_volume_name_buffer: *mut u16,
        n_volume_name_size: u32,
        lp_volume_serial_number: *mut u32,
        lp_maximum_component_length: *mut u32,
        lp_file_system_flags: *mut u32,
        lp_file_system_name_buffer: *mut u16,
        n_file_system_name_size: u32,
    ) -> i32;

    fn GetFileInformationByHandleEx(
        h_file: *mut c_void,
        file_information_class: u32,
        lp_file_information: *mut c_void,
        dw_buffer_size: u32,
    ) -> i32;
}

/// Reads the filesystem name for `drive` (e.g. `NTFS`, `ReFS`).
///
/// This is best-effort: any failure is reported as [`VolumeKind::Other`] so a
/// transient query error never blocks indexing.
fn query_volume_kind(drive: char) -> VolumeKind {
    let root = format!("{drive}:\\");
    let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
    let mut fs_name = [0u16; 32];
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return VolumeKind::Other;
    }
    let len = fs_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name.len());
    VolumeKind::classify(&String::from_utf16_lossy(&fs_name[..len]))
}

#[derive(Debug)]
pub struct VolumeHandle {
    handle: *mut c_void,
    pub drive_letter: char,
    volume_kind: VolumeKind,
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
            volume_kind: query_volume_kind(drive),
        })
    }

    /// Filesystem flavour detected when the handle was opened.
    pub fn volume_kind(&self) -> VolumeKind {
        self.volume_kind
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

    /// Creates the volume's USN journal (32 MiB default is the driver floor).
    ///
    /// `fsutil usn createjournal` can report a spurious error on ReFS even when
    /// the journal is created, so callers should verify with
    /// [`Self::query_usn_journal`] afterwards.
    pub fn create_usn_journal(
        &self,
        maximum_size: u64,
        allocation_delta: u64,
    ) -> Result<(), NtfsError> {
        let data = CreateUsnJournalData {
            maximum_size,
            allocation_delta,
        };
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                FSCTL_CREATE_USN_JOURNAL,
                (&raw const data).cast::<c_void>(),
                size_of::<CreateUsnJournalData>() as u32,
                null_mut(),
                0,
                &raw mut bytes_returned,
                null_mut(),
            )
        };
        if ok == 0 {
            return Err(self.map_last_error());
        }
        Ok(())
    }

    /// Reads one batch of MFT entries starting at `enum_data.start_file_reference_number`.
    /// Returns `Ok(Some(bytes_returned))` if data was written into `buf`,
    /// or `Ok(None)` when `ERROR_HANDLE_EOF` is reached.
    pub fn enum_usn_data(
        &self,
        enum_data: &MftEnumData,
        buf: &mut [u8],
    ) -> Result<Option<usize>, NtfsError> {
        let (in_ptr, in_size) = match enum_data {
            MftEnumData::V0(d) => (
                (d as *const MftEnumDataV0).cast::<c_void>(),
                size_of::<MftEnumDataV0>() as u32,
            ),
            MftEnumData::V1(d) => (
                (d as *const MftEnumDataV1).cast::<c_void>(),
                size_of::<MftEnumDataV1>() as u32,
            ),
        };
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                FSCTL_ENUM_USN_DATA,
                in_ptr,
                in_size,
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
        read_data: &ReadUsnJournalData,
        buf: &mut [u8],
    ) -> Result<Option<usize>, NtfsError> {
        let (in_ptr, in_size) = match read_data {
            ReadUsnJournalData::V0(d) => (
                (d as *const ReadUsnJournalDataV0).cast::<c_void>(),
                size_of::<ReadUsnJournalDataV0>() as u32,
            ),
            ReadUsnJournalData::V1(d) => (
                (d as *const ReadUsnJournalDataV1).cast::<c_void>(),
                size_of::<ReadUsnJournalDataV1>() as u32,
            ),
        };
        let mut bytes_returned: u32 = 0;
        let ok = unsafe {
            DeviceIoControl(
                self.handle,
                FSCTL_READ_USN_JOURNAL,
                in_ptr,
                in_size,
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

/// One entry returned by `FileIdExtdDirectoryInfo` during a ReFS directory walk.
#[derive(Debug, Clone)]
pub struct DirEntryInfo {
    pub file_id: FileId128,
    pub attributes: u32,
    pub name: String,
}

impl DirEntryInfo {
    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.attributes & FILE_ATTRIBUTE_DIRECTORY) != 0
    }

    #[inline]
    pub fn is_reparse_point(&self) -> bool {
        (self.attributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
}

/// Directory handle used for `FileIdExtdDirectoryInfo` enumeration.
///
/// Unlike `FindFirstFileW`, this returns the full 128-bit `FILE_ID_128` on ReFS
/// as well as the 64-bit ID on NTFS.
pub struct DirectoryHandle {
    handle: *mut c_void,
}

impl Drop for DirectoryHandle {
    fn drop(&mut self) {
        if !self.handle.is_null() && self.handle != INVALID_HANDLE_VALUE {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

impl DirectoryHandle {
    pub fn open(path: &str) -> Result<Self, NtfsError> {
        let widened = if path.len() >= 248 && !path.starts_with("\\\\?\\") {
            format!("\\\\?\\{path}")
        } else {
            path.to_string()
        };
        let wide: Vec<u16> = widened.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            return Err(NtfsError::from(io::Error::last_os_error()));
        }
        Ok(Self { handle })
    }

    /// Full 128-bit ID of the directory itself.
    pub fn file_id(&self) -> Result<FileId128, NtfsError> {
        #[repr(C)]
        #[derive(Default)]
        struct FileIdInfo {
            volume_serial_number: u64,
            file_id: [u8; 16],
        }

        let mut info = FileIdInfo::default();
        let ok = unsafe {
            GetFileInformationByHandleEx(
                self.handle,
                FILE_ID_INFO_CLASS,
                (&raw mut info).cast::<c_void>(),
                size_of::<FileIdInfo>() as u32,
            )
        };
        if ok == 0 {
            return Err(NtfsError::from(io::Error::last_os_error()));
        }
        Ok(FileId128 {
            low: u64::from_le_bytes(info.file_id[0..8].try_into().unwrap()),
            high: u64::from_le_bytes(info.file_id[8..16].try_into().unwrap()),
        })
    }

    /// Reads one buffered batch of `FILE_ID_EXTD_DIR_INFO` entries.
    /// `Ok(None)` means the directory is exhausted.
    pub fn read_directory_batch(
        &self,
        buf: &mut [u8],
    ) -> Result<Option<Vec<DirEntryInfo>>, NtfsError> {
        let ok = unsafe {
            GetFileInformationByHandleEx(
                self.handle,
                FILE_ID_EXTD_DIRECTORY_INFO_CLASS,
                buf.as_mut_ptr().cast::<c_void>(),
                buf.len() as u32,
            )
        };
        if ok == 0 {
            let code = unsafe { GetLastError() } as i32;
            if code == ERROR_NO_MORE_FILES {
                return Ok(None);
            }
            return Err(NtfsError::from(io::Error::from_raw_os_error(code)));
        }

        let mut entries = Vec::new();
        let mut off = 0usize;
        // FILE_ID_EXTD_DIR_INFO: header is 88 bytes, FileName follows.
        while off + 88 <= buf.len() {
            let next = read_u32_le(buf, off) as usize;
            let attributes = read_u32_le(buf, off + 56);
            let name_len = read_u32_le(buf, off + 60) as usize;
            let name_off = off + 88;
            if name_off + name_len > buf.len() {
                break;
            }
            let file_id = FileId128 {
                low: read_u64_le(buf, off + 72),
                high: read_u64_le(buf, off + 80),
            };
            let name = decode_utf16le(&buf[name_off..name_off + name_len]);
            if !name.is_empty() {
                entries.push(DirEntryInfo {
                    file_id,
                    attributes,
                    name,
                });
            }
            if next == 0 {
                break;
            }
            off += next;
        }

        if entries.is_empty() {
            Ok(None)
        } else {
            Ok(Some(entries))
        }
    }
}

/// Decodes UTF-16LE bytes, replacing unpaired surrogates.
fn decode_utf16le(bytes: &[u8]) -> String {
    let units = bytes
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]));
    std::char::decode_utf16(units)
        .map(|ch| ch.unwrap_or('\u{FFFD}'))
        .collect()
}

/// Zero-copy parsed view over a `USN_RECORD_V2` or `USN_RECORD_V3` inside an I/O buffer.
#[derive(Debug, Clone, Copy)]
pub struct ParsedUsnRecord<'a> {
    /// Low 64-bit half (NTFS FRN, or ReFS entry ordinal).
    pub frn: u64,
    /// Low 64-bit half of the parent reference.
    pub parent_frn: u64,
    /// High 64-bit half of the file ID (ReFS creation-directory OID, 0 on NTFS).
    pub frn_high: u64,
    /// High 64-bit half of the parent ID (ReFS parent OID, 0 on NTFS).
    pub parent_frn_high: u64,
    /// On-disk record version: 2 for NTFS, 3 for ReFS.
    pub major_version: u16,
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

    /// Full 128-bit file ID (NTFS records widen with `high = 0`).
    #[inline]
    pub fn file_id(&self) -> FileId128 {
        FileId128 {
            low: self.frn,
            high: self.frn_high,
        }
    }

    /// Full 128-bit parent ID (NTFS records widen with `high = 0`).
    #[inline]
    pub fn parent_file_id(&self) -> FileId128 {
        FileId128 {
            low: self.parent_frn,
            high: self.parent_frn_high,
        }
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
                        frn_high: 0,
                        parent_frn_high: 0,
                        major_version,
                        usn,
                        reason,
                        file_attributes,
                        name_utf16_bytes: &rec[name_off..name_off + name_len],
                    });
                }
            }
            // USN_RECORD_V3 header is 0x50 (80) bytes including the 4-byte name.
            3 if record_len >= 80 => {
                let frn = read_u64_le(rec, 8);
                let frn_high = read_u64_le(rec, 16);
                let parent_frn = read_u64_le(rec, 24);
                let parent_frn_high = read_u64_le(rec, 32);
                let usn = read_i64_le(rec, 40);
                let reason = read_u32_le(rec, 56);
                let file_attributes = read_u32_le(rec, 68);
                let name_len = read_u16_le(rec, 72) as usize;
                let name_off = read_u16_le(rec, 74) as usize;
                if name_off + name_len <= record_len {
                    on_record(ParsedUsnRecord {
                        frn,
                        parent_frn,
                        frn_high,
                        parent_frn_high,
                        major_version,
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

/// Returns the `MajorVersion` of the first record in a USN output buffer.
///
/// ReFS volumes answer with V3 records, NTFS with V2. This is used only for
/// diagnostics; the parser itself handles both layouts.
pub fn first_usn_record_major_version(buf: &[u8]) -> Option<u16> {
    // 8-byte next cursor, then RecordLength (u32) + MajorVersion (u16).
    if buf.len() < 14 {
        return None;
    }
    let record_len = read_u32_le(buf, 8) as usize;
    if record_len < 14 || 8 + record_len > buf.len() {
        return None;
    }
    Some(read_u16_le(buf, 12))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refs_control_structs_have_windows_layout() {
        // MFT_ENUM_DATA_V1: ULONGLONG + 2*USN + 2*USHORT, padded to 8 bytes.
        assert_eq!(size_of::<MftEnumDataV1>(), 32);
        // READ_USN_JOURNAL_DATA_V1: 6*8/4-byte fields + 2 version words, padded.
        assert_eq!(size_of::<ReadUsnJournalDataV1>(), 48);
        // Legacy buffers keep their existing size.
        assert_eq!(size_of::<MftEnumDataV0>(), 24);
        assert_eq!(size_of::<ReadUsnJournalDataV0>(), 40);
    }

    #[test]
    fn volume_kind_classification_is_case_insensitive() {
        assert_eq!(VolumeKind::classify("NTFS"), VolumeKind::Ntfs);
        assert_eq!(VolumeKind::classify("refs"), VolumeKind::Refs);
        assert_eq!(VolumeKind::classify("ReFS"), VolumeKind::Refs);
        assert_eq!(VolumeKind::classify("FAT32"), VolumeKind::Other);
    }

    #[test]
    fn refs_volume_uses_v1_buffers() {
        let enum_data = MftEnumData::for_volume(VolumeKind::Refs, 7);
        match enum_data {
            MftEnumData::V1(d) => {
                assert_eq!(d.start_file_reference_number, 7);
                assert_eq!(d.max_major_version, 3);
            }
            MftEnumData::V0(_) => panic!("ReFS must use MFT_ENUM_DATA_V1"),
        }

        let read_data =
            ReadUsnJournalData::for_volume(VolumeKind::Refs, 42, 0xFF, 0xABCD, 0);
        match read_data {
            ReadUsnJournalData::V1(d) => {
                assert_eq!(d.start_usn, 42);
                assert_eq!(d.max_major_version, 3);
            }
            ReadUsnJournalData::V0(_) => panic!("ReFS must use READ_USN_JOURNAL_DATA_V1"),
        }
    }

    fn build_v3_record(
        frn_low: u64,
        frn_high: u64,
        parent_low: u64,
        parent_high: u64,
        name: &str,
        reason: u32,
        attrs: u32,
    ) -> Vec<u8> {
        let name_utf16: Vec<u16> = name.encode_utf16().collect();
        let name_bytes = name_utf16.len() * 2;
        let raw_len = 76 + name_bytes;
        let aligned_len = (raw_len + 7) & !7;

        let mut rec = vec![0u8; aligned_len];
        rec[0..4].copy_from_slice(&(aligned_len as u32).to_le_bytes());
        rec[4..6].copy_from_slice(&3u16.to_le_bytes());
        rec[8..16].copy_from_slice(&frn_low.to_le_bytes());
        rec[16..24].copy_from_slice(&frn_high.to_le_bytes());
        rec[24..32].copy_from_slice(&parent_low.to_le_bytes());
        rec[32..40].copy_from_slice(&parent_high.to_le_bytes());
        rec[40..48].copy_from_slice(&1234i64.to_le_bytes());
        rec[56..60].copy_from_slice(&reason.to_le_bytes());
        rec[68..72].copy_from_slice(&attrs.to_le_bytes());
        rec[72..74].copy_from_slice(&(name_bytes as u16).to_le_bytes());
        rec[74..76].copy_from_slice(&76u16.to_le_bytes());
        for (idx, code) in name_utf16.iter().enumerate() {
            rec[76 + idx * 2..76 + idx * 2 + 2].copy_from_slice(&code.to_le_bytes());
        }
        rec
    }

    #[test]
    fn parses_v3_file_id_halves() {
        // A directory record: ordinal 0 in its own OID (0x70c), parent OID 0x705.
        let rec = build_v3_record(
            0,
            0x70C,
            0,
            0x705,
            "Projects",
            USN_REASON_FILE_CREATE,
            FILE_ATTRIBUTE_DIRECTORY,
        );
        let mut buf = 0u64.to_le_bytes().to_vec();
        buf.extend_from_slice(&rec);

        let mut got = Vec::new();
        let next = parse_usn_buffer(&buf, |r| got.push(r));
        assert_eq!(next, Some(0));
        assert_eq!(got.len(), 1);

        let r = got[0];
        assert_eq!(r.major_version, 3);
        assert_eq!(r.file_id(), FileId128 { low: 0, high: 0x70C });
        assert_eq!(r.parent_file_id(), FileId128 { low: 0, high: 0x705 });
        assert!(r.file_id().is_directory_self_reference());
        assert!(r.is_dir());
        assert_eq!(r.file_id().to_u128(), 0x70C_u128 << 64);

        let mut name = String::new();
        r.decode_name_into(&mut name);
        assert_eq!(name, "Projects");
    }

    #[test]
    fn v3_record_keeps_both_halves_for_files() {
        // A file: ordinal 42 in creation directory 0x600, currently in 0x612.
        let rec = build_v3_record(42, 0x600, 0, 0x612, "report.txt", 0, 0);
        let mut buf = 7u64.to_le_bytes().to_vec();
        buf.extend_from_slice(&rec);

        let mut got = Vec::new();
        let _ = parse_usn_buffer(&buf, |r| got.push(r));
        assert_eq!(got.len(), 1);
        assert_eq!(
            got[0].file_id(),
            FileId128 {
                low: 42,
                high: 0x600
            }
        );
        assert_eq!(
            got[0].parent_file_id(),
            FileId128 {
                low: 0,
                high: 0x612
            }
        );
        assert!(!got[0].file_id().is_directory_self_reference());
    }

    #[test]
    fn unknown_record_version_is_skipped() {
        let mut rec = build_v3_record(1, 2, 0, 3, "x", 0, 0);
        rec[4..6].copy_from_slice(&4u16.to_le_bytes());
        let mut buf = 0u64.to_le_bytes().to_vec();
        buf.extend_from_slice(&rec);

        let mut count = 0;
        let _ = parse_usn_buffer(&buf, |_| count += 1);
        assert_eq!(count, 0);
    }

    #[test]
    fn file_id_conversions_round_trip() {
        let id = FileId128 {
            low: 0x1122_3344_5566_7788,
            high: 0x99AA_BBCC_DDEE_FF00,
        };
        assert_eq!(FileId128::from_u128(id.to_u128()), id);
        assert_eq!(FileId128::from_u64(7).high, 0);
        assert!(!FileId128::from_u64(7).is_directory_self_reference());
    }

    #[test]
    fn first_record_version_is_read_from_buffer() {
        let mut buf = vec![0u8; 8 + 80];
        buf[0..8].copy_from_slice(&123u64.to_le_bytes());
        buf[8..12].copy_from_slice(&80u32.to_le_bytes());
        buf[12..14].copy_from_slice(&3u16.to_le_bytes());
        assert_eq!(first_usn_record_major_version(&buf), Some(3));

        assert_eq!(first_usn_record_major_version(&[0u8; 10]), None);
    }
}
