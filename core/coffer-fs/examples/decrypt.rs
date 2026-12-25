// SPDX-License-Identifier: GPL-3.0-or-later
//! Writes the decrypted volume of a TEST container to a raw image, to study
//! or fuzz its filesystem. Usage: decrypt <container> <password> <out.img>
use coffer_volume::{open_volume, BlockDevice, CancelToken, Credentials, FileDevice};
use std::io::Write;
use std::sync::Arc;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    let dev: Arc<dyn BlockDevice> = Arc::new(FileDevice::open(&a[1], false)?);
    let mut creds = Credentials::new(a[2].as_bytes());
    creds.prf_hint = Some(coffer_crypto::Prf::Sha512);
    let v = open_volume(dev, &creds, &CancelToken::new())?;
    let mut out = std::fs::File::create(&a[3])?;
    let mut buf = vec![0u8; 4 << 20];
    let mut off = 0;
    while off < v.len() {
        let n = buf.len().min((v.len() - off) as usize);
        v.read_at(off, &mut buf[..n])?;
        out.write_all(&buf[..n])?;
        off += n as u64;
    }
    Ok(())
}
