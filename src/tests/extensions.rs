use super::*;

fn rtc_a() -> Option<RtcTime> {
    Some(RtcTime {
        date: (2024, 2, 29),
        time: (23, 59, 59),
        milliseconds: 990,
        utc_offset_minutes: Some(-210),
    })
}
fn rtc_b() -> Option<RtcTime> {
    Some(RtcTime {
        date: (2026, 1, 2),
        time: (4, 5, 6),
        milliseconds: 120,
        utc_offset_minutes: Some(480),
    })
}

#[test]
fn injected_clock_roundtrips_creation_and_in_place_modification() {
    let mut bad = rtc_a().unwrap();
    bad.date = (2100, 2, 29);
    assert_eq!(bad.encode(), None);
    bad.date = (2000, 2, 29);
    bad.utc_offset_minutes = Some(1);
    assert_eq!(bad.encode(), None);
    let start = rtc_a().unwrap().encode().unwrap();
    let end = rtc_b().unwrap().encode().unwrap();
    assert_eq!((start.ten_millis, start.utc_offset), (199, 0xf2));
    assert_eq!(end.utc_offset, 0xa0);
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let sector = &mut [0; 512];
            let s = &mut Scratch::new(sector);
            let mut fs = fault_fixture(kind, s).await;
            fs.set_clock(rtc_a);
            fs.create_dir_all("dir", s).await.unwrap();
            let mut f = fs.create("dir/test", s).await.unwrap();
            fs.append(&mut f, b"abc", s).await.unwrap();
            fs.set_clock(rtc_b);
            fs.seek(&mut f, 0).unwrap();
            fs.write(&mut f, b"z", s).await.unwrap();
            fs.flush(s).await.unwrap();
            let mut fs = FileSystem::mount(fs.into_device(), s).await.unwrap();
            let entry = fs.lookup("dir/test", s).await.unwrap();
            assert_eq!(entry.created.date_time, start.date_time);
            assert_eq!(entry.created.ten_millis, 199);
            assert_eq!(entry.modified.date_time, end.date_time);
            assert_eq!(
                fs.lookup("dir", s).await.unwrap().created.date_time,
                start.date_time
            );
            if kind == FileSystemType::ExFat {
                assert_eq!(entry.created, start);
                assert_eq!(entry.modified, end);
            } else {
                assert_eq!(entry.modified.ten_millis, 0);
                assert_eq!(entry.created.utc_offset, 0);
            }
        }
    })
}

#[cfg(feature = "blocking")]
#[test]
fn blocking_format_and_roundtrip_on_both_filesystems() {
    struct SyncDisk(std::vec::Vec<[u8; 512]>);
    impl blocking::BlockDevice for SyncDisk {
        type Error = ();
        fn sector_size(&self) -> usize {
            512
        }
        fn sector_count(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), ()> {
            out.copy_from_slice(&self.0[lba as usize]);
            Ok(())
        }
        fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), ()> {
            self.0[lba as usize].copy_from_slice(data);
            Ok(())
        }
        fn flush(&mut self) -> Result<(), ()> {
            Ok(())
        }
    }
    for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
        let mut disk = SyncDisk(std::vec![[0;512];70001]);
        let sector = &mut [0; 512];
        let s = &mut Scratch::new(sector);
        let w = &mut Workspace::new();
        blocking::quick_format(&mut disk, s, kind, |_, _| {}).unwrap();
        let mut fs = blocking::FileSystem::mount_as(&mut disk, s, kind).unwrap();
        fs.set_clock(rtc_a);
        let mut sd = fs.session(s, w);
        sd.create_dir_all("dir").unwrap();
        sd.write("dir/log", "abc").unwrap();
        let mut f = sd.open_append("dir/log").unwrap();
        f.write_all(b"d").unwrap();
        f.close().unwrap();
        let mut fs = blocking::FileSystem::mount(fs.into_device(), s).unwrap();
        assert_eq!(
            fs.session(s, w).read_str("dir/log", &mut [0; 4]).unwrap(),
            "abcd"
        );
    }
}

