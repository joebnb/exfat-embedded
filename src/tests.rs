//! In-memory media fixtures for the allocation-free public API.

use super::*;
use crate::directory::EntrySet;
use crate::directory::codec::entry_set_checksum_step;
use crate::fs::EntryLocator;

fn block_on_ready<T>(future: impl ::core::future::Future<Output = T>) -> T {
    use ::core::task::{Context, Poll, Waker};
    let mut future = ::std::pin::pin!(future);
    let mut context = Context::from_waker(Waker::noop());
    // Fixture I/O is immediately ready, so one poll is sufficient.
    match future.as_mut().poll(&mut context) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("in-memory AsyncBlockDevice must not pend"),
    }
}

struct Mem(::std::vec::Vec<[u8; 512]>);
impl AsyncBlockDevice for Mem {
    type Error = ();
    fn sector_size(&self) -> usize {
        512
    }
    fn sector_count(&self) -> u64 {
        self.0.len() as u64
    }
    async fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), ()> {
        out.copy_from_slice(&self.0[lba as usize]);
        Ok(())
    }
    async fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), ()> {
        self.0[lba as usize].copy_from_slice(data);
        Ok(())
    }
    async fn flush(&mut self) -> Result<(), ()> {
        Ok(())
    }
}

#[test]
fn sparse_64gb_cross_cluster_readback() {
    // Materialize only nonzero sectors, never allocate the advertised card size.
    struct Sparse(::std::collections::BTreeMap<u64, [u8; 512]>, u64);
    impl AsyncBlockDevice for Sparse {
        type Error = ();
        fn sector_size(&self) -> usize {
            512
        }
        fn sector_count(&self) -> u64 {
            125_000_000
        }
        async fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), ()> {
            assert!(lba < self.sector_count());
            out.copy_from_slice(self.0.get(&lba).unwrap_or(&[0; 512]));
            Ok(())
        }
        async fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), ()> {
            assert!(lba < self.sector_count());
            self.1 += 1;
            if data.iter().all(|b| *b == 0) {
                self.0.remove(&lba);
            } else {
                self.0.insert(lba, data.try_into().unwrap());
            }
            Ok(())
        }
        async fn flush(&mut self) -> Result<(), ()> {
            Ok(())
        }
    }
    block_on_ready(async {
        let mut dev = Sparse(Default::default(), 0);
        let mut bytes = [0; 512];
        let mut scratch = Scratch::new(&mut bytes);
        dev.0.insert(26, [0xa5; 512]); // unused FAT sector
        dev.0.insert(3841, [0xa5; 512]); // second root sector
        let mut previous = 0;
        quick_format_exfat(&mut dev, &mut scratch, |done, total| {
            assert_eq!(total, 403);
            assert!(done > previous && done <= total);
            previous = done;
        })
        .await
        .unwrap();
        assert_eq!(dev.1, 403);
        assert_eq!(previous, dev.1);
        assert_eq!(dev.0.get(&26), Some(&[0xa5; 512]));
        assert!(!dev.0.contains_key(&3841));
        let mut fs = FileSystem::mount(dev, &mut scratch).await.unwrap();
        assert_eq!(fs.geometry().bytes_per_cluster(), 128 * 1024);
        assert_eq!(fs.geometry().partition.sector_count, 124_999_999);
        let mut f = fs.create("app.bin", &mut scratch).await.unwrap();
        let count = fs.geometry().bytes_per_cluster() / 4096 + 1;
        for n in 0..count {
            fs.append(&mut f, &[n as u8 + 1; 4096], &mut scratch)
                .await
                .unwrap();
        }
        let mut fs = FileSystem::mount(fs.into_device(), &mut scratch)
            .await
            .unwrap();
        let mut f = fs.open("APP.BIN", &mut scratch).await.unwrap();
        let mut buf = [0; 4096];
        for n in 0..count {
            assert_eq!(
                fs.read(&mut f, &mut buf, &mut scratch).await.unwrap(),
                buf.len()
            );
            assert!(buf.iter().all(|b| *b == n as u8 + 1));
        }
    });
}

#[test]
fn mounts_unpartitioned_volume_and_checks_its_boot_region() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];4097]);
        let mut bytes = [0; 512];
        let mut scratch = Scratch::new(&mut bytes);
        format_exfat(&mut dev, &mut scratch).await.unwrap();
        dev.0.remove(0);
        for first in [0, 12] {
            dev.0[first][64..72].fill(0);
            let checksum = boot_checksum(&dev.0[first..first + 11]);
            for word in dev.0[first + 11].chunks_exact_mut(4) {
                word.copy_from_slice(&checksum.to_le_bytes());
            }
        }
        let v = Volume::mount(&mut dev, &mut scratch).await.unwrap();
        assert_eq!(v.geometry().partition.first_lba, 0);
        dev.0[11][0] ^= 1;
        dev.0[23][0] ^= 1;
        assert!(matches!(
            Volume::mount(&mut dev, &mut scratch).await,
            Err(Error::InvalidBootSector)
        ));
    });
}

#[test]
fn publish_download_and_remount() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];4097]);
        let mut bytes = [0; 512];
        let mut scratch = Scratch::new(&mut bytes);
        format_exfat(&mut dev, &mut scratch).await.unwrap();
        let mut fs = FileSystem::mount(dev, &mut scratch).await.unwrap();
        let mut work = Workspace::new();
        let temp = ".df-part-12345678";
        fs.create_dir_all_with_workspace(temp, &mut scratch, &mut work)
            .await
            .unwrap();
        let mut f = fs
            .create_with_workspace(".df-part-12345678/flash.ini", &mut scratch, &mut work)
            .await
            .unwrap();
        fs.append(&mut f, b"[project]", &mut scratch).await.unwrap();
        fs.rename_with_workspace(temp, "job-12345678", &mut scratch, &mut work)
            .await
            .unwrap();
        let mut fs = FileSystem::mount(fs.into_device(), &mut scratch)
            .await
            .unwrap();
        assert!(matches!(
            fs.lookup(temp, &mut scratch).await,
            Err(Error::PathNotFound)
        ));
        let mut f = fs
            .open("/job-12345678/flash.ini", &mut scratch)
            .await
            .unwrap();
        let mut data = [0; 9];
        assert_eq!(fs.read(&mut f, &mut data, &mut scratch).await.unwrap(), 9);
        assert_eq!(&data, b"[project]");
        fs.create("taken", &mut scratch).await.unwrap();
        assert!(matches!(
            fs.rename("job-12345678", "TAKEN", &mut scratch).await,
            Err(Error::AlreadyExists)
        ));
        fs.rename(
            "job-12345678/flash.ini",
            "longer-than-fifteen.ini",
            &mut scratch,
        )
        .await
        .unwrap();
        fs.open("job-12345678/longer-than-fifteen.ini", &mut scratch)
            .await
            .unwrap();
    });
}

#[test]
fn format_with_reused_sector_scratch_matches_batched_format() {
    block_on_ready(async {
        // Nonzero old media catches formatter paths which omit initialization.
        let mut single = Mem(::std::vec![[0xa5; 512]; 4097]);
        let mut batched = Mem(single.0.clone());
        let mut sector = [0xcc; 512];
        let mut batch = [0xcc; 4096];
        format_exfat(&mut single, &mut Scratch::new(&mut sector))
            .await
            .unwrap();
        format_exfat(&mut batched, &mut Scratch::new(&mut batch))
            .await
            .unwrap();
        assert_eq!(single.0, batched.0);
        // The worker immediately reuses this same internal buffer to mount.
        FileSystem::mount(single, &mut Scratch::new(&mut sector))
            .await
            .unwrap();
    });
}

