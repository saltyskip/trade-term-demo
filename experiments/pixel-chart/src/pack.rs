//! Compresses an image on several cores into one ordinary zlib stream.
use flate2::{Compress, Compression, FlushCompress, Status};

const MOD: u64 = 65521;

/// `pixels` is RGBA; `keep` is how many of the 4 channels to send.
pub fn zlib(pixels: &[u8], keep: usize) -> Vec<u8> {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(8);
    // Not worth a thread below about a quarter of a megabyte.
    let part = (pixels.len() / 4).div_ceil(threads).max(65_536) * 4;
    let count = pixels.len().div_ceil(part);
    let parts: Vec<(Vec<u8>, u32, usize)> = std::thread::scope(|scope| {
        let work = pixels.chunks(part).enumerate().map(|(n, part)| scope.spawn(move || deflate(part, keep, n + 1 == count)));
        // Started all together, before waiting for any.
        let work: Vec<_> = work.collect();
        work.into_iter().map(|thread| thread.join().expect("compressing doesn't panic")).collect()
    });
    let mut out = vec![0x78, 0x01];
    let mut sum = 1;
    for (bytes, part_sum, length) in &parts {
        out.extend_from_slice(bytes);
        sum = join(sum, *part_sum, *length);
    }
    out.extend_from_slice(&sum.to_be_bytes());
    out
}

fn deflate(pixels: &[u8], keep: usize, last: bool) -> (Vec<u8>, u32, usize) {
    let mut raw = vec![0; pixels.len() / 4 * keep];
    for (to, from) in raw.chunks_exact_mut(keep).zip(pixels.chunks_exact(4)) {
        to.copy_from_slice(&from[..keep]);
    }
    let mut out = Vec::with_capacity(raw.len() / 16 + 1024);
    let mut packer = Compress::new(Compression::fast(), false);
    // A sync flush ends on a whole byte, so the parts can be joined.
    let flush = if last { FlushCompress::Finish } else { FlushCompress::Sync };
    loop {
        let used = packer.total_in() as usize;
        let status = packer.compress_vec(&raw[used..], &mut out, flush).expect("the state is valid");
        let done = if last { status == Status::StreamEnd } else { packer.total_in() as usize == raw.len() && out.len() < out.capacity() };
        if done {
            break;
        }
        out.reserve(out.capacity().max(4096));
    }
    (out, adler(&raw), raw.len())
}

fn adler(bytes: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    // The most bytes that can't overflow.
    for block in bytes.chunks(5552) {
        for byte in block {
            a += *byte as u32;
            b += a;
        }
        a %= MOD as u32;
        b %= MOD as u32;
    }
    b << 16 | a
}

/// The checksum of two pieces one after the other.
fn join(first: u32, second: u32, second_length: usize) -> u32 {
    let (a1, b1) = ((first & 0xffff) as u64, (first >> 16) as u64);
    let (a2, b2) = ((second & 0xffff) as u64, (second >> 16) as u64);
    let a = (a1 + a2 + MOD - 1) % MOD;
    let b = (b1 + b2 + (second_length as u64 % MOD) * (a1 + MOD - 1)) % MOD;
    (b << 16 | a) as u32
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn unpacks_to_the_same_pixels() {
        for (count, keep) in [(1, 3), (65_536, 4), (65_537, 3), (900_001, 3)] {
            let mut seed = 7u32;
            let pixels: Vec<u8> = (0..count * 4).map(|i| {
                seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                // Flat stretches and noise, both.
                if i / 5000 % 2 == 0 { 19 } else { (seed >> 24) as u8 }
            }).collect();
            let expected: Vec<u8> = pixels.chunks(4).flat_map(|p| p[..keep].to_vec()).collect();
            let mut found = vec![];
            // This also verifies the checksum.
            flate2::read::ZlibDecoder::new(&zlib(&pixels, keep)[..]).read_to_end(&mut found).unwrap();
            assert!(found == expected, "{count} pixels");
        }
    }
}
