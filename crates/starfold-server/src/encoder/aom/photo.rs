use crate::encoder::FrameView;

const BLOCK: usize = 16;
/// Every third block in each direction is looked at.
const STEP: usize = 3;
/// A block is photo-like with this many luma values and none on this many of its 256 pixels.
/// Text has a background, however smooth its edges are.
const VALUES: usize = 16;
const BACKGROUND: u16 = 48;
/// The band: from one such block in ten to one in two.
const SOME: usize = 10;
const MOST: usize = 2;

fn photo_block(rows: &[u8], stride: usize) -> bool {
    let mut counts = [0u16; 256];
    for row in rows.chunks(stride).take(BLOCK) {
        for &y in &row[..BLOCK] {
            counts[y as usize] += 1;
            if counts[y as usize] == BACKGROUND {
                return false;
            }
        }
    }
    counts.iter().filter(|&&n| n > 0).count() >= VALUES
}

/// The most pixels per kbit/s of target rate: 1080p from 1 Mbit/s, 1440p from 1.8.
const PIXELS_PER_KBPS: u64 = 2100;
/// The largest picture measured.
const MOST_PIXELS: u64 = 2560 * 1440;

/// Whether a picture of so many pixels at `kbps` (0 = uncapped) can be sharpened after such a
/// key: with less rate the sharpening can stop early and leave it soft until it changes.
pub(super) fn can_sharpen((kbps, pixels): (u32, u64)) -> bool {
    pixels <= MOST_PIXELS && (kbps == 0 || pixels <= kbps as u64 * PIXELS_PER_KBPS)
}

/// The quantizer for the key picture of a screen that is partly photo or video, None for any
/// other. The share is how many of the sampled blocks are photo-like. libaom's photo speed
/// leaves out detail at the stream's `lowest` quantizer, so the key takes about half of it to
/// be as sharp, but never less than at the default 24, where the key would grow and come later.
/// Text loses sharpness at that speed, and a noisy full screen gets a larger key, so outside
/// the band the key stays as it is.
pub(super) fn key_quantizer(p: &FrameView<'_>, lowest: u32) -> Option<u32> {
    let (cols, lines) = (p.width as usize / BLOCK, p.height as usize / BLOCK);
    let (mut seen, mut photo) = (0, 0);
    for line in (1..lines).step_by(STEP) {
        for col in (1..cols).step_by(STEP) {
            let at = line * BLOCK * p.stride_y + col * BLOCK;
            seen += 1;
            photo += usize::from(photo_block(&p.y[at..], p.stride_y));
        }
    }
    let band = photo > 0 && photo * SOME >= seen && photo * MOST < seen;
    band.then(|| lowest.max(24) * 13 / 24)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Noise over a slope, `photo` rows of it, under a page of two tones with smooth edges.
    fn picture(w: usize, h: usize, photo: usize, lowest: u32) -> Option<u32> {
        let mut s = 1u32;
        let y: Vec<u8> = (0..w * h)
            .map(|i| {
                let (x, r) = (i % w, i / w);
                s = s.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                match (r < photo, x % 8, r % 12 < 8) {
                    (true, ..) => (64 + x % 64) as u8 + (s >> 28) as u8,
                    (false, 0..=2, true) => (30 + 40 * (x % 3) + 3 * (r % 12)) as u8,
                    _ => 240,
                }
            })
            .collect();
        let uv = vec![128; w.div_ceil(2) * h.div_ceil(2)];
        let view = FrameView {
            width: w as u32,
            height: h as u32,
            y: &y,
            u: &uv,
            v: &uv,
            stride_y: w,
            stride_uv: w.div_ceil(2),
        };
        key_quantizer(&view, lowest)
    }

    #[test]
    fn only_a_share_of_photo_inside_the_band_has_a_quantizer() {
        for (w, h) in [(1920, 1080), (1366, 768)] {
            assert_eq!(picture(w, h, h, 24), None);
            assert_eq!(picture(w, h, h * 3 / 5, 24), None);
            assert_eq!(picture(w, h, h * 2 / 5, 24), Some(13));
            assert_eq!(picture(w, h, h / 5, 24), Some(13));
            assert_eq!(picture(w, h, h / 20, 24), None);
            assert_eq!(picture(w, h, 0, 24), None);
        }
    }

    #[test]
    fn the_quantizer_follows_the_configured_quality() {
        assert_eq!(picture(640, 384, 128, 48), Some(26));
        assert_eq!(picture(640, 384, 128, 8), Some(13));
        assert_eq!(picture(640, 384, 128, 0), Some(13));
    }

    #[test]
    fn a_picture_too_small_to_sample_is_not_photo_like() {
        assert_eq!(picture(16, 16, 16, 24), None);
        assert_eq!(picture(2, 2, 2, 24), None);
    }

    #[test]
    fn a_block_of_few_values_is_not_photo_like() {
        let block = |values: u8| {
            let y: Vec<u8> = (0..=255).map(|i: u8| i % values).collect();
            photo_block(&y, BLOCK)
        };
        assert!(!block(8));
        assert!(block(16));
    }

    #[test]
    fn a_large_picture_needs_the_rate_to_sharpen_it() {
        let (full_hd, qhd, uhd) = (1920 * 1080, 2560 * 1440, 3840 * 2160);
        for at in [(1000, full_hd), (2000, qhd), (0, qhd)] {
            assert!(can_sharpen(at), "{at:?}");
        }
        for at in [(900, full_hd), (1500, qhd), (30_000, uhd), (0, uhd)] {
            assert!(!can_sharpen(at), "{at:?}");
        }
    }
}