#[test]
fn mounts_minimal_mbr_exfat() {
    block_on_ready(async {
        let mut sector = [0u8; 512];
        sector[446 + 4] = 0x07;
        sector[454..458].copy_from_slice(&1u32.to_le_bytes());
        sector[458..462].copy_from_slice(&4096u32.to_le_bytes());
        sector[510..].copy_from_slice(&[0x55, 0xaa]);
        let mut boot = [0u8; 512];
        boot[..3].copy_from_slice(&[0xeb, 0x76, 0x90]);
        boot[3..11].copy_from_slice(b"EXFAT   ");
        boot[104..106].copy_from_slice(&0x0100u16.to_le_bytes());
        boot[108] = 9;
        boot[109] = 0;
        boot[110] = 1;
        boot[72..80].copy_from_slice(&2048u64.to_le_bytes());
        boot[80..84].copy_from_slice(&24u32.to_le_bytes());
        boot[84..88].copy_from_slice(&16u32.to_le_bytes());
        boot[88..92].copy_from_slice(&40u32.to_le_bytes());
        boot[92..96].copy_from_slice(&2008u32.to_le_bytes());
        boot[96..100].copy_from_slice(&2u32.to_le_bytes());
        boot[510..].copy_from_slice(&[0x55, 0xaa]);
        let mut sectors = ::std::vec![[0u8; 512]; 4097];
        sectors[0] = sector;
        sectors[1] = boot;
        for sector in &mut sectors[2..10] {
            sector[510..].copy_from_slice(&[0x55, 0xaa]);
        }
        let checksum = boot_checksum(&sectors[1..12]);
        for word in sectors[12].chunks_exact_mut(4) {
            word.copy_from_slice(&checksum.to_le_bytes());
        }
        // A verified backup boot region must remain mountable when a torn
        // primary metadata write changes one of its extended boot sectors.
        let primary_boot = sectors[1..13].to_vec();
        sectors[13..25].copy_from_slice(&primary_boot);
        sectors[2][0] ^= 1;
        // FAT entry for root cluster 2 and the two mandatory root system
        // entries required by a valid writable exFAT volume.
        sectors[25][8..12].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        sectors[41][0] = 0x81;
        sectors[41][20..24].copy_from_slice(&3u32.to_le_bytes());
        sectors[41][24..32].copy_from_slice(&251u64.to_le_bytes());
        sectors[41][32] = 0x82;
        sectors[41][36..40].copy_from_slice(&0x1234_5678u32.to_le_bytes());
        sectors[41][52..56].copy_from_slice(&4u32.to_le_bytes());
        sectors[41][56..64].copy_from_slice(&512u64.to_le_bytes());
        // A compact test UpCase table for U+0000..U+00fd.  It includes a
        // non-ASCII mapping so lookup cannot accidentally fall back to host/ASCII
        // case conversion.
        for code in 0u16..=255 {
            let mapped = match code {
                0x0061..=0x007a => code - 32,
                0x00e4 => 0x00c4,
                _ => code,
            };
            let offset = usize::from(code) * 2;
            sectors[43][offset..offset + 2].copy_from_slice(&mapped.to_le_bytes());
        }
        // Identity run from U+00FE through U+FFFF.
        sectors[43][508..].copy_from_slice(&[0xff, 0xff, 0x02, 0xff]);
        let upcase_checksum = exfat_checksum32(&sectors[43]);
        sectors[41][36..40].copy_from_slice(&upcase_checksum.to_le_bytes());
        // root, allocation bitmap, and UpCase table are reserved.
        sectors[42][0] = 0b0000_0111;
        struct Mem {
            sectors: ::std::vec::Vec<[u8; 512]>,
            writes_before_error: Option<usize>,
        }
        impl AsyncBlockDevice for Mem {
            type Error = ();
            fn sector_size(&self) -> usize {
                512
            }
            fn sector_count(&self) -> u64 {
                4097
            }
            async fn read_sector(&mut self, l: u64, o: &mut [u8]) -> Result<(), ()> {
                o.copy_from_slice(&self.sectors[l as usize]);
                Ok(())
            }
            async fn write_sector(&mut self, l: u64, data: &[u8]) -> Result<(), ()> {
                if let Some(remaining) = &mut self.writes_before_error {
                    if *remaining == 0 {
                        return Err(());
                    }
                    *remaining -= 1;
                }
                self.sectors[l as usize].copy_from_slice(data);
                Ok(())
            }
            async fn flush(&mut self) -> Result<(), ()> {
                Ok(())
            }
        }
        let initial = sectors.clone();
        let mut dev = Mem {
            sectors,
            writes_before_error: None,
        };
        let mut buf = [0u8; 512];
        let volume = Volume::mount(&mut dev, &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert_eq!(volume.geometry().bytes_per_cluster(), 512);
        let mut fs = FileSystem::mount(dev, &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        // The embedded worker keeps this object in static storage; exercise the
        // no-large-stack path before the broader mutation/remount fixture below.
        let mut workspace = Workspace::new();
        fs.create_with_workspace("WORKSPACE", &mut Scratch::new(&mut buf), &mut workspace)
            .await
            .unwrap();
        assert!(
            fs.lookup_with_workspace("workspace", &mut Scratch::new(&mut buf), &mut workspace)
                .await
                .is_ok()
        );
        // Four short names consume the remaining root-sector slots; the fifth
        // verifies that the root directory grows through its FAT chain.
        for name in ["A", "B", "C", "D", "E"] {
            fs.create(name, &mut Scratch::new(&mut buf)).await.unwrap();
        }
        assert!(fs.lookup("E", &mut Scratch::new(&mut buf)).await.is_ok());
        fs.create_dir_all("TESYNC/SESSIONS", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert!(
            fs.lookup("TESYNC/SESSIONS", &mut Scratch::new(&mut buf))
                .await
                .unwrap()
                .is_directory
        );
        for name in ["A", "B", "C", "D", "E", "F"] {
            let mut nested: std::string::String = std::string::String::from("TESYNC/SESSIONS/");
            nested.push_str(name);
            fs.create(&nested, &mut Scratch::new(&mut buf))
                .await
                .unwrap();
        }
        assert!(
            fs.lookup("TESYNC/SESSIONS/F", &mut Scratch::new(&mut buf))
                .await
                .is_ok()
        );
        assert!(
            fs.lookup("tesync/sessions/f", &mut Scratch::new(&mut buf))
                .await
                .is_ok()
        );
        let mut umlaut = fs
            .create("TESYNC/SESSIONS/Ä", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        fs.append(&mut umlaut, b"u", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert!(
            fs.open("tesync/sessions/ä", &mut Scratch::new(&mut buf))
                .await
                .is_ok()
        );
        let mut file = fs
            .create("TESYNC/SESSIONS/LOG.CSV", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert_eq!(
            fs.append(&mut file, b"one\ntwo\n", &mut Scratch::new(&mut buf))
                .await
                .unwrap(),
            8
        );
        fs.flush(&mut Scratch::new(&mut buf)).await.unwrap();
        let device = fs.into_device();
        let mut fs = FileSystem::mount(device, &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        let mut reopened = fs
            .open("TESYNC/SESSIONS/LOG.CSV", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        let mut read_back = [0u8; 8];
        assert_eq!(
            fs.read(&mut reopened, &mut read_back, &mut Scratch::new(&mut buf))
                .await
                .unwrap(),
            8
        );
        assert_eq!(&read_back, b"one\ntwo\n");
        fs.truncate(&mut reopened, 0, &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        fs.flush(&mut Scratch::new(&mut buf)).await.unwrap();
        let empty = fs
            .open("TESYNC/SESSIONS/LOG.CSV", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert!(empty.is_empty());
        let mut replacement = fs
            .create("TESYNC/SESSIONS/LOG.CSV", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        fs.append(&mut replacement, b"old", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        let replaced = fs
            .create("TESYNC/SESSIONS/LOG.CSV", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert!(replaced.is_empty());
        let payload = [0x5au8; 600];
        let mut big = fs
            .create("TESYNC/SESSIONS/BIG", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert_eq!(
            fs.append(&mut big, &payload, &mut Scratch::new(&mut buf))
                .await
                .unwrap(),
            payload.len()
        );
        let mut big_read = [0u8; 600];
        let mut big_reopened = fs
            .open("TESYNC/SESSIONS/BIG", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert!(big_reopened.no_fat_chain);
        assert_eq!(
            fs.read(
                &mut big_reopened,
                &mut big_read,
                &mut Scratch::new(&mut buf)
            )
            .await
            .unwrap(),
            payload.len()
        );
        assert_eq!(big_read, payload);

        // Force the next physical cluster busy.  Extending a contiguous stream
        // must materialize its preceding FAT links before it can use a fragmented
        // allocation.
        let blocked = big_reopened.first_cluster + 2;
        let bit = blocked - 2;
        fs.device_mut().sectors[42][(bit / 8) as usize] |= 1 << (bit % 8);
        fs.append(&mut big_reopened, &[0x33; 500], &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        let mut fragmented = fs
            .open("TESYNC/SESSIONS/BIG", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert!(!fragmented.no_fat_chain);
        let mut fragmented_read = [0u8; 1100];
        assert_eq!(
            fs.read(
                &mut fragmented,
                &mut fragmented_read,
                &mut Scratch::new(&mut buf),
            )
            .await
            .unwrap(),
            fragmented_read.len()
        );
        assert_eq!(&fragmented_read[..600], &payload);
        assert!(fragmented_read[600..].iter().all(|byte| *byte == 0x33));

        let broken_cluster = fragmented.first_cluster;
        let fat_offset = broken_cluster as usize * 4;
        fs.device_mut().sectors[25][fat_offset..fat_offset + 4]
            .copy_from_slice(&0u32.to_le_bytes());
        let mut broken = fs
            .open("TESYNC/SESSIONS/BIG", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        let mut broken_read = [0u8; 1100];
        assert!(matches!(
            fs.read(&mut broken, &mut broken_read, &mut Scratch::new(&mut buf),)
                .await,
            Err(Error::FileChainInvalid {
                first_cluster,
                cluster_index: 1,
                cluster,
                next_cluster: 0,
                fat_lba: 25,
            }) if first_cluster == broken_cluster && cluster == broken_cluster
        ));

        // 240 UTF-16 units need 18 directory entries.  A 512-byte cluster holds
        // only 16, so this exercises an entry set that crosses a directory-cluster
        // boundary while using the same 512-byte caller scratch.
        let long_name = "L".repeat(240);
        let mut long_path = std::string::String::from("TESYNC/SESSIONS/");
        long_path.push_str(&long_name);
        fs.create(&long_path, &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        let long_file = fs
            .open(&long_path, &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert!(long_file.is_empty());

        let mut full = fs
            .create("TESYNC/SESSIONS/FULL", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        fs.device_mut().sectors[42].fill(0xff);
        assert!(matches!(
            fs.append(&mut full, b"x", &mut Scratch::new(&mut buf))
                .await,
            Err(Error::NoSpace)
        ));
        assert!(full.is_empty());

        let mut corrupt_upcase = fs.into_device();
        corrupt_upcase.sectors[43][0] ^= 1;
        let mut corrupt_upcase = FileSystem::mount(corrupt_upcase, &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert!(matches!(
            corrupt_upcase
                .open("\u{00e4}", &mut Scratch::new(&mut buf))
                .await,
            Err(Error::UpcaseTableCorrupt)
        ));

        // Creating an empty three-entry file set uses one metadata-sector
        // write.  Fail the first append write and ensure its detached handle has
        // not advanced or become visible as non-empty.
        let mut failing = FileSystem::mount(
            Mem {
                sectors: initial,
                writes_before_error: Some(1),
            },
            &mut Scratch::new(&mut buf),
        )
        .await
        .unwrap();
        let mut io_file = failing
            .create("IO", &mut Scratch::new(&mut buf))
            .await
            .unwrap();
        assert!(matches!(
            failing
                .append(&mut io_file, b"x", &mut Scratch::new(&mut buf))
                .await,
            Err(Error::Device(()))
        ));
        assert!(io_file.is_empty());
        assert_eq!(io_file.position(), 0);
    });
}

#[test]
fn bitmap_positions_follow_exfat_cluster_numbering() {
    let bitmap = AllocationBitmap {
        first_cluster: 7,
        byte_length: 2,
    };
    assert_eq!(bitmap.position_for(2), Some((0, 0)));
    assert_eq!(bitmap.position_for(9), Some((0, 7)));
    assert_eq!(bitmap.position_for(10), Some((1, 0)));
    assert_eq!(bitmap.position_for(18), None);
    assert_eq!(bitmap.position_for(1), None);
}

#[test]
fn mounts_minimal_gpt_exfat() {
    block_on_ready(async {
        struct Mem {
            sectors: [[u8; 512]; 64],
        }
        impl AsyncBlockDevice for Mem {
            type Error = ();
            fn sector_size(&self) -> usize {
                512
            }
            fn sector_count(&self) -> u64 {
                2064
            }
            async fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), ()> {
                out.copy_from_slice(&self.sectors[lba as usize]);
                Ok(())
            }
            async fn write_sector(&mut self, lba: u64, data: &[u8]) -> Result<(), ()> {
                self.sectors[lba as usize].copy_from_slice(data);
                Ok(())
            }
            async fn flush(&mut self) -> Result<(), ()> {
                Ok(())
            }
        }

        let mut sectors = [[0u8; 512]; 64];
        sectors[0][446 + 4] = 0xee;
        sectors[0][510..].copy_from_slice(&[0x55, 0xaa]);
        sectors[1][..8].copy_from_slice(b"EFI PART");
        sectors[1][12..16].copy_from_slice(&92u32.to_le_bytes());
        sectors[1][72..80].copy_from_slice(&2u64.to_le_bytes());
        sectors[1][80..84].copy_from_slice(&1u32.to_le_bytes());
        sectors[1][84..88].copy_from_slice(&128u32.to_le_bytes());
        // Microsoft basic-data partition type GUID, encoded as GPT bytes.
        sectors[2][..16].copy_from_slice(&[
            0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26,
            0x99, 0xc7,
        ]);
        sectors[2][32..40].copy_from_slice(&16u64.to_le_bytes());
        sectors[2][40..48].copy_from_slice(&2063u64.to_le_bytes());
        let entries_crc = gpt_crc32(&sectors[2][..128]);
        sectors[1][88..92].copy_from_slice(&entries_crc.to_le_bytes());
        let header_crc = gpt_crc32(&sectors[1][..92]);
        sectors[1][16..20].copy_from_slice(&header_crc.to_le_bytes());

        let boot = &mut sectors[16];
        boot[..3].copy_from_slice(&[0xeb, 0x76, 0x90]);
        boot[3..11].copy_from_slice(b"EXFAT   ");
        boot[104..106].copy_from_slice(&0x0100u16.to_le_bytes());
        boot[72..80].copy_from_slice(&2048u64.to_le_bytes());
        boot[80..84].copy_from_slice(&24u32.to_le_bytes());
        boot[84..88].copy_from_slice(&8u32.to_le_bytes());
        boot[88..92].copy_from_slice(&32u32.to_le_bytes());
        boot[92..96].copy_from_slice(&1008u32.to_le_bytes());
        boot[96..100].copy_from_slice(&2u32.to_le_bytes());
        boot[108] = 9;
        boot[109] = 1;
        boot[110] = 1;
        boot[510..].copy_from_slice(&[0x55, 0xaa]);
        for sector in &mut sectors[17..25] {
            sector[510..].copy_from_slice(&[0x55, 0xaa]);
        }
        let checksum = boot_checksum(&sectors[16..27]);
        for word in sectors[27].chunks_exact_mut(4) {
            word.copy_from_slice(&checksum.to_le_bytes());
        }
        sectors[40][8..12].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        sectors[48][0] = 0x81;
        sectors[48][20..24].copy_from_slice(&3u32.to_le_bytes());
        sectors[48][24..32].copy_from_slice(&126u64.to_le_bytes());
        sectors[48][32] = 0x82;
        sectors[48][20 + 32..24 + 32].copy_from_slice(&4u32.to_le_bytes());
        sectors[48][24 + 32..32 + 32].copy_from_slice(&512u64.to_le_bytes());

        let mut scratch = [0u8; 512];
        let volume = Volume::mount(&mut Mem { sectors }, &mut Scratch::new(&mut scratch))
            .await
            .unwrap();
        assert_eq!(volume.geometry().partition.first_lba, 16);

        let mut corrupt = sectors;
        corrupt[1][16] ^= 1;
        assert!(matches!(
            Volume::mount(
                &mut Mem { sectors: corrupt },
                &mut Scratch::new(&mut scratch)
            )
            .await,
            Err(Error::InvalidGpt)
        ));
    });
}

#[test]
fn mount_propagates_block_device_errors() {
    block_on_ready(async {
        struct FailingDevice;

        impl AsyncBlockDevice for FailingDevice {
            type Error = u8;

            fn sector_size(&self) -> usize {
                512
            }

            fn sector_count(&self) -> u64 {
                1
            }

            async fn read_sector(&mut self, _: u64, _: &mut [u8]) -> Result<(), Self::Error> {
                Err(7)
            }

            async fn write_sector(&mut self, _: u64, _: &[u8]) -> Result<(), Self::Error> {
                Err(7)
            }

            async fn flush(&mut self) -> Result<(), Self::Error> {
                Err(7)
            }
        }

        let mut scratch_bytes = [0u8; 512];
        assert!(matches!(
            FileSystem::mount(FailingDevice, &mut Scratch::new(&mut scratch_bytes)).await,
            Err(Error::Device(7))
        ));
    });
}

#[test]
fn entry_set_keeps_each_sector_locator() {
    let mut entries = EntrySet::new();
    let mut primary = [0u8; 32];
    primary[0] = 0x85;
    primary[1] = 2;
    let mut stream = [0u8; 32];
    stream[0] = 0xc0;
    stream[1] = 0x01; // Stream Extension: AllocationPossible is mandatory.
    stream[3] = 1;
    let mut name = [0u8; 32];
    name[0] = 0xc1;
    name[2..4].copy_from_slice(&(b'X' as u16).to_le_bytes());
    let checksum = entry_set_checksum_step(
        entry_set_checksum_step(entry_set_checksum_step(0, &primary, true), &stream, false),
        &name,
        false,
    );
    primary[2..4].copy_from_slice(&checksum.to_le_bytes());

    assert!(
        !entries
            .push::<()>(
                &primary,
                EntryLocator {
                    lba: 40,
                    offset: 480
                }
            )
            .unwrap()
    );
    assert!(
        !entries
            .push::<()>(&stream, EntryLocator { lba: 91, offset: 0 })
            .unwrap()
    );
    assert!(
        entries
            .push::<()>(
                &name,
                EntryLocator {
                    lba: 91,
                    offset: 32,
                },
            )
            .unwrap()
    );
    let parsed = entries.entry();
    assert_eq!(parsed.entry_count, 3);
    assert_eq!(
        parsed.primary,
        EntryLocator {
            lba: 40,
            offset: 480
        }
    );
    assert_eq!(parsed.stream, EntryLocator { lba: 91, offset: 0 });
    assert_eq!(
        parsed.entry_locs[2],
        EntryLocator {
            lba: 91,
            offset: 32
        }
    );

    // A damaged secondary entry must never be returned as a valid file: its
    // stream metadata could otherwise later be overwritten by `flush`.
    name[2] ^= 1;
    let mut damaged = EntrySet::new();
    assert!(
        !damaged
            .push::<()>(
                &primary,
                EntryLocator {
                    lba: 40,
                    offset: 480
                }
            )
            .unwrap()
    );
    assert!(
        !damaged
            .push::<()>(&stream, EntryLocator { lba: 91, offset: 0 })
            .unwrap()
    );
    assert!(matches!(
        damaged.push::<()>(
            &name,
            EntryLocator {
                lba: 91,
                offset: 32
            }
        ),
        Err(Error::Corrupt)
    ));
}

#[test]
fn active_fat_offsets_all_cluster_chain_accesses() {
    let geometry = Geometry {
        partition: Partition {
            first_lba: 1,
            sector_count: 8_192,
        },
        bytes_per_sector: 512,
        sectors_per_cluster: 1,
        fat_offset: 24,
        fat_length: 8,
        number_of_fats: 2,
        active_fat: 1,
        cluster_heap_offset: 40,
        cluster_count: 1_000,
        root_cluster: 2,
    };

    // FAT0 starts at LBA 25; VolumeFlags.ActiveFat=1 selects FAT1 at LBA 33.
    assert_eq!(geometry.fat_lba_for_byte(0), Some(33));
    assert_eq!(geometry.fat_lba_for_byte(512), Some(34));
}

#[test]
fn mount_uses_active_second_fat_for_the_root_chain() {
    block_on_ready(async {
        let mut sectors = [[0u8; 512]; 64];
        sectors[0][446 + 4] = 0x07;
        sectors[0][454..458].copy_from_slice(&1u32.to_le_bytes());
        sectors[0][458..462].copy_from_slice(&4096u32.to_le_bytes());
        sectors[0][510..].copy_from_slice(&[0x55, 0xaa]);

        let boot = &mut sectors[1];
        boot[..3].copy_from_slice(&[0xeb, 0x76, 0x90]);
        boot[3..11].copy_from_slice(b"EXFAT   ");
        boot[104..106].copy_from_slice(&0x0100u16.to_le_bytes());
        boot[72..80].copy_from_slice(&4096u64.to_le_bytes());
        boot[80..84].copy_from_slice(&24u32.to_le_bytes());
        boot[84..88].copy_from_slice(&8u32.to_le_bytes());
        boot[88..92].copy_from_slice(&40u32.to_le_bytes());
        boot[92..96].copy_from_slice(&1014u32.to_le_bytes());
        boot[96..100].copy_from_slice(&2u32.to_le_bytes());
        boot[106..108].copy_from_slice(&1u16.to_le_bytes()); // ActiveFat = 1
        boot[108] = 9;
        boot[109] = 2;
        boot[110] = 2;
        boot[510..].copy_from_slice(&[0x55, 0xaa]);
        for sector in &mut sectors[2..10] {
            sector[510..].copy_from_slice(&[0x55, 0xaa]);
        }
        let checksum = boot_checksum(&sectors[1..12]);
        for word in sectors[12].chunks_exact_mut(4) {
            word.copy_from_slice(&checksum.to_le_bytes());
        }

        sectors.copy_within(1..13, 13);
        sectors[13][106] = 0; // Stale backup still selects FAT0.
        sectors[2][0] ^= 1;

        // FAT0 claims root cluster 2 ends immediately. FAT1 is active and
        // links it to cluster 3, where the mandatory root system entries are.
        sectors[25][8..12].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        sectors[33][8..12].copy_from_slice(&3u32.to_le_bytes());
        sectors[33][12..16].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        sectors[33][16..20].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        sectors[33][20..24].copy_from_slice(&0xffff_ffffu32.to_le_bytes());

        // Cluster 2 (LBA 41) has no system entries but is not an end marker.
        for sector in &mut sectors[41..45] {
            sector.fill(0x01);
        }
        // Cluster 3 (LBA 45) contains both bitmap descriptors and UpCase.
        // Bitmap 0 is deliberately different: a correct TexFAT mount must
        // select Bitmap 1 together with ActiveFat=1.
        sectors[45][0] = 0x81;
        sectors[45][20..24].copy_from_slice(&5u32.to_le_bytes()); // bitmap 0
        sectors[45][24..32].copy_from_slice(&127u64.to_le_bytes());
        sectors[45][32] = 0x81;
        sectors[45][33] = 1; // bitmap 1, selected by ActiveFat
        sectors[45][52..56].copy_from_slice(&6u32.to_le_bytes());
        sectors[45][56..64].copy_from_slice(&127u64.to_le_bytes());
        sectors[45][64] = 0x82;
        sectors[45][84..88].copy_from_slice(&4u32.to_le_bytes());
        sectors[45][88..96].copy_from_slice(&512u64.to_le_bytes());
        for code in 0u16..=255 {
            let mapped = if (u16::from(b'a')..=u16::from(b'z')).contains(&code) {
                code - 32
            } else {
                code
            };
            let offset = usize::from(code) * 2;
            sectors[49][offset..offset + 2].copy_from_slice(&mapped.to_le_bytes());
        }
        // Identity run from U+00FE through U+FFFF.
        sectors[49][508..].copy_from_slice(&[0xff, 0xff, 0x02, 0xff]);
        let upcase_checksum = exfat_checksum32(&sectors[49]);
        sectors[45][68..72].copy_from_slice(&upcase_checksum.to_le_bytes());

        struct Mem([[u8; 512]; 64]);
        impl AsyncBlockDevice for Mem {
            type Error = ();
            fn sector_size(&self) -> usize {
                512
            }
            fn sector_count(&self) -> u64 {
                4097
            }
            async fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), ()> {
                out.copy_from_slice(&self.0[lba as usize]);
                Ok(())
            }
            async fn write_sector(&mut self, _: u64, _: &[u8]) -> Result<(), ()> {
                Ok(())
            }
            async fn flush(&mut self) -> Result<(), ()> {
                Ok(())
            }
        }

        let mut device = Mem(sectors);
        let mut scratch = [0u8; 512];
        let volume = Volume::mount(&mut device, &mut Scratch::new(&mut scratch))
            .await
            .unwrap();
        assert_eq!(volume.geometry().active_fat, 1);
        assert_eq!(volume.allocation_bitmap().first_cluster, 6);
    });
}

#[test]
fn entry_set_rejects_a_file_missing_its_name_secondary() {
    let mut primary = [0u8; 32];
    primary[0] = 0x85;
    primary[1] = 1; // Only the stream extension follows: invalid for a file.
    let mut entries = EntrySet::new();
    assert!(matches!(
        entries.push::<()>(&primary, EntryLocator { lba: 7, offset: 0 }),
        Err(Error::Corrupt)
    ));
}

#[test]
fn entry_set_skips_long_extension_sets_without_stopping_directory_scan() {
    let mut primary = [0u8; 32];
    primary[0] = 0x85;
    primary[1] = 19; // Valid generic maximum range, beyond our fixed metadata storage.
    let mut entries = EntrySet::new();
    assert!(
        !entries
            .push::<()>(&primary, EntryLocator { lba: 7, offset: 0 })
            .unwrap()
    );
    let mut benign = [0u8; 32];
    benign[0] = 0xe0; // Vendor Extension: a benign secondary entry.
    for offset in 1..=19 {
        assert!(
            !entries
                .push::<()>(
                    &benign,
                    EntryLocator {
                        lba: 7,
                        offset: offset * 32,
                    },
                )
                .unwrap()
        );
    }

    // A following malformed standard file is still checked independently;
    // the extension set above must not leave parser state behind.
    let mut next = [0u8; 32];
    next[0] = 0x85;
    next[1] = 1;
    assert!(matches!(
        entries.push::<()>(&next, EntryLocator { lba: 8, offset: 0 }),
        Err(Error::Corrupt)
    ));
}

fn gpt_crc32(bytes: &[u8]) -> u32 {
    let mut state = 0xffff_ffffu32;
    for byte in bytes.iter().copied() {
        state ^= u32::from(byte);
        for _ in 0..8 {
            state = if state & 1 != 0 {
                (state >> 1) ^ 0xedb8_8320
            } else {
                state >> 1
            };
        }
    }
    state ^ 0xffff_ffff
}

fn exfat_checksum32(bytes: &[u8]) -> u32 {
    bytes.iter().copied().fold(0, |sum, byte| {
        sum.rotate_right(1).wrapping_add(u32::from(byte))
    })
}

fn boot_checksum(sectors: &[[u8; 512]]) -> u32 {
    let mut checksum = 0u32;
    for (sector_index, sector) in sectors.iter().enumerate() {
        for (offset, byte) in sector.iter().copied().enumerate() {
            if sector_index == 0 && matches!(offset, 106 | 107 | 112) {
                continue;
            }
            checksum = checksum.rotate_right(1).wrapping_add(u32::from(byte));
        }
    }
    checksum
}

#[test]
fn format_checks_minimum_before_writing_and_handles_fat_rounding() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0xa5;512];2048]);
        let mut buf = [0; 512];
        let scratch = &mut Scratch::new(&mut buf);
        assert_eq!(
            format_exfat(&mut dev, scratch).await,
            Err(Error::InvalidPartitionTable)
        );
        assert!(dev.0.iter().all(|sector| *sector == [0xa5; 512]));

        // At length 2087 a 16-sector FAT needs 17 sectors, but moving
        // the heap up by one makes the calculated requirement drop to 16.
        for length in [2048, 2086, 2087, 2088, 8192] {
            dev.0.resize(length + 1, [0xa5; 512]);
            let mut last = (0, 0);
            quick_format_exfat(&mut dev, scratch, |done, total| last = (done, total))
                .await
                .unwrap();
            assert_eq!(last.0, last.1);
            assert_eq!(dev.0[1][112], 0xff);
            assert_eq!(dev.0[1..13], dev.0[13..25]);
            let mut fs = FileSystem::mount(dev, scratch).await.unwrap();
            let g = fs.geometry();
            assert_eq!(
                u64::from(g.cluster_count),
                length as u64 - u64::from(g.cluster_heap_offset)
            );
            assert!(g.fat_length * 128 >= g.cluster_count + 2);
            let reserved = 2 + g.cluster_count.div_ceil(4096);
            assert_eq!(
                fs.free_space_bytes(scratch).await.unwrap(),
                u64::from(g.cluster_count - reserved) * 512
            );
            dev = fs.into_device();
        }
    });
}

fn refresh_boot_checksum(dev: &mut Mem, start: usize) {
    let sum = boot_checksum(&dev.0[start..start + 11]);
    for word in dev.0[start + 11].chunks_exact_mut(4) {
        word.copy_from_slice(&sum.to_le_bytes());
    }
}

#[test]
fn boot_validation_checks_fields_even_with_correct_checksums() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];4097]);
        let mut buf = [0; 512];
        let scratch = &mut Scratch::new(&mut buf);
        format_exfat(&mut dev, scratch).await.unwrap();
        dev.0[1][92] ^= 1;
        refresh_boot_checksum(&mut dev, 1);
        assert!(Volume::mount(&mut dev, scratch).await.is_ok());
        dev.0[13][92] ^= 1;
        refresh_boot_checksum(&mut dev, 13);
        assert!(matches!(
            Volume::mount(&mut dev, scratch).await,
            Err(Error::BootGeometryCorrupt)
        ));
        for start in [1, 13] {
            dev.0[start][92] ^= 1;
            dev.0[start + 8][508] = 1;
            refresh_boot_checksum(&mut dev, start);
        }
        assert!(matches!(
            Volume::mount(&mut dev, scratch).await,
            Err(Error::InvalidBootSector)
        ));
    });
}

#[test]
fn full_root_uses_exact_exfat_chain_end_and_requires_bitmap_coverage() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];4097]);
        let mut buf = [0; 512];
        let scratch = &mut Scratch::new(&mut buf);
        format_exfat(&mut dev, scratch).await.unwrap();
        let g = Volume::mount(&mut dev, scratch).await.unwrap().geometry();
        let root = g.cluster_lba(2).unwrap() as usize;
        dev.0[root][64..].fill(1);
        assert!(Volume::mount(&mut dev, scratch).await.is_ok());
        dev.0[25][8..12].copy_from_slice(&0xffff_fff8u32.to_le_bytes());
        assert!(matches!(
            Volume::mount(&mut dev, scratch).await,
            Err(Error::RootDirectoryCorrupt)
        ));
        dev.0[root][64] = 0;
        dev.0[root][24..32].copy_from_slice(&1u64.to_le_bytes());
        assert!(matches!(
            Volume::mount(&mut dev, scratch).await,
            Err(Error::RootDirectoryCorrupt)
        ));
    });
}

#[test]
fn rejects_invalid_mandatory_upcase_mapping_with_matching_checksum() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];4097]);
        let mut buf = [0; 512];
        let scratch = &mut Scratch::new(&mut buf);
        format_exfat(&mut dev, scratch).await.unwrap();
        let volume = Volume::mount(&mut dev, scratch).await.unwrap();
        let g = volume.geometry();
        let root = g.cluster_lba(2).unwrap() as usize;
        let table = volume.upcase_table();
        let data = &mut dev.0[g.cluster_lba(table.first_cluster).unwrap() as usize];
        data[2 * usize::from(b'a')] = b'a';
        let sum = exfat_checksum32(&data[..table.byte_length as usize]);
        dev.0[root][36..40].copy_from_slice(&sum.to_le_bytes());
        assert!(
            !Volume::mount(&mut dev, scratch)
                .await
                .unwrap()
                .upcase_is_valid()
        );
    });
}