#[cfg(feature = "cache")]
#[test]
fn exclusive_levels_promote_and_retry_dirty_evictions() {
    use crate::cache::*;
    block_on_ready(async {
        let sector = &mut [0; 512];
        let s = &mut Scratch::new(sector);
        let mut disk = fault_fixture(FileSystemType::ExFat, s).await.into_device();
        let l1 = &mut [CacheLine::<512>::EMPTY];
        let l2 = &mut [CacheLine::<512>::EMPTY];
        disk.fail_flush = Some(disk.flushes + 1);
        let mut c = CachedDevice::new(&mut disk, l1, l2, WritePolicy::Back).unwrap();
        c.write_sector(91, &[1; 512]).await.unwrap();
        c.write_sector(92, &[2; 512]).await.unwrap();
        let mut buf = [0; 512];
        c.read_sector(91, &mut buf).await.unwrap();
        c.read_sector(91, &mut buf).await.unwrap();
        assert_eq!(buf, [1; 512]);
        assert_eq!((c.stats().l1_hits, c.stats().l2_hits), (1, 1));
        c.write_sector(93, &[3; 512]).await.unwrap();
        assert_eq!(c.stats().writebacks, 1);
        assert!(c.flush().await.is_err());
        assert_eq!(c.dirty_lines(), 2);
        let mut c = c.try_into_inner().err().unwrap();
        c.flush().await.unwrap();
        let disk = c.try_into_inner().ok().unwrap();
        assert_eq!(disk.media.0[92], [2; 512]);
        assert_eq!(disk.media.0[93], [3; 512]);
        disk.reject_lba = Some(91);
        let mut c = CachedDevice::new(disk, l1, &mut [], WritePolicy::Back).unwrap();
        c.write_sector(91, &[4; 512]).await.unwrap();
        assert!(c.write_sector(92, &[5; 512]).await.is_err());
        assert_eq!(c.dirty_lines(), 1);
        c.read_sector(91, &mut buf).await.unwrap();
        assert_eq!(buf, [4; 512]);
    })
}

#[cfg(feature = "cache")]
#[test]
fn cache_policies_survive_filesystem_remount() {
    use crate::cache::*;
    block_on_ready(async {
        for policy in [WritePolicy::Through, WritePolicy::Back] {
            let sector = &mut [0; 512];
            let s = &mut Scratch::new(sector);
            let mut disk = fault_fixture(FileSystemType::Fat32, s).await.into_device();
            let l1 = &mut [const { CacheLine::<512>::EMPTY }; 2];
            let l2 = &mut [const { CacheLine::<512>::EMPTY }; 3];
            let c = CachedDevice::new(&mut disk, l1, l2, policy).unwrap();
            let mut fs = FileSystem::mount(c, s).await.unwrap();
            fs.session(s, &mut Workspace::new())
                .write("log", [5; 1600])
                .await
                .unwrap();
            let mut c = fs.into_device();
            c.invalidate().await.unwrap();
            let mut fs = FileSystem::mount(c.try_into_inner().ok().unwrap(), s)
                .await
                .unwrap();
            assert_eq!(
                fs.session(s, &mut Workspace::new())
                    .read("log", &mut [0; 1600])
                    .await
                    .unwrap(),
                &[5; 1600]
            );
        }
    })
}

#[cfg(feature = "vfs")]
#[test]
fn namespace_routes_distinct_volumes_and_protects_mounts() {
    use crate::vfs::{MountError, Namespace, Vfs};
    block_on_ready(async {
        let sector = &mut [0; 512];
        let a = &mut Scratch::new(sector);
        let sector = &mut [0; 512];
        let b = &mut Scratch::new(sector);
        let mut ex = fault_fixture(FileSystemType::ExFat, a).await;
        let mut fat = fault_fixture(FileSystemType::Fat32, b).await;
        let wa = &mut Workspace::new();
        let mut one = ex.session(a, wa);
        let wb = &mut Workspace::new();
        let mut two = fat.session(b, wb);
        let mut ns = Namespace::new(("sd", &mut one), ("flash", &mut two)).unwrap();
        ns.write("/sd/config", b"first").await.unwrap();
        ns.write("flash//config", b"second").await.unwrap();
        ns.append("sd/config", b"!").await.unwrap();
        let mut data = [0; 6];
        assert_eq!(ns.read_at("sd/config", 0, &mut data).await.unwrap(), 6);
        assert_eq!(&data, b"first!");
        assert_eq!(ns.read_at("flash/config", 0, &mut data).await.unwrap(), 6);
        assert_eq!(&data, b"second");
        assert_eq!(ns.remove("/sd/").await, Err(MountError::MountPoint));
        assert_eq!(
            ns.remove("/sd/../flash/config").await,
            Err(MountError::InvalidPath)
        );
        assert_eq!(
            ns.remove("/sdcard/config").await,
            Err(MountError::NotMounted)
        );
        assert_eq!(
            ns.remove("/flash/missing").await,
            Err(MountError::Second(Error::PathNotFound))
        );
        let mut names = std::vec::Vec::new();
        for path in ["/", "/sd"] {
            ns.read_dir(path, &mut [0; 32], |name, _| {
                names.push(std::string::String::from(name));
                true
            })
            .await
            .unwrap();
        }
        assert_eq!(names, ["sd", "flash", "config"]);
        ns.flush().await.unwrap();
    })
}

