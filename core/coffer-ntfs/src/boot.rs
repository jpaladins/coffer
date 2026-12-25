// SPDX-License-Identifier: GPL-3.0-or-later
use crate::bytes::{corrupted, r16, r64};
use coffer_crypto::CofferError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BootInfo {
    pub sector: u32,
    pub cluster: u32,
    pub clusters: u64,
    pub mft_lcn: u64,
    pub mirror_lcn: u64,
    pub record: u32,
    pub index_block: u32,
}

/// Sizes stored as a number of clusters, or as -log2(bytes) when negative.
fn size_field(v: u8, cluster: u32) -> Option<u32> {
    let v = v as i8;
    if v > 0 {
        cluster.checked_mul(v as u32)
    } else {
        1u32.checked_shl(u32::from(v.unsigned_abs()))
    }
}

pub fn parse_boot(s: &[u8], device_len: u64) -> Result<BootInfo, CofferError> {
    if s.get(3..11) != Some(b"NTFS    ".as_slice()) || r16(s, 510)? != 0xAA55 {
        return Err(corrupted("bad boot sector"));
    }
    let sector = u32::from(r16(s, 11)?);
    let per_cluster = match s[13] {
        n @ 1..=128 => u32::from(n),
        n if n >= 0xF4 => 1u32 << (256 - u32::from(n)),
        _ => 0,
    };
    if !matches!(sector, 512 | 1024 | 2048 | 4096) || !per_cluster.is_power_of_two() {
        return Err(corrupted("bad sector or cluster size"));
    }
    let cluster = sector * per_cluster;
    if cluster > 2 << 20 {
        return Err(corrupted("bad cluster size"));
    }
    let sectors = r64(s, 40)?;
    let bytes = sectors.checked_mul(u64::from(sector));
    if sectors == 0 || bytes.is_none_or(|b| b > device_len) {
        return Err(corrupted("the filesystem is larger than the volume"));
    }
    let info = BootInfo {
        sector,
        cluster,
        clusters: sectors / u64::from(per_cluster),
        mft_lcn: r64(s, 48)?,
        mirror_lcn: r64(s, 56)?,
        record: size_field(s[64], cluster).unwrap_or(0),
        index_block: size_field(s[68], cluster).unwrap_or(0),
    };
    if !matches!(info.record, 512 | 1024 | 2048 | 4096)
        || !(512..=65536).contains(&info.index_block)
        || !info.index_block.is_power_of_two()
        || info.mft_lcn >= info.clusters
        || info.mirror_lcn >= info.clusters
    {
        return Err(corrupted("bad boot sector values"));
    }
    Ok(info)
}