#[test]
fn create_and_lookup_in_second_contiguous_directory_cluster() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];4097]);
        let mut buf = [0; 512];
        let scratch = &mut Scratch::new(&mut buf);
        format_exfat(&mut dev, scratch).await.unwrap();
        let mut fs = FileSystem::mount(dev, scratch).await.unwrap();
        fs.create_dir_all("DIR", scratch).await.unwrap();
        let dir = fs.lookup("DIR", scratch).await.unwrap();
        let g = fs.geometry();
        let first = g.cluster_lba(dir.first_cluster).unwrap() as usize;
        fs.set_bitmap(dir.first_cluster + 1, true, scratch)
            .await
            .unwrap();
        let mut dev = fs.into_device();
        // Simulate a host-created two-cluster NoFatChain directory.
        for slot in dev.0[first].chunks_exact_mut(32) {
            slot[0] = 0xa1;
        }
        let root = &mut dev.0[g.cluster_lba(2).unwrap() as usize];
        let set = &mut root[64..160];
        set[33] |= 2;
        set[40..48].copy_from_slice(&1024u64.to_le_bytes());
        set[56..64].copy_from_slice(&1024u64.to_le_bytes());
        let mut sum = 0;
        for (index, entry) in set.chunks_exact(32).enumerate() {
            sum = entry_set_checksum_step(sum, entry, index == 0);
        }
        set[2..4].copy_from_slice(&sum.to_le_bytes());
        let mut fs = FileSystem::mount(dev, scratch).await.unwrap();
        fs.create("DIR/固件.bin", scratch).await.unwrap();
        assert_eq!(fs.device().0[first + 1][0], 0x85);
        fs.open("dir/固件.BIN", scratch).await.unwrap();
        for index in 0..6 {
            fs.create(&std::format!("dir/file{index}"), scratch)
                .await
                .unwrap();
        }
        assert!(!fs.lookup("dir", scratch).await.unwrap().no_fat_chain);
        fs.open("dir/file5", scratch).await.unwrap();
    });
}

