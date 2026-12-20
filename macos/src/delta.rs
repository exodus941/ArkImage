//! Delta updates (ported from ArkVid): a patch turns one released exe into the next. It is
//! zstd with the old exe as a prefix (as `zstd --patch-from`), so only the changes are stored.
//! ArkVid measured 0.7.9 to 0.8.0: 618 KB for a 122 MB exe, byte for byte equal.

use zstd::zstd_safe::{CCtx, CParameter, DCtx, DParameter, InBuffer, OutBuffer};

/// A window that covers the whole old file (zstd needs it to reach back that far).
fn window_log(len: usize) -> u32 {
    let mut w = 20u32;
    while (1usize << w) < len && w < 31 {
        w += 1;
    }
    w
}

/// The patch that makes `new` from `old`.
pub fn make(old: &[u8], new: &[u8]) -> Result<Vec<u8>, String> {
    let w = window_log(old.len().max(new.len()));
    let mut c = CCtx::create();
    let set = |c: &mut CCtx, p| c.set_parameter(p).map(|_| ()).map_err(|e| format!("zstd: {e}"));
    // Level 19 without long-distance matching, with 2^27 tables. Measured on the real
    // 0.7.9 to 0.8.0 exes: this 618 KB in 16 s; with long-distance matching at level 16
    // and up, 113 MB (it found nothing once the libraries moved 0.55 MB in the exe).
    // The window stays window_log(max): 0.7.9 copies refuse a larger one.
    set(&mut c, CParameter::CompressionLevel(19))?;
    set(&mut c, CParameter::WindowLog(w))?;
    set(&mut c, CParameter::HashLog(27))?;
    set(&mut c, CParameter::ChainLog(27))?;
    c.ref_prefix(old).map_err(|e| format!("zstd: {e}"))?;
    let mut out = vec![0u8; zstd::zstd_safe::compress_bound(new.len())];
    let n = c.compress2(&mut out[..], new).map_err(|e| format!("zstd: {e}"))?;
    out.truncate(n);
    Ok(out)
}

/// `new` from `old` and the patch; `len` is the new file's size.
pub fn apply(old: &[u8], patch: &[u8], len: usize) -> Result<Vec<u8>, String> {
    let w = window_log(old.len().max(len));
    let mut d = DCtx::create();
    d.set_parameter(DParameter::WindowLogMax(w)).map_err(|e| format!("zstd: {e}"))?;
    d.ref_prefix(old).map_err(|e| format!("zstd: {e}"))?;
    let mut out = vec![0u8; len];
    let mut ob = OutBuffer::around(&mut out[..]);
    let mut ib = InBuffer::around(patch);
    while ib.pos() < patch.len() {
        let before = (ib.pos(), ob.pos());
        d.decompress_stream(&mut ob, &mut ib).map_err(|e| format!("patch: {e}"))?;
        if (ib.pos(), ob.pos()) == before {
            return Err("patch: no progress".into());
        }
    }
    let got = ob.pos();
    if got != len {
        return Err(format!("patch made {got} bytes, not {len}"));
    }
    Ok(out)
}

/// SHA-256 in lowercase hex.
pub fn sha256(b: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(b).iter().map(|x| format!("{x:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn patch_round_trips_and_is_small() {
        // 4 MB that stays, a little that changes
        let mut old: Vec<u8> = (0..4_000_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
        let mut new = old.clone();
        new[1_000_000..1_000_100].copy_from_slice(&[7u8; 100]);
        new.extend_from_slice(b"appended");
        let p = make(&old, &new).unwrap();
        assert!(p.len() < 2_000, "patch {} bytes", p.len());
        assert_eq!(apply(&old, &p, new.len()).unwrap(), new);
        // a different old file does not give the new one
        old[5] ^= 0xFF;
        assert_ne!(apply(&old, &p, new.len()).ok(), Some(new));
    }
}


#[cfg(test)]
mod real {
    /// A published patch applied to the archived published exe it starts from:
    /// ARKIMAGE_PATCH_OLD (exe), ARKIMAGE_PATCH (zpatch), ARKIMAGE_PATCH_NEW (expected exe).
    #[test]
    #[ignore]
    fn published_patch_gives_the_published_exe() {
        let r = |k: &str| std::fs::read(std::env::var(k).unwrap()).unwrap();
        let (old, patch, new) = (r("ARKIMAGE_PATCH_OLD"), r("ARKIMAGE_PATCH"), r("ARKIMAGE_PATCH_NEW"));
        let got = super::apply(&old, &patch, new.len()).unwrap();
        eprintln!("patch {} bytes, exe {} bytes", patch.len(), new.len());
        assert_eq!(super::sha256(&got), super::sha256(&new));
    }
}
