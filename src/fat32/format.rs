use super::{MASK, MAX, MIN};
use crate::{AsyncBlockDevice, Error, Scratch};

const RESERVED: u32 = 32;

fn layout(length: u32) -> Option<(u32, u32)> {
    // FAT32 is determined by the count of data clusters, never by a label.
    // Use 4 KiB clusters on medium cards and cap at 32 KiB.
    let mut spc = match length {
        0..=532_480 => 1,
        532_481..=16_777_216 => 8,
        16_777_217..=33_554_432 => 16,
        33_554_433..=67_108_864 => 32,
        _ => 64,
    };
    loop {
        let n = length.checked_sub(RESERVED)?;
        let fat = ((u64::from(n) + 2 * u64::from(spc)).div_ceil(128 * u64::from(spc) + 2)) as u32;
        let count = n.checked_sub(2 * fat)? / spc;
        if (MIN..=MAX).contains(&count) {
            return Some((spc, fat));
        }
        if spc == 1 {
            return None;
        }
        spc /= 2;
    }
}

pub(crate) async fn format<D: AsyncBlockDevice>(
    device: &mut D,
    scratch: &mut Scratch<'_>,
    mut report: impl FnMut(u64, u64),
) -> Result<(), Error<D::Error>> {
    if device.sector_size() != 512 {
        return Err(Error::UnsupportedSectorSize);
    }
    scratch.require(512).map_err(|_| Error::InvalidSectorSize)?;
    let length = u32::try_from(device.sector_count().saturating_sub(1))
        .map_err(|_| Error::InvalidPartitionTable)?;
    let (spc, fat) = layout(length).ok_or(Error::InvalidPartitionTable)?;
    let root = 1 + RESERVED + 2 * fat;
    let total = u64::from(root + spc);
    for lba in 0..=RESERVED {
        let b = scratch.sector(512);
        b.fill(0);
        match lba {
            0 => {
                b[450] = 0x0c;
                b[454..458].copy_from_slice(&1u32.to_le_bytes());
                b[458..462].copy_from_slice(&length.to_le_bytes());
            }
            1 | 7 => {
                b[..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
                b[3..11].copy_from_slice(b"MSWIN4.1");
                b[11..13].copy_from_slice(&512u16.to_le_bytes());
                b[13] = spc as u8;
                b[14] = RESERVED as u8;
                b[16] = 2;
                b[21] = 0xf8;
                b[24] = 63;
                b[26] = 255;
                b[28] = 1;
                b[32..36].copy_from_slice(&length.to_le_bytes());
                b[36..40].copy_from_slice(&fat.to_le_bytes());
                b[44] = 2;
                b[48] = 1;
                b[50] = 6;
                b[64] = 0x80;
                b[66] = 0x29;
                b[67..71].copy_from_slice(&0x54455359u32.to_le_bytes());
                b[71..82].copy_from_slice(b"NO NAME    ");
                b[82..90].copy_from_slice(b"FAT32   ");
                b[90..92].copy_from_slice(&[0xeb, 0xfe]);
            }
            2 | 8 => {
                b[..4].copy_from_slice(b"RRaA");
                b[484..488].copy_from_slice(b"rrAa");
                let free = (length - RESERVED - 2 * fat) / spc - 1;
                b[488..492].copy_from_slice(&free.to_le_bytes());
                b[492..496].copy_from_slice(&3u32.to_le_bytes());
            }
            3 | 9 => {}
            _ => {
                device
                    .write_sector(lba.into(), b)
                    .await
                    .map_err(Error::Device)?;
                continue;
            }
        }
        b[510..512].copy_from_slice(&[0x55, 0xaa]);
        device
            .write_sector(lba.into(), b)
            .await
            .map_err(Error::Device)?;
    }
    // Unlike exFAT there is no allocation bitmap. Clear both entire FATs.
    let mut lba = 1 + RESERVED;
    while lba < root + spc {
        let n = (scratch.len() / 512).min((root + spc - lba) as usize);
        let out = &mut scratch.sectors(512)[..n * 512];
        out.fill(0);
        for start in [1 + RESERVED, 1 + RESERVED + fat] {
            if (lba..lba + n as u32).contains(&start) {
                let i = (start - lba) as usize * 512;
                out[i..i + 4].copy_from_slice(&0x0fff_fff8u32.to_le_bytes());
                out[i + 4..i + 8].copy_from_slice(&MASK.to_le_bytes());
                out[i + 8..i + 12].copy_from_slice(&MASK.to_le_bytes());
            }
        }
        device
            .write_sectors(lba.into(), out)
            .await
            .map_err(Error::Device)?;
        lba += n as u32;
        if u64::from(lba) < total {
            report(lba.into(), total);
        }
    }
    device.flush().await.map_err(Error::Device)?;
    report(total, total);
    Ok(())
}