#[test]
fn upcase_identity_run_crosses_fragmented_clusters_without_rereading_data() {
    struct CountReads {
        disk: Mem,
        reads: usize,
    }
    impl AsyncBlockDevice for CountReads {
        type Error = ();
        fn sector_size(&self) -> usize {
            512
        }
        fn sector_count(&self) -> u64 {
            self.disk.sector_count()
        }
        async fn read_sector(&mut self, lba: u64, out: &mut [u8]) -> Result<(), ()> {
            self.reads += 1;
            self.disk.read_sector(lba, out).await
        }
        async fn write_sector(&mut self, _: u64, _: &[u8]) -> Result<(), ()> {
            panic!("read only")
        }
        async fn flush(&mut self) -> Result<(), ()> {
            Ok(())
        }
    }
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];4097]);
        let mut buf = [0; 512];
        let scratch = &mut Scratch::new(&mut buf);
        format_exfat(&mut dev, scratch).await.unwrap();
        let volume = Volume::mount(&mut dev, scratch).await.unwrap();
        let g = volume.geometry();
        let mut table = volume.upcase_table();
        let first = g.cluster_lba(table.first_cluster).unwrap() as usize;
        let last = g.cluster_lba(7).unwrap() as usize;
        let offset = table.first_cluster as usize * 4;
        dev.0[25][offset..offset + 4].copy_from_slice(&7u32.to_le_bytes());
        dev.0[25][28..32].copy_from_slice(&u32::MAX.to_le_bytes());
        for code in 128..255usize {
            dev.0[first][2 * code..2 * code + 2].copy_from_slice(&(code as u16).to_le_bytes());
        }
        dev.0[first][510..].fill(0xff);
        dev.0[last][..2].copy_from_slice(&0xff01u16.to_le_bytes());
        table.byte_length = 514;
        table.checksum = exfat_checksum32(&[&dev.0[first][..], &dev.0[last][..2]].concat());
        let mut counted = CountReads {
            disk: dev,
            reads: 0,
        };
        for unit in [None, Some('件' as u16)] {
            counted.reads = 0;
            assert_eq!(
                crate::mount::scan_upcase(&mut counted, g, table, unit, scratch)
                    .await
                    .unwrap(),
                unit
            );
            assert_eq!(counted.reads, 3); // Two data sectors and one FAT link.
        }
    });
}

