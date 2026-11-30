use fastsearch::win32_ntfs::{
    MftEnumData, MftEnumDataV0, ReadUsnJournalData, VolumeHandle, VolumeKind,
    first_usn_record_major_version, parse_usn_buffer,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let drive = args
        .iter()
        .find(|a| !a.starts_with("--"))
        .and_then(|s| s.chars().next())
        .unwrap_or('R')
        .to_ascii_uppercase();

    let handle = match VolumeHandle::open(drive) {
        Ok(h) => h,
        Err(e) => {
            eprintln!("open {drive}: {e}");
            return;
        }
    };
    println!("volume kind: {:?}", handle.volume_kind());

    if args.iter().any(|a| a == "--create-journal") {
        match handle.create_usn_journal(32 * 1024 * 1024, 0) {
            Ok(()) => println!("create_usn_journal: ok"),
            Err(e) => println!("create_usn_journal: ERR {e}"),
        }
        match handle.query_usn_journal() {
            Ok(j) => println!(
                "query_usn_journal: id={:#x} first={} next={} max_size={:#x}",
                j.usn_journal_id, j.first_usn, j.next_usn, j.maximum_size
            ),
            Err(e) => println!("query_usn_journal: ERR {e}"),
        }
        return;
    }

    match handle.query_ntfs_volume_data() {
        Ok(v) => println!(
            "query_ntfs_volume_data: ok (bytes_per_frs={})",
            v.bytes_per_file_record_segment
        ),
        Err(e) => println!("query_ntfs_volume_data: ERR {e}"),
    }

    let journal = match handle.query_usn_journal() {
        Ok(j) => {
            println!(
                "query_usn_journal: id={:#x} first={} next={} max_size={:#x}",
                j.usn_journal_id, j.first_usn, j.next_usn, j.maximum_size
            );
            j
        }
        Err(e) => {
            println!("query_usn_journal: ERR {e}");
            return;
        }
    };

    let mut buf = vec![0u8; 1024 * 1024];
    let probes = [
        (
            "enum V0",
            MftEnumData::V0(MftEnumDataV0 {
                start_file_reference_number: 0,
                low_usn: 0,
                high_usn: i64::MAX,
            }),
        ),
        ("enum V1 (2..=3)", MftEnumData::for_volume(VolumeKind::Refs, 0)),
    ];
    for (label, data) in probes {
        match handle.enum_usn_data(&data, &mut buf) {
            Ok(Some(n)) => {
                let major = first_usn_record_major_version(&buf[..n]);
                let mut records = 0usize;
                let mut versions = [0usize; 5];
                parse_usn_buffer(&buf[..n], |rec| {
                    records += 1;
                    versions[rec.major_version as usize] += 1;
                });
                println!(
                    "{label}: ok bytes={n} first_major={major:?} records={records} versions={versions:?}"
                );
            }
            Ok(None) => println!("{label}: EOF"),
            Err(e) => println!("{label}: ERR {e}"),
        }
    }

    let start = journal.first_usn;
    let mut read_data = ReadUsnJournalData::for_volume(
        VolumeKind::Refs,
        start,
        u32::MAX,
        journal.usn_journal_id,
        0,
    );
    match handle.read_usn_journal(&read_data, &mut buf) {
        Ok(Some(n)) => {
            let major = first_usn_record_major_version(&buf[..n]);
            let mut records = 0usize;
            let mut versions = [0usize; 5];
            parse_usn_buffer(&buf[..n], |rec| {
                records += 1;
                versions[rec.major_version as usize] += 1;
            });
            println!(
                "read V1 from first_usn={start}: ok bytes={n} first_major={major:?} records={records} versions={versions:?}"
            );
        }
        Ok(None) => println!("read V1 from first_usn={start}: EOF"),
        Err(e) => println!("read V1 from first_usn={start}: ERR {e}"),
    }

    read_data.set_start_usn(journal.first_usn);
    println!("probe done");
}