#[cfg(feature = "transaction")]
mod transactions {
    use super::*;
    use crate::transaction::{Record, Transaction, TxError};
    use ::core::cell::Cell;

    // Both transports share one failure counter. Successful writes remain
    // visible after reset. A failed write or flush stops the current attempt.
    struct Cut<'a> {
        disk: Mem,
        remaining: &'a Cell<usize>,
    }
    impl Cut<'_> {
        fn step(&self) -> Result<(), ()> {
            let next = self.remaining.get().checked_sub(1).ok_or(())?;
            self.remaining.set(next);
            Ok(())
        }
    }
    impl AsyncBlockDevice for Cut<'_> {
        type Error = ();
        fn sector_size(&self) -> usize {
            512
        }
        fn sector_count(&self) -> u64 {
            self.disk.sector_count()
        }
        fn atomic_sector_writes(&self) -> bool {
            true
        }
        async fn read_sector(&mut self, lba: u64, b: &mut [u8]) -> Result<(), ()> {
            self.disk.read_sector(lba, b).await
        }
        async fn write_sector(&mut self, lba: u64, b: &[u8]) -> Result<(), ()> {
            self.step()?;
            self.disk.write_sector(lba, b).await
        }
        async fn flush(&mut self) -> Result<(), ()> {
            self.step()
        }
    }

    #[test]
    fn every_interruption_leaves_old_or_new_pair_after_recovery() {
        block_on_ready(async {
            for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
                let mut success = false;
                for cut in 0..80 {
                    let mut sector = [0; 512];
                    let s = &mut Scratch::new(&mut sector);
                    let w = &mut Workspace::new();
                    let mut fs = fault_fixture(kind, s).await;
                    let mut sd = fs.session(s, w);
                    sd.write("a", "old").await.unwrap();
                    sd.write("b", "old").await.unwrap();
                    let remaining = Cell::new(usize::MAX);
                    let mut data = Cut {
                        disk: fs.into_device().media,
                        remaining: &remaining,
                    };
                    let mut log = Cut {
                        disk: Mem(std::vec![[0;512];34]),
                        remaining: &remaining,
                    };
                    let records = &mut [const { Record::EMPTY }; 32];
                    let header = &mut [0; 512];
                    let tx = Transaction::begin(&mut data, &mut log, 7, records, header)
                        .await
                        .unwrap();
                    remaining.set(cut);
                    let result = tx
                        .run(s, w, async |sd| {
                            sd.write("a", "new").await?;
                            sd.write("b", "new").await?;
                            assert_eq!(sd.read("a", &mut [0; 3]).await?, b"new");
                            Ok(())
                        })
                        .await;
                    remaining.set(usize::MAX);
                    let tx = Transaction::begin(&mut data, &mut log, 7, records, header)
                        .await
                        .unwrap();
                    let mut fs = FileSystem::mount(tx, s).await.unwrap();
                    let mut sd = fs.session(s, w);
                    let mut first = [0; 3];
                    let mut second = [0; 3];
                    assert_eq!(
                        sd.read("a", &mut first).await.unwrap(),
                        sd.read("b", &mut second).await.unwrap(),
                        "cut {cut}"
                    );
                    assert!(first == *b"old" || first == *b"new");
                    fs.rollback();
                    assert_eq!(log.disk.0[0], [0; 512]);
                    if result.is_ok() {
                        assert_eq!(&first, b"new");
                        success = true;
                        break;
                    }
                    assert!(matches!(
                        result,
                        Err(Error::Device(TxError::Data(()) | TxError::Log(())))
                    ));
                }
                assert!(success);
            }
        })
    }

    #[test]
    fn rollback_capacity_and_callback_errors_never_publish() {
        block_on_ready(async {
            let mut sector = [0; 512];
            let s = &mut Scratch::new(&mut sector);
            let w = &mut Workspace::new();
            let mut data = fault_fixture(FileSystemType::ExFat, s).await.into_device();
            let writes = data.writes;
            let remaining = Cell::new(usize::MAX);
            let mut log = Cut {
                disk: Mem(std::vec![[0;512];34]),
                remaining: &remaining,
            };
            let records = &mut [const { Record::EMPTY }; 32];
            let header = &mut [0; 512];
            let tx = Transaction::begin(&mut data, &mut log, 1, records, header)
                .await
                .unwrap();
            let mut fs = FileSystem::mount(tx, s).await.unwrap();
            fs.session(s, w).write("abort", "123").await.unwrap();
            fs.rollback();
            let tx = Transaction::begin(&mut data, &mut log, 1, records, header)
                .await
                .unwrap();
            let result = tx
                .run(s, w, async |sd| {
                    sd.write_new("one", "abc").await?;
                    sd.write_new("one", "xyz").await
                })
                .await;
            assert_eq!(result, Err(Error::AlreadyExists));
            let tx = Transaction::begin(&mut data, &mut log, 1, &mut records[..1], header)
                .await
                .unwrap();
            let mut fs = FileSystem::mount(tx, s).await.unwrap();
            assert_eq!(
                fs.session(s, w).write("big", [8; 2048]).await,
                Err(Error::Device(TxError::Full))
            );
            assert_eq!(fs.commit(s).await, Err(Error::Device(TxError::Aborted)));
            assert_eq!(data.writes, writes);
            assert_eq!(log.disk.0[0], [0; 512]);
        })
    }

    #[test]
    fn validate_all_journal_records_before_replaying_and_retry_recovery() {
        block_on_ready(async {
            let mut sector = [0; 512];
            let s = &mut Scratch::new(&mut sector);
            let mut data = fault_fixture(FileSystemType::Fat32, s).await.into_device();
            let remaining = Cell::new(usize::MAX);
            let mut log = Cut {
                disk: Mem(std::vec![[0;512];100]),
                remaining: &remaining,
            };
            let records = &mut [const { Record::EMPTY }; 80];
            let header = &mut [0; 512];
            let writes = data.writes;
            let tx = Transaction::begin(&mut data, &mut log, 8, records, header)
                .await
                .unwrap();
            let mut fs = FileSystem::mount(tx, s).await.unwrap();
            fs.session(s, &mut Workspace::new())
                .write("test", std::vec![6;512*66])
                .await
                .unwrap();
            let n = fs.device().staged_sectors();
            assert!(n > 64);
            remaining.set(n + 4); // two address sectors, payload, flush and marker
            assert_eq!(fs.commit(s).await, Err(Error::Device(TxError::Log(()))));
            remaining.set(usize::MAX);
            assert!(matches!(
                Transaction::begin(&mut data, &mut log, 9, records, header).await,
                Err(TxError::WrongVolume)
            ));
            assert!(matches!(
                Transaction::begin(&mut data, &mut log, 8, &mut records[..4], header).await,
                Err(TxError::Full)
            ));
            log.disk.0[n + 2][0] ^= 1;
            assert!(matches!(
                Transaction::begin(&mut data, &mut log, 8, records, header).await,
                Err(TxError::CorruptLog)
            ));
            assert_eq!(data.writes, writes);
            log.disk.0[n + 2][0] ^= 1;
            data.fail_flush = Some(data.flushes + 1);
            assert!(matches!(
                Transaction::begin(&mut data, &mut log, 8, records, header).await,
                Err(TxError::Data(()))
            ));
            assert_ne!(log.disk.0[0], [0; 512]);
            let tx = Transaction::begin(&mut data, &mut log, 8, records, header)
                .await
                .unwrap();
            let mut fs = FileSystem::mount(tx, s).await.unwrap();
            let mut out = std::vec![0;512*66];
            fs.session(s, &mut Workspace::new())
                .read("test", &mut out)
                .await
                .unwrap();
            assert!(out.iter().all(|&v| v == 6));
            fs.rollback();
            assert_eq!(log.disk.0[0], [0; 512]);
        })
    }
}