#[test]
fn fat32_roundtrip_fragmented_files_and_long_names() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0xa5;512];70001]);
        let mut buf = [0; 4096];
        let s = &mut Scratch::new(&mut buf);
        let mut last = 0;
        quick_format(&mut dev, s, FileSystemType::Fat32, |n, total| {
            assert!(n > last && n <= total);
            last = n
        })
        .await
        .unwrap();
        assert_eq!(dev.0[1], dev.0[7]);
        assert_eq!(dev.0[2], dev.0[8]);
        let mut fs = FileSystem::mount_as(dev, s, FileSystemType::Fat32)
            .await
            .unwrap();
        let g = fs.geometry();
        assert_eq!(last, g.cluster_lba(2).unwrap() + 1);
        assert!(fs.exfat_volume().is_none());
        let initial = fs.free_space_bytes(s).await.unwrap();
        assert_eq!(initial, u64::from(g.cluster_count - 1) * 512);
        fs.create_dir_all("Data/固件", s).await.unwrap();
        let mut f = fs.create("DATA/固件/flash.ini", s).await.unwrap();
        fs.append(&mut f, &[1; 400], s).await.unwrap();
        let mut other = fs.create("Data/固件/flash.bin", s).await.unwrap();
        fs.append(&mut other, b"other", s).await.unwrap();
        fs.append(&mut f, &[2; 1200], s).await.unwrap();
        assert_eq!(f.len(), 1600);
        fs.truncate(&mut f, 1100, s).await.unwrap();
        let long = "测".repeat(255);
        fs.rename("Data/固件/flash.ini", &long, s).await.unwrap();
        let mut disk = fs.into_device();
        let n = g.fat_length as usize;
        assert_eq!(disk.0[33..33 + n], disk.0[33 + n..33 + 2 * n]);
        let path = std::format!("Data/固件/{long}");
        let mut fs = FileSystem::mount(disk, s).await.unwrap();
        assert_eq!(fs.kind(), FileSystemType::Fat32);
        let mut f = fs.open(&path, s).await.unwrap();
        let mut data = [0; 1600];
        assert_eq!(fs.read(&mut f, &mut data, s).await.unwrap(), 1100);
        assert_eq!(&data[..400], &[1; 400]);
        assert_eq!(&data[400..1100], &[2; 700]);
        assert_eq!(
            fs.remove("Data/固件", s).await,
            Err(Error::DirectoryNotEmpty)
        );
        fs.remove(&path, s).await.unwrap();
        fs.remove("Data/固件/flash.bin", s).await.unwrap();
        fs.remove("Data/固件", s).await.unwrap();
        fs.remove("Data", s).await.unwrap();
        assert_eq!(fs.refresh_free_space(s).await.unwrap(), initial);
        disk = fs.into_device();
        disk.0.remove(0);
        assert!(matches!(
            FileSystem::mount_as(disk, s, FileSystemType::ExFat).await,
            Err(Error::UnexpectedFileSystem)
        ));
    });
}

#[test]
fn fat32_native_short_names_active_fat_and_reserved_bits() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];70001]);
        let mut buf = [0; 512];
        let s = &mut Scratch::new(&mut buf);
        quick_format(&mut dev, s, FileSystemType::Fat32, |_, _| {})
            .await
            .unwrap();
        dev.0[1][40] = 0x81;
        let fat = 33 + u32::from_le_bytes(dev.0[1][36..40].try_into().unwrap()) as usize;
        let root = fat + fat - 33;
        dev.0[fat][12..16].copy_from_slice(&0xafff_fff8u32.to_le_bytes());
        dev.0[fat][16..20].copy_from_slice(&0xb000_0000u32.to_le_bytes());
        dev.0[root][..11].copy_from_slice(b"FIRMWAREBIN");
        dev.0[root][11] = 32;
        dev.0[root][12] = 24;
        dev.0[root][26] = 3;
        dev.0[root][28] = 3;
        dev.0[root + 1][..3].copy_from_slice(b"abc");
        dev.0[2][488..496].fill(0);
        let mut fs = FileSystem::mount(dev, s).await.unwrap();
        assert_eq!(
            fs.lookup("FIRMWARE.BIN", s).await.unwrap().name_utf16(),
            "firmware.bin".encode_utf16().collect::<std::vec::Vec<_>>()
        );
        let mut f = fs.open("firmware.bin", s).await.unwrap();
        fs.append(&mut f, &[5; 510], s).await.unwrap();
        assert_eq!(fs.device().0[33][12..20], [0; 8]);
        assert_eq!(fs.device().0[fat][12..16], 0xa000_0004u32.to_le_bytes());
        assert_eq!(fs.device().0[fat][16..20], 0xbfff_ffffu32.to_le_bytes());
        assert_eq!(fs.device().0[2][488..496], [0xff; 8]);
        f.data_length = u32::MAX.into();
        assert_eq!(fs.append(&mut f, &[1], s).await, Err(Error::FileTooLarge));
        fs.device_mut().0[root][11] |= 1;
        assert_eq!(fs.create("firmware.bin", s).await, Err(Error::ReadOnly));
    })
}

#[test]
fn fat32_refuses_small_media_before_any_write() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0xa5;512];4097]);
        let mut buf = [0; 512];
        let s = &mut Scratch::new(&mut buf);
        assert_eq!(
            quick_format(&mut dev, s, FileSystemType::Fat32, |_, _| {}).await,
            Err(Error::InvalidPartitionTable)
        );
        assert!(dev.0.iter().all(|b| b == &[0xa5; 512]));
    })
}

#[test]
fn exfat_logical_eof_and_uninitialized_tail_are_distinct() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];4097]);
        let mut buf = [0; 512];
        let s = &mut Scratch::new(&mut buf);
        quick_format(&mut dev, s, FileSystemType::ExFat, |_, _| {})
            .await
            .unwrap();
        let mut fs = FileSystem::mount(dev, s).await.unwrap();
        let mut f = fs.create("task", s).await.unwrap();
        fs.append(&mut f, &[0x55; 600], s).await.unwrap();
        let e = fs.lookup("task", s).await.unwrap();
        assert_eq!(e.data_length, 600);
        let mut dev = fs.into_device();
        let offset = e.primary.offset as usize;
        let slots = &mut dev.0[e.primary.lba as usize][offset..offset + 96];
        slots[40..48].copy_from_slice(&3u64.to_le_bytes());
        let sum = slots
            .chunks_exact(32)
            .enumerate()
            .fold(0, |v, (i, b)| entry_set_checksum_step(v, b, i == 0));
        slots[2..4].copy_from_slice(&sum.to_le_bytes());
        let mut fs = FileSystem::mount(dev, s).await.unwrap();
        let mut f = fs.open("task", s).await.unwrap();
        let mut data = [0xaa; 601];
        assert_eq!((f.len(), f.valid_len()), (600, 3));
        assert_eq!(fs.read_initialized(&mut f, &mut data, s).await.unwrap(), 3);
        assert_eq!(data[..4], [0x55, 0x55, 0x55, 0xaa]);
        assert_eq!(fs.read_initialized(&mut f, &mut data, s).await.unwrap(), 0);
        fs.seek(&mut f, 500).unwrap();
        assert_eq!(fs.read_initialized(&mut f, &mut data, s).await.unwrap(), 0);
        fs.seek(&mut f, 0).unwrap();
        assert_eq!(fs.read(&mut f, &mut data, s).await.unwrap(), 600);
        assert_eq!(data[3..600], [0; 597]);
        fs.append(&mut f, b"!", s).await.unwrap();
        let mut f = fs.open("task", s).await.unwrap();
        assert_eq!(fs.read(&mut f, &mut data, s).await.unwrap(), 601);
        assert_eq!(data[3..600], [0; 597]);
        assert_eq!(data[600], b'!');
        fs.remove("task", s).await.unwrap();
        assert_eq!(
            fs.free_space_bytes(s).await.unwrap(),
            fs.capacity_bytes().await - 3 * 512
        );
    })
}

#[test]
fn borrowed_mount_alias_policy_and_fsinfo_flush() {
    block_on_ready(async {
        let mut disk = Mem(::std::vec![[0;512];70001]);
        let mut bytes = [0; 512];
        let s = &mut Scratch::new(&mut bytes);
        quick_format(&mut disk, s, FileSystemType::Fat32, |_, _| {})
            .await
            .unwrap();
        {
            let mut fs = FileSystem::mount(&mut disk, s).await.unwrap();
            let mut f = fs.create("LongNameExample.bin", s).await.unwrap();
            fs.append(&mut f, b"test", s).await.unwrap();
            fs.open("LONGNA~1.BIN", s).await.unwrap();
            fs.set_short_aliases(false);
            assert_eq!(fs.create("LONGNA~1.BIN", s).await, Err(Error::InvalidPath));
            assert_eq!(fs.open("LongNameExample.bin", s).await.unwrap().len(), 4);
            fs.flush(s).await.unwrap();
            let n = u32::from_le_bytes(fs.device().0[2][488..492].try_into().unwrap());
            assert_eq!(n, fs.geometry().cluster_count - 2);
        }
        let mut fs = FileSystem::mount(&mut disk, s).await.unwrap();
        fs.open("LONGNA~1.BIN", s).await.unwrap();
    })
}

#[test]
fn exfat_rejects_forbidden_names_and_invalidates_usage_on_allocation() {
    block_on_ready(async {
        let mut disk = Mem(::std::vec![[0;512];4097]);
        let mut bytes = [0; 512];
        let s = &mut Scratch::new(&mut bytes);
        quick_format(&mut disk, s, FileSystemType::ExFat, |_, _| {})
            .await
            .unwrap();
        disk.0[1][112] = 0;
        let mut fs = FileSystem::mount(disk, s).await.unwrap();
        for path in ["a:b", "file?", "x*", "a\nb", "<a>", "a|b", "a\"b"] {
            assert_eq!(fs.create(path, s).await, Err(Error::InvalidPath));
        }
        let mut f = fs.create("a", s).await.unwrap();
        fs.append(&mut f, b"x", s).await.unwrap();
        assert_eq!(fs.device().0[1][112], 0xff);
        fs.truncate(&mut f, 0, s).await.unwrap();
        assert!(!fs.lookup("a", s).await.unwrap().no_fat_chain);
    })
}

struct FaultDisk {
    atomic: bool,
    batches: (usize, usize),
    flushes: usize,
    fail_flush: Option<usize>,
    stall_read: Option<u64>,
    media: Mem,
    fail_read: bool,
    reject_lba: Option<u64>,
    writes: usize,
    reads: usize,
}
impl AsyncBlockDevice for FaultDisk {
    type Error = ();
    fn sector_size(&self) -> usize {
        512
    }
    fn sector_count(&self) -> u64 {
        self.media.sector_count()
    }
    async fn read_sector(&mut self, lba: u64, b: &mut [u8]) -> Result<(), ()> {
        self.reads += 1;
        if self.stall_read == Some(lba) {
            self.stall_read = None;
            ::core::future::pending::<()>().await;
        }
        if self.fail_read {
            return Err(());
        }
        self.media.read_sector(lba, b).await
    }
    async fn write_sector(&mut self, lba: u64, b: &[u8]) -> Result<(), ()> {
        if self.reject_lba == Some(lba) {
            return Err(());
        }
        self.writes += 1;
        self.media.write_sector(lba, b).await
    }
    fn atomic_sector_writes(&self) -> bool {
        self.atomic
    }
    async fn read_sectors(&mut self, lba: u64, out: &mut [u8]) -> Result<(), ()> {
        self.batches.0 += 1;
        for (i, b) in out.chunks_exact_mut(512).enumerate() {
            self.read_sector(lba + i as u64, b).await?;
        }
        Ok(())
    }
    async fn write_sectors(&mut self, lba: u64, data: &[u8]) -> Result<(), ()> {
        self.batches.1 += 1;
        for (i, b) in data.chunks_exact(512).enumerate() {
            self.write_sector(lba + i as u64, b).await?;
        }
        Ok(())
    }
    async fn flush(&mut self) -> Result<(), ()> {
        self.flushes += 1;
        if self.fail_flush == Some(self.flushes) {
            return Err(());
        }
        Ok(())
    }
}

async fn fault_fixture(kind: FileSystemType, s: &mut Scratch<'_>) -> FileSystem<FaultDisk> {
    let mut media = Mem(::std::vec![[0;512];70001]);
    quick_format(&mut media, s, kind, |_, _| {}).await.unwrap();
    FileSystem::mount(
        FaultDisk {
            atomic: false,
            batches: (0, 0),
            flushes: 0,
            fail_flush: None,
            stall_read: None,
            media,
            fail_read: false,
            reject_lba: None,
            writes: 0,
            reads: 0,
        },
        s,
    )
    .await
    .unwrap()
}

#[test]
fn exclusive_create_seek_exact_read_and_lookup_errors() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut buf = [0; 512];
            let s = &mut Scratch::new(&mut buf);
            let mut fs = fault_fixture(kind, s).await;
            assert!(fs.exists("/", s).await.unwrap());
            assert!(!fs.exists("missing", s).await.unwrap());
            fs.create_dir_all("work", s).await.unwrap();
            let mut f = fs.create_new("work/固件.bin", s).await.unwrap();
            fs.append(&mut f, &[1; 512], s).await.unwrap();
            let mut other = fs.create_new("work/other", s).await.unwrap();
            fs.append(&mut other, b"x", s).await.unwrap();
            fs.append(&mut f, &[2; 512], s).await.unwrap();
            let before = fs.device().writes;
            assert_eq!(
                fs.create_new("WORK/固件.BIN", s).await,
                Err(Error::AlreadyExists)
            );
            assert_eq!(fs.create_new("work", s).await, Err(Error::AlreadyExists));
            assert_eq!(fs.device().writes, before);
            fs.seek(&mut f, 510).unwrap();
            let mut out = [0; 4];
            fs.read_exact(&mut f, &mut out, s).await.unwrap();
            assert_eq!(out, [1, 1, 2, 2]);
            fs.seek(&mut f, 0).unwrap();
            fs.read_exact(&mut f, &mut out, s).await.unwrap();
            assert_eq!(out, [1; 4]);
            fs.seek(&mut f, 1022).unwrap();
            assert_eq!(
                fs.read_exact(&mut f, &mut out, s).await,
                Err(Error::EndOfFile)
            );
            assert_eq!(out, [1; 4]);
            assert_eq!(fs.seek(&mut f, 1025), Err(Error::EndOfFile));
            assert_eq!(f.position(), 1022);
            fs.device_mut().fail_read = true;
            assert_eq!(fs.exists("work", s).await, Err(Error::Device(())));
        }
    })
}

#[test]
fn failed_shrink_never_releases_referenced_clusters() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut buf = [0; 512];
            let s = &mut Scratch::new(&mut buf);
            let mut fs = fault_fixture(kind, s).await;
            let mut f = fs.create_new("test", s).await.unwrap();
            fs.append(&mut f, &[0x5a; 1200], s).await.unwrap();
            let before = fs.free_space_bytes(s).await.unwrap();
            fs.device_mut().reject_lba = Some(f.primary.lba);
            for n in [300, 0] {
                assert_eq!(fs.truncate(&mut f, n, s).await, Err(Error::Device(())));
                assert_eq!(f.len(), 1200);
                assert_eq!(fs.refresh_free_space(s).await.unwrap(), before);
            }
            let mut fs = FileSystem::mount(fs.into_device(), s).await.unwrap();
            let mut f = fs.open("test", s).await.unwrap();
            let mut data = [0; 1200];
            fs.read_exact(&mut f, &mut data, s).await.unwrap();
            assert_eq!(data, [0x5a; 1200]);
            fs.device_mut().reject_lba = None;
            fs.truncate(&mut f, 300, s).await.unwrap();
            assert_eq!(fs.refresh_free_space(s).await.unwrap(), before + 1024);
        }
    })
}

#[test]
fn full_media_append_rejects_before_allocating_a_partial_chain() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut buf = [0; 512];
            let s = &mut Scratch::new(&mut buf);
            let mut fs = fault_fixture(kind, s).await;
            let mut f = fs.create_new("last", s).await.unwrap();
            fs.append(&mut f, &[42; 512], s).await.unwrap();
            let g = fs.geometry();
            let last = g.cluster_count + 1;
            // Leave just the final cluster free. Padding bits must not count.
            match kind {
                FileSystemType::ExFat => {
                    let map = fs.exfat_volume().unwrap().allocation_bitmap();
                    let first = g.cluster_lba(map.first_cluster).unwrap() as usize;
                    let (byte, bit) = map.position_for(last).unwrap();
                    let data = fs.device_mut().media.0[first..].as_flattened_mut();
                    data[..byte as usize].fill(0xff);
                    data[byte as usize] = (1 << bit) - 1;
                }
                FileSystemType::Fat32 => {
                    let first = g.partition.first_lba as usize + g.fat_offset as usize;
                    for copy in 0..2 {
                        let start = first + copy * g.fat_length as usize;
                        fs.device_mut().media.0[start..].as_flattened_mut()
                            [4 * 4..last as usize * 4]
                            .fill(0xff);
                    }
                }
            }
            let writes = fs.device().writes;
            fs.device_mut().reads = 0;
            let original = f;
            assert_eq!(fs.append(&mut f, &[0; 513], s).await, Err(Error::NoSpace));
            assert_eq!(f, original);
            assert_eq!(fs.device().writes, writes);
            if kind == FileSystemType::ExFat {
                assert!(fs.device().reads < 45);
            }
            assert_eq!(fs.free_space_bytes(s).await.unwrap(), 512);
            fs.append(&mut f, b"!", s).await.unwrap();
            assert_eq!(fs.refresh_free_space(s).await.unwrap(), 0);
        }
    })
}

#[test]
fn exfat_single_sector_update_and_split_entry_remount() {
    block_on_ready(async {
        let mut b = [0; 512];
        let s = &mut Scratch::new(&mut b);
        let mut fs = fault_fixture(FileSystemType::ExFat, s).await;
        let mut f = fs.create("one", s).await.unwrap();
        fs.append(&mut f, b"hello", s).await.unwrap();
        let before = fs.device().writes;
        fs.truncate(&mut f, 3, s).await.unwrap();
        assert_eq!(fs.device().writes - before, 1);
        assert_eq!(fs.create("one/", s).await, Err(Error::InvalidPath));
        // Two system entries + three short files + a four-slot file
        // leave slot 15 for the primary and place its stream in the next cluster.
        for name in ["two", "three", "sixteen-letters-x"] {
            fs.create(name, s).await.unwrap();
        }
        let mut split = fs.create("split", s).await.unwrap();
        assert_ne!({ split.primary.lba }, { split.stream.lba });
        fs.device_mut().atomic = true;
        let writes = fs.device().writes;
        assert_eq!(
            fs.session(s, &mut Workspace::new())
                .replace_atomic("split", "new")
                .await,
            Err(Error::AtomicReplaceUnsupported)
        );
        assert_eq!(fs.device().writes, writes);
        fs.append(&mut split, &[9; 1025], s).await.unwrap();
        fs.truncate(&mut split, 514, s).await.unwrap();
        let mut fs = FileSystem::mount(fs.into_device(), s).await.unwrap();
        assert_eq!(fs.open("one", s).await.unwrap().len(), 3);
        let mut split = fs.open("split", s).await.unwrap();
        assert_eq!(split.len(), 514);
        let mut out = [0; 514];
        fs.read_exact(&mut split, &mut out, s).await.unwrap();
        assert_eq!(out, [9; 514]);
    })
}

#[test]
fn session_path_helpers_preserve_files_and_borrow_only_output() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut b = [0; 512];
            let s = &mut Scratch::new(&mut b);
            let mut fs = fault_fixture(kind, s).await;
            let mut workspace = Workspace::new();
            let mut sd = fs.session(s, &mut workspace);
            assert_eq!(sd.kind(), kind);
            let before = sd.space().await.unwrap();
            sd.create_dir_all("/work").await.unwrap();
            assert!(sd.is_dir_empty("work").await.unwrap());
            sd.write_new("work/配置.ini", "mode=1").await.unwrap();
            assert_eq!(
                sd.write_new("work/配置.ini", "bad").await,
                Err(Error::AlreadyExists)
            );
            sd.append("work/配置.ini", "\n").await.unwrap();
            let mut small = [0xa5; 6];
            assert_eq!(
                sd.read("work/配置.ini", &mut small).await,
                Err(Error::BufferTooSmall { required: 7 })
            );
            assert_eq!(small, [0xa5; 6]);
            let mut buf = [0; 10];
            let text = sd.read_str("work/配置.ini", &mut buf).await.unwrap();
            assert!(sd.exists("work/配置.ini").await.unwrap());
            assert_eq!(text, "mode=1\n");
            let mut names = std::vec::Vec::new();
            sd.read_dir("/work", |e| {
                names.push(std::format!("{}", e.name()));
                true
            })
            .await
            .unwrap();
            assert_eq!(names, ["配置.ini"]);
            assert_eq!(
                sd.copy_new("work/配置.ini", "work/new", &mut [0; 3])
                    .await
                    .unwrap(),
                7
            );
            assert_eq!(
                sd.copy_new("work/new", "work/配置.ini", &mut [0; 2]).await,
                Err(Error::AlreadyExists)
            );
            sd.rename("work/new", "copy").await.unwrap();
            assert_eq!(sd.read_at("work/copy", 5, &mut small).await.unwrap(), 2);
            assert_eq!(&small[..2], b"1\n");
            sd.write("work/copy", [0xff]).await.unwrap();
            assert_eq!(
                sd.read_str("work/copy", &mut buf).await,
                Err(Error::InvalidUtf8)
            );
            assert_eq!(sd.metadata("work/copy").await.unwrap().data_length, 1);
            assert_eq!(sd.remove("work").await, Err(Error::DirectoryNotEmpty));
            for path in ["work/copy", "work/配置.ini", "work"] {
                sd.remove(path).await.unwrap();
            }
            sd.flush().await.unwrap();
            assert_eq!(sd.space().await.unwrap(), before);
        }
    });
}

#[test]
fn stream_modes_overwrite_extend_and_append_without_truncation() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut b = [0; 512];
            let s = &mut Scratch::new(&mut b);
            let mut fs = fault_fixture(kind, s).await;
            let mut workspace = Workspace::new();
            let mut sd = fs.session(s, &mut workspace);
            sd.append("trace", "abc").await.unwrap();
            let mut f = sd.open_append("trace").await.unwrap();
            f.rewind();
            f.write_all(b"de").await.unwrap();
            assert_eq!(f.position(), 5);
            assert_eq!(f.truncate(0).await, Err(Error::ReadOnly));
            f.close().await.unwrap();
            let mut f = sd.open_rw("trace").await.unwrap();
            f.seek(3).unwrap();
            f.write_all(b"12345").await.unwrap();
            assert_eq!(f.len(), 8);
            f.truncate(7).await.unwrap();
            assert_eq!(f.remaining(), 0);
            f.close().await.unwrap();
            let mut f = sd.open("trace").await.unwrap();
            assert_eq!(f.write_all(b"bad").await, Err(Error::ReadOnly));
            let mut out = [0; 7];
            f.read_exact(&mut out).await.unwrap();
            assert_eq!(&out, b"abc1234");
            assert_eq!(f.read(&mut out).await.unwrap(), 0);
        }
    });
}

#[cfg(feature = "embedded-io")]
#[test]
fn generic_embedded_io_stream_supports_relative_seeks() {
    use embedded_io_async::{Read, Seek, SeekFrom, Write};
    async fn roundtrip<T: Read + Write + Seek>(f: &mut T) {
        Write::write_all(f, b"abcdef").await.unwrap();
        assert_eq!(Seek::seek(f, SeekFrom::End(-3)).await.unwrap(), 3);
        let mut out = [0; 3];
        Read::read_exact(f, &mut out).await.unwrap();
        assert_eq!(&out, b"def");
        assert!(Seek::seek(f, SeekFrom::Current(-7)).await.is_err());
        assert_eq!(Seek::seek(f, SeekFrom::Current(0)).await.unwrap(), 6);
        Write::flush(f).await.unwrap();
    }
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut b = [0; 512];
            let s = &mut Scratch::new(&mut b);
            let mut fs = fault_fixture(kind, s).await;
            let mut w = Workspace::new();
            let mut sd = fs.session(s, &mut w);
            let mut file = sd.create_new("data").await.unwrap();
            roundtrip(&mut file).await;
        }
    })
}

#[test]
fn detached_handle_fits_embedded_budget() {
    assert_eq!(::core::mem::size_of::<EntryLocator>(), 10);
    assert!(::core::mem::size_of::<crate::File>() <= 288);
}

#[test]
fn preallocation_zeroes_stale_tail_and_recovery_preserves_complete_records() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut sector = [0; 512];
            let s = &mut Scratch::new(&mut sector);
            let mut fs = fault_fixture(kind, s).await;
            let w = &mut Workspace::new();
            {
                let mut sd = fs.session(s, w);
                let mut f = sd.create_new("log").await.unwrap();
                f.write_all(b"a\nold contents\n").await.unwrap();
                f.truncate(2).await.unwrap();
                f.preallocate(2049).await.unwrap();
                f.preallocate(1).await.unwrap();
                assert_eq!((f.len(), f.position()), (2049, 2));
                assert_eq!(
                    f.valid_len(),
                    if kind == FileSystemType::ExFat {
                        2
                    } else {
                        2049
                    }
                );
                let mut data = [0xff; 2047];
                f.read_exact(&mut data).await.unwrap();
                assert!(data.iter().all(|&b| b == 0));
                f.seek(2).unwrap();
                let mut buf = [0; 8];
                let mut writer = f.buffered_writer(&mut buf).unwrap();
                writer.write_all(b"b").await.unwrap();
                writer.write_all(b"\r\n").await.unwrap();
                assert_eq!(writer.pending(), 3);
                writer.write_all(b"broken").await.unwrap();
                writer.finish().await.unwrap();
                assert_eq!(f.position(), 11);
            }
            let mut fs = FileSystem::mount(fs.into_device(), s).await.unwrap();
            let mut sd = fs.session(s, w);
            let mut f = sd.open_rw("log").await.unwrap();
            let mut buf = [0; 7];
            assert_eq!(f.complete_lines_len(&mut buf).await.unwrap(), 5);
            assert_eq!(f.position(), 0);
            assert_eq!(f.recover_lines(&mut buf).await.unwrap(), 5);
            assert_eq!(f.recover_lines(&mut buf).await.unwrap(), 5);
            f.write_all(b"c\n").await.unwrap();
            f.close().await.unwrap();
            assert_eq!(sd.read("log", &mut buf).await.unwrap(), b"a\nb\r\nc\n");
        }
    })
}

#[test]
fn buffered_lines_preserve_cursor_and_skip_oversize_records() {
    block_on_ready(async {
        let mut sector = [0; 512];
        let s = &mut Scratch::new(&mut sector);
        let mut fs = fault_fixture(FileSystemType::ExFat, s).await;
        let w = &mut Workspace::new();
        let mut sd = fs.session(s, w);
        sd.write("data", "a\n123456\nb\r\nend").await.unwrap();
        let mut f = sd.open("data").await.unwrap();
        assert_eq!(f.preallocate(99).await, Err(Error::ReadOnly));
        assert!(matches!(
            f.buffered_writer(&mut [0; 4]),
            Err(Error::ReadOnly)
        ));
        assert!(matches!(
            f.buffered_reader(&mut []),
            Err(Error::BufferTooSmall { required: 1 })
        ));
        let mut cache = [0; 4];
        let mut line = [0; 3];
        let mut r = f.buffered_reader(&mut cache).unwrap();
        assert_eq!(r.read_line(&mut line).await.unwrap(), 2);
        assert_eq!(f.position(), 2);
        let mut r = f.buffered_reader(&mut cache).unwrap();
        assert_eq!(
            r.read_line(&mut line).await,
            Err(Error::BufferTooSmall { required: 7 })
        );
        assert_eq!(r.read_line(&mut line).await.unwrap(), 3);
        assert_eq!(&line, b"b\r\n");
        assert_eq!(r.read_line(&mut line).await.unwrap(), 3);
        assert_eq!(&line, b"end");
        assert_eq!(r.read_line(&mut line).await.unwrap(), 0);
    })
}

#[test]
fn failed_recovery_does_not_publish_a_shorter_log() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut sector = [0; 512];
            let s = &mut Scratch::new(&mut sector);
            let mut fs = fault_fixture(kind, s).await;
            let mut f = fs.create("log", s).await.unwrap();
            fs.append(&mut f, b"ok\nbad", s).await.unwrap();
            let writes = fs.device().writes;
            assert!(fs.preallocate(&mut f, u64::MAX, s).await.is_err());
            assert_eq!(fs.device().writes, writes);
            fs.device_mut().reject_lba = Some(f.primary.lba);
            let w = &mut Workspace::new();
            let mut sd = fs.session(s, w);
            let mut log = sd.open_rw("log").await.unwrap();
            assert_eq!(
                log.recover_lines(&mut [0; 16]).await,
                Err(Error::Device(()))
            );
            assert_eq!(log.len(), 6);
            let mut fs = FileSystem::mount(fs.into_device(), s).await.unwrap();
            let mut sd = fs.session(s, w);
            assert_eq!(sd.read("log", &mut [0; 6]).await.unwrap(), b"ok\nbad");
        }
    })
}

#[test]
fn small_buffered_operations_coalesce_sector_io() {
    block_on_ready(async {
        let mut sector = [0; 512];
        let s = &mut Scratch::new(&mut sector);
        let mut fs = fault_fixture(FileSystemType::ExFat, s).await;
        let w = &mut Workspace::new();
        let mut cache = [0; 512];
        let mut sd = fs.session(s, w);
        sd.write("log", [0u8; 512]).await.unwrap();
        let writes = fs.device().writes;
        let mut sd = fs.session(s, w);
        let mut f = sd.open_rw("log").await.unwrap();
        let mut writer = f.buffered_writer(&mut cache).unwrap();
        for _ in 0..256 {
            writer.write_all(b"x\n").await.unwrap();
        }
        writer.finish().await.unwrap();
        assert_eq!(fs.device().writes - writes, 1);
        let reads = fs.device().reads;
        let mut sd = fs.session(s, w);
        let mut f = sd.open("log").await.unwrap();
        let mut reader = f.buffered_reader(&mut cache).unwrap();
        let mut line = [0; 2];
        for _ in 0..256 {
            assert_eq!(reader.read_line(&mut line).await.unwrap(), 2);
            assert_eq!(&line, b"x\n");
        }
        assert!(fs.device().reads - reads < 10);
    })
}

#[test]
fn buffered_text_and_binary_records_are_independent_of_cache_size() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut sector = [0; 512];
            let s = &mut Scratch::new(&mut sector);
            let mut fs = fault_fixture(kind, s).await;
            let w = &mut Workspace::new();
            let mut sd = fs.session(s, w);
            sd.write("records", b"\r\n\xe6\x97\xa5\r\n\xff\nabc\0x\0last\r")
                .await
                .unwrap();
            for cap in [1, 2, 3, 5, 32] {
                let mut cache = [0; 32];
                let mut line = [0; 8];
                let mut f = sd.open("records").await.unwrap();
                let mut reader = f.buffered_reader(&mut cache[..cap]).unwrap();
                assert_eq!(reader.read_line_str(&mut line).await.unwrap(), Some(""));
                assert_eq!(reader.read_line_str(&mut line).await.unwrap(), Some("日"));
                assert_eq!(
                    reader.read_line_str(&mut line).await,
                    Err(Error::InvalidUtf8)
                );
                assert_eq!(
                    reader.read_until(0, &mut line[..2]).await,
                    Err(Error::BufferTooSmall { required: 4 })
                );
                assert_eq!(reader.read_until(0, &mut line).await.unwrap(), 2);
                assert_eq!(&line[..2], b"x\0");
                assert_eq!(
                    reader.read_line_str(&mut line).await.unwrap(),
                    Some("last\r")
                );
                assert_eq!(reader.read_line_str(&mut line).await.unwrap(), None);
                assert!(reader.fill_buf().await.unwrap().is_empty());
                reader.consume(usize::MAX);
                assert_eq!(f.position(), f.len());
            }
        }
    })
}

#[cfg(feature = "embedded-io")]
#[test]
fn buffered_adapters_work_through_generic_embedded_io() {
    use embedded_io_async::{BufRead, Write};
    async fn produce<W: Write>(w: &mut W) {
        assert_eq!(w.write(b"a").await.unwrap(), 1);
        assert_eq!(w.write(b"bcd").await.unwrap(), 2);
        assert_eq!(w.write(b"").await.unwrap(), 0);
        w.write_all(b"defghi").await.unwrap();
        w.flush().await.unwrap();
    }
    async fn consume<R: BufRead>(r: &mut R) {
        assert_eq!(r.fill_buf().await.unwrap(), b"abc");
        r.consume(1);
        assert_eq!(r.fill_buf().await.unwrap(), b"bc");
        let mut bytes = [0; 5];
        r.read_exact(&mut bytes).await.unwrap();
        assert_eq!(&bytes, b"bcdef");
        assert_eq!(r.fill_buf().await.unwrap(), b"ghi");
    }
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut sector = [0; 512];
            let s = &mut Scratch::new(&mut sector);
            let mut fs = fault_fixture(kind, s).await;
            let mut work = Workspace::new();
            let mut sd = fs.session(s, &mut work);
            let mut file = sd.create_new("stream").await.unwrap();
            file.preallocate(5).await.unwrap();
            let mut cache = [0; 3];
            produce(&mut file.buffered_writer(&mut cache).unwrap()).await;
            file.rewind();
            consume(&mut file.buffered_reader(&mut cache).unwrap()).await;
            assert_eq!(file.position(), 6);
            let mut tail = [0; 3];
            file.read_exact(&mut tail).await.unwrap();
            assert_eq!(&tail, b"ghi");
        }
    })
}

#[test]
fn cancelled_read_ahead_does_not_advance_the_file() {
    use ::core::task::{Context, Poll, Waker};
    block_on_ready(async {
        let mut sector = [0; 512];
        let s = &mut Scratch::new(&mut sector);
        let mut fs = fault_fixture(FileSystemType::ExFat, s).await;
        let mut work = Workspace::new();
        let mut sd = fs.session(s, &mut work);
        sd.write("cancel", [0x5a; 1024]).await.unwrap();
        let entry = sd.metadata("cancel").await.unwrap();
        assert!(entry.no_fat_chain);
        let first = fs.geometry().cluster_lba(entry.first_cluster).unwrap();
        fs.device_mut().stall_read = Some(first + 1);
        let mut sd = fs.session(s, &mut work);
        let mut file = sd.open("cancel").await.unwrap();
        let mut cache = [0; 1024];
        let mut reader = file.buffered_reader(&mut cache).unwrap();
        {
            let mut pending = ::core::pin::pin!(reader.fill_buf());
            assert!(matches!(
                pending
                    .as_mut()
                    .poll(&mut Context::from_waker(Waker::noop())),
                Poll::Pending
            ));
        }
        assert_eq!(reader.fill_buf().await.unwrap().len(), 1024);
        assert_eq!(file.position(), 0);
    })
}

#[test]
fn reusable_open_policies_preserve_existing_bytes_and_validate_before_io() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut sector = [0; 512];
            let s = &mut Scratch::new(&mut sector);
            let mut fs = fault_fixture(kind, s).await;
            let mut w = Workspace::new();
            let mut sd = fs.session(s, &mut w);
            let update = OpenOptions::new().write(true).create(true);
            for invalid in [
                OpenOptions::new().create(true),
                update.append(true).truncate(true),
            ] {
                assert!(matches!(
                    sd.open_with("a", invalid).await,
                    Err(Error::InvalidOpenOptions)
                ));
            }
            assert!(!sd.exists("a").await.unwrap());
            let mut f = sd.open_with("a", update).await.unwrap();
            f.write_all(b"xyz").await.unwrap();
            f.close().await.unwrap();
            let mut f = sd.open_with("a", update).await.unwrap();
            f.write_all(b"A").await.unwrap();
            f.close().await.unwrap();
            assert!(matches!(
                sd.open_with("a", update.create_new(true).truncate(true))
                    .await,
                Err(Error::AlreadyExists)
            ));
            assert_eq!(sd.read("a", &mut [0; 4]).await.unwrap(), b"Ayz");
            let mut f = sd
                .open_with("a", OpenOptions::new().append(true))
                .await
                .unwrap();
            f.rewind();
            f.write_all(b"!").await.unwrap();
            assert_eq!(f.len(), 4);
            assert!(
                sd.open_with("a", update.truncate(true))
                    .await
                    .unwrap()
                    .is_empty()
            );
        }
    })
}

#[test]
fn paths_and_depth_first_walk_are_bounded_and_skip_subtrees() {
    assert_eq!(normalize_path("//a//层/", &mut [0; 32]).unwrap(), "/a/层");
    assert_eq!(normalize_path("///", &mut [0; 1]).unwrap(), "/");
    assert_eq!(normalize_path("a/..", &mut [0; 4]), Err(Error::InvalidPath));
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut sector = [0; 512];
            let s = &mut Scratch::new(&mut sector);
            let mut fs = fault_fixture(kind, s).await;
            let mut w = Workspace::new();
            let mut sd = fs.session(s, &mut w);
            assert_eq!(
                sd.create_dir_all("bad/../leaf").await,
                Err(Error::InvalidPath)
            );
            assert!(!sd.exists("bad").await.unwrap());
            sd.create_dir_all("/").await.unwrap();
            assert!(sd.is_dir_empty("///").await.unwrap());
            sd.create_dir_all("//a//层/").await.unwrap();
            sd.write("a/层/one", "1").await.unwrap();
            sd.create_dir_all("a/omit").await.unwrap();
            sd.write("a/omit/two", "2").await.unwrap();
            sd.write("a/last", "3").await.unwrap();
            sd.write("root", "4").await.unwrap();
            assert!(!sd.is_dir_empty("/").await.unwrap());
            assert_eq!(sd.remove("root/").await, Err(Error::NotDirectory));
            assert_eq!(sd.rename("root/", "lost").await, Err(Error::NotDirectory));
            assert_eq!(sd.read("root", &mut [0; 1]).await.unwrap(), b"4");
            let mut seen = std::vec::Vec::new();
            sd.walk("/", &mut [0; 32], |name, _| {
                seen.push(std::string::String::from(name));
                if name == "/a/omit" {
                    Walk::Skip
                } else {
                    Walk::Continue
                }
            })
            .await
            .unwrap();
            assert_eq!(
                seen,
                ["/a", "/a/层", "/a/层/one", "/a/omit", "/a/last", "/root"]
            );
            let mut n = 0;
            sd.walk("a//", &mut [0; 32], |_, _| {
                n += 1;
                Walk::Stop
            })
            .await
            .unwrap();
            assert_eq!(n, 1);
            assert_eq!(
                sd.walk("/a", &mut [0; 4], |_, _| Walk::Continue).await,
                Err(Error::BufferTooSmall { required: 6 })
            );
        }
    })
}

#[test]
fn multi_sector_io_batches_adjacent_runs_and_preserves_neighbors() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut sector = [0; 2048];
            let s = &mut Scratch::new(&mut sector);
            let mut fs = fault_fixture(kind, s).await;
            let mut file = fs.create("file", s).await.unwrap();
            fs.append(&mut file, &[1; 512], s).await.unwrap();
            let mut other = fs.create("guard", s).await.unwrap();
            fs.append(&mut other, &[2; 512], s).await.unwrap();
            fs.append(&mut file, &[3; 2048], s).await.unwrap();
            fs.device_mut().batches = (0, 0);
            fs.seek(&mut file, 1).unwrap();
            fs.write(&mut file, &[4; 2558], s).await.unwrap();
            fs.seek(&mut file, 0).unwrap();
            let mut data = [0; 2560];
            fs.read_exact(&mut file, &mut data, s).await.unwrap();
            assert_eq!((data[0], data[2559]), (1, 3));
            assert!(data[1..2559].iter().all(|&b| b == 4));
            assert_eq!(fs.device().batches, (1, 1));
            fs.seek(&mut other, 0).unwrap();
            fs.read_exact(&mut other, &mut data[..512], s)
                .await
                .unwrap();
            assert_eq!(data[..512], [2; 512]);
        }
    })
}

#[test]
fn replacement_keeps_one_name_and_reclaims_old_clusters() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            let mut sector = [0; 1024];
            let s = &mut Scratch::new(&mut sector);
            let mut fs = fault_fixture(kind, s).await;
            let mut w = Workspace::new();
            let mut sd = fs.session(s, &mut w);
            sd.write("settings.ini", "").await.unwrap();
            let free = sd.space().await.unwrap().free;
            let writes = fs.device().writes;
            assert_eq!(
                fs.session(s, &mut w)
                    .replace_atomic("settings.ini", "new")
                    .await,
                Err(Error::AtomicReplaceUnsupported)
            );
            assert_eq!(fs.device().writes, writes);
            fs.session(s, &mut w)
                .replace("settings.ini", [1; 1300])
                .await
                .unwrap();
            fs.device_mut().atomic = true;
            let mut sd = fs.session(s, &mut w);
            sd.replace_atomic("settings.ini", [2; 2049]).await.unwrap();
            assert_eq!(
                sd.read("settings.ini", &mut [0; 2049]).await.unwrap(),
                &[2; 2049]
            );
            sd.replace_atomic("settings.ini", "").await.unwrap();
            assert_eq!(sd.space().await.unwrap().free, free);
            assert_eq!(
                sd.replace_atomic("missing", "x").await,
                Err(Error::PathNotFound)
            );
            let mut fs = FileSystem::mount(fs.into_device(), s).await.unwrap();
            assert_eq!(fs.refresh_free_space(s).await.unwrap(), free);
            assert!(fs.open("settings.ini", s).await.unwrap().is_empty());
        }
    })
}

#[test]
fn interrupted_replacement_never_frees_the_visible_chain() {
    block_on_ready(async {
        for kind in [FileSystemType::ExFat, FileSystemType::Fat32] {
            for phase in 0..=3 {
                let mut sector = [0; 512];
                let s = &mut Scratch::new(&mut sector);
                let mut fs = fault_fixture(kind, s).await;
                let mut w = Workspace::new();
                fs.session(s, &mut w)
                    .write("config", [1; 900])
                    .await
                    .unwrap();
                let old = fs.open("config", s).await.unwrap();
                let dev = fs.device_mut();
                dev.atomic = true;
                if phase == 0 {
                    dev.reject_lba = Some(old.primary.lba);
                } else {
                    dev.fail_flush = Some(dev.flushes + phase);
                }
                assert_eq!(
                    fs.session(s, &mut w)
                        .replace_atomic("config", [2; 900])
                        .await,
                    Err(Error::Device(()))
                );
                let mut fs = FileSystem::mount(fs.into_device(), s).await.unwrap();
                let mut data = [0; 900];
                let expected = if phase < 2 { 1 } else { 2 };
                assert_eq!(
                    fs.session(s, &mut w)
                        .read("config", &mut data)
                        .await
                        .unwrap(),
                    &[expected; 900]
                );
            }
        }
    })
}

mod extensions;

#[test]
fn fat32_full_long_name_slots() {
    block_on_ready(async {
        let mut dev = Mem(::std::vec![[0;512];70001]);
        let mut buf = [0; 512];
        let s = &mut Scratch::new(&mut buf);
        quick_format(&mut dev, s, FileSystemType::Fat32, |_, _| {}).await.unwrap();
        let mut fs = FileSystem::mount(dev, s).await.unwrap();
        // No terminator is stored when the last VFAT name slot is full.
        for units in [13, 26, 247] {
            let name = "a".repeat(units);
            fs.create_new(&name, s).await.unwrap();
            assert_eq!(fs.lookup(&name, s).await.unwrap().name_utf16().len(), units);
            fs.remove(&name, s).await.unwrap();
        }
    });
}
