use super::super::x264::ffi;
use super::*;
use std::ptr;

const W: usize = 320;
const H: usize = 192;

#[derive(Clone, Copy, Debug)]
enum Edit {
    Block(usize),
    /// Everything moves left by a pixel but for some blocks with moving neighbours.
    Shift,
    /// Flat blocks in a checkerboard: coefficients too large for CAVLC at a low QP.
    Board,
    /// Rows of still blocks in equal pairs, below rows that have moved left by this many blocks.
    /// That motion points x264 from the first of a pair at the second. With `true` their chroma is
    /// as far apart as it can be, too far for CAVLC at a low QP; else noisy in the left half.
    Pairs(usize, bool),
}

/// A step's CRF, the QP of a paint-over pass, and what changes before it.
type Step = (f32, Option<i32>, Option<Edit>);

struct Coded {
    stream: Vec<u8>,
    sizes: Vec<usize>,
    /// Of the last picture against its input.
    psnr: f64,
    /// The same as squared errors per block, with chroma.
    errors: Vec<u64>,
    last: Vec<u8>,
    /// Whether the opened encoder keeps the true QP.
    keeps: bool,
    /// Per picture, the blocks not copied; only with `b_mb_info_update`.
    coded: Vec<Vec<usize>>,
}

/// A picture that stays still but for the edits, coded at each step.
fn code(true_qp: bool, threads: i32, steps: &[Step]) -> Coded {
    code_with(c"ultrafast", |_| {}, true_qp, threads, steps)
}

/// The maps outlive the encoder: with sliced threads x264 deblocks after a call has returned, and
/// reads the picture's map while it does.
fn code_with(
    preset: &std::ffi::CStr,
    set: impl Fn(&mut ffi::x264_param_t),
    true_qp: bool,
    threads: i32,
    steps: &[Step],
) -> Coded {
    let mut seed = 7u32;
    let mut noise = move || {
        seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        60 + (seed >> 26) as u8
    };
    let mut y: Vec<u8> = (0..W * H).map(|_| noise()).collect();
    let mut uv = vec![128u8; W * H / 2];
    let (mut stream, mut sizes, mut last) = (Vec::new(), Vec::new(), Vec::new());
    let mut errors = Vec::new();
    let mut maps: Vec<_> = (0..steps.len())
        .map(|n| vec![(n > 0) as u8 * ffi::X264_MBINFO_CONSTANT as u8; W * H / 256])
        .collect();
    let keeps;
    unsafe {
        let mut param: ffi::x264_param_t = std::mem::zeroed();
        let preset =
            ffi::x264_param_default_preset(&mut param, preset.as_ptr(), c"zerolatency".as_ptr());
        assert_eq!(preset, 0);
        param.i_width = W as i32;
        param.i_height = H as i32;
        param.i_csp = ffi::X264_CSP_I420 as i32;
        param.i_threads = threads;
        param.b_sliced_threads = (threads > 1) as i32;
        param.i_keyint_max = ffi::X264_KEYINT_MAX_INFINITE as i32;
        param.i_scenecut_threshold = 0;
        param.b_vfr_input = 0;
        param.analyse.b_mb_info = 1;
        param.analyse.b_mb_info_true_qp = true_qp as i32;
        param.rc.i_rc_method = ffi::X264_RC_CRF as i32;
        param.rc.f_rf_constant = steps.first().map_or(24.0, |s| s.0);
        param.i_log_level = ffi::X264_LOG_ERROR as i32;
        set(&mut param);
        let enc = ffi::x264_encoder_open(&mut param);
        assert!(!enc.is_null());
        let mut applied: ffi::x264_param_t = std::mem::zeroed();
        ffi::x264_encoder_parameters(enc, &mut applied);
        keeps = applied.analyse.b_mb_info_true_qp != 0;
        for (n, &(crf, qp, edit)) in steps.iter().enumerate() {
            param.rc.f_rf_constant = crf;
            assert_eq!(ffi::x264_encoder_reconfig(enc, &mut param), 0);
            let map = &mut maps[n];
            match edit {
                Some(Edit::Block(b)) => {
                    map[b] = 0;
                    for row in y.chunks_mut(W).skip(b / (W / 16) * 16).take(16) {
                        let x = b % (W / 16) * 16;
                        row[x..x + 16].fill_with(&mut noise);
                    }
                }
                Some(Edit::Shift) => {
                    let old = y.clone();
                    for (i, p) in y.iter_mut().enumerate() {
                        let (bx, by) = (i % W / 16, i / W / 16);
                        if bx == 0 || bx % 2 == 1 || by % 2 == 0 {
                            map[by * (W / 16) + bx] = 0;
                            *p = old[(i + 1).min(W * H - 1)];
                        }
                    }
                }
                Some(Edit::Board) => {
                    for (i, p) in y.iter_mut().enumerate() {
                        let (x, row) = (i % W, i / W);
                        *p = match (x / 16 + row / 16) % 2 {
                            0 => 16,
                            _ => 235 - 4 * (x % 4 == 0 && row % 4 == 0) as u8,
                        };
                    }
                }
                Some(Edit::Pairs(moved, colours)) => {
                    for i in 0..W * H {
                        let (x, bx, by) = (i % W, i % W / 16, i / W / 16);
                        if by % 2 == 0 {
                            map[by * (W / 16) + bx] = 0;
                            y[i] = 48 + 2 * ((x + 16 * moved) % 160).abs_diff(80) as u8;
                        } else if moved == 0 {
                            y[i] = if bx % 2 == 0 { noise() } else { y[i - 16] };
                        }
                    }
                    for (i, p) in uv.iter_mut().enumerate().filter(|_| moved == 0) {
                        let (bx, by) = (i % (W / 2) / 8, i % (W * H / 4) / (W / 2) / 8);
                        *p = match colours {
                            true => 255 * (bx % 2 * (by % 2)) as u8,
                            false => 128 + noise() % 4 * (bx < W / 32) as u8,
                        };
                    }
                }
                None => {}
            }
            let mut pic: ffi::x264_picture_t = std::mem::zeroed();
            ffi::x264_picture_init(&mut pic);
            pic.i_pts = n as i64;
            pic.i_qpplus1 = qp.map_or(0, |q| q + 1);
            pic.img.i_csp = ffi::X264_CSP_I420 as i32;
            pic.img.i_plane = 3;
            pic.img.plane[0] = y.as_mut_ptr();
            pic.img.plane[1] = uv.as_mut_ptr();
            pic.img.plane[2] = uv.as_mut_ptr().add(W * H / 4);
            pic.img.i_stride[0] = W as i32;
            pic.img.i_stride[1] = W as i32 / 2;
            pic.img.i_stride[2] = W as i32 / 2;
            pic.prop.mb_info = map.as_mut_ptr();
            let mut nals = ptr::null_mut();
            let mut count = 0;
            let mut out: ffi::x264_picture_t = std::mem::zeroed();
            let size = ffi::x264_encoder_encode(enc, &mut nals, &mut count, &mut pic, &mut out);
            assert!(size > 0);
            let data = std::slice::from_raw_parts((*nals).p_payload, size as usize);
            stream.extend_from_slice(data);
            sizes.push(data.len());
            let stride = out.img.i_stride[0] as usize;
            let row = |r| std::slice::from_raw_parts(out.img.plane[0].add(r * stride), W);
            last = (0..H).map(row).collect::<Vec<_>>().concat();
            errors = vec![0; W * H / 256];
            for (i, (&a, &b)) in y.iter().zip(&last).enumerate() {
                errors[i / W / 16 * (W / 16) + i % W / 16] += (a.abs_diff(b) as u64).pow(2);
            }
            for (i, &a) in uv.iter().enumerate() {
                let (plane, x, row) = (i / (W * H / 4), i % (W / 2), i % (W * H / 4) / (W / 2));
                // x264's own pictures have both in one plane, in turn.
                let b = *out.img.plane[1].add(row * out.img.i_stride[1] as usize + 2 * x + plane);
                errors[row / 8 * (W / 16) + x / 8] += (a.abs_diff(b) as u64).pow(2);
            }
        }
        ffi::x264_encoder_close(enc);
    }
    let error: f64 = y
        .iter()
        .zip(&last)
        .map(|(&a, &b)| (a as f64 - b as f64).powi(2))
        .sum();
    Coded {
        stream,
        sizes,
        psnr: 10.0 * (255.0 * 255.0 * (W * H) as f64 / error).log10(),
        errors,
        last,
        keeps,
        coded: maps
            .iter()
            .map(|map| (0..map.len()).filter(|&b| map[b] == 0).collect())
            .collect(),
    }
}

#[test]
fn a_paint_over_codes_still_blocks_again_once() {
    let steps = [
        (24.0, None, None),
        (24.0, Some(12), None),
        (24.0, Some(12), None),
    ];
    let sizes = code(true, 1, &steps).sizes;
    assert!(sizes[1] > 1000 && sizes[2] < 100, "{sizes:?}");
}

#[test]
fn a_paint_over_codes_still_blocks_again_at_their_own_qp() {
    let steps = [
        (24.0, Some(12), None),
        (30.0, None, None),
        (24.0, Some(12), None),
        (24.0, Some(12), None),
    ];
    let sizes = code(true, 1, &steps).sizes;
    assert!(sizes[1] < 20 && sizes[2] > 50 && sizes[3] < 20, "{sizes:?}");
}

/// Another look at a block that needed no residual the last time gains nothing.
#[test]
fn a_paint_over_codes_only_blocks_with_a_residual_again() {
    let mut steps = vec![(24.0, Some(12), None)];
    for _ in 0..3 {
        steps.extend([(30.0, None, None), (24.0, Some(12), None)]);
    }
    let update = |param: &mut ffi::x264_param_t| param.analyse.b_mb_info_update = 1;
    let kept = code_with(c"ultrafast", update, true, 1, &steps);
    let (coded, all) = (kept.coded.iter().map(Vec::len), W * H / 256);
    let coded: Vec<_> = coded.collect();
    assert_eq!((coded[1], coded[2], coded[3]), (0, all, 0));
    assert!((1..all / 4).contains(&coded[4]), "{coded:?}");
    assert!(coded[6] <= coded[4], "{coded:?}");
}

/// Some blocks have two equally good versions at a QP, which would take turns in every pass. The
/// passes at QP 20 have nothing to do after one at QP 12.
#[test]
fn passes_over_a_still_picture_come_to_rest() {
    let mut steps = vec![(24.0, Some(12), None)];
    for _ in 0..8 {
        steps.extend([
            (30.0, None, None),
            (24.0, Some(20), None),
            (24.0, Some(12), None),
        ]);
    }
    let update = |param: &mut ffi::x264_param_t| param.analyse.b_mb_info_update = 1;
    let coded = code_with(c"ultrafast", update, true, 1, &steps).coded;
    let coded: Vec<_> = coded.iter().map(Vec::len).collect();
    assert!(
        coded.iter().skip(2).step_by(3).all(|&n| n == 0),
        "{coded:?}"
    );
    assert_eq!(coded.last(), Some(&0), "{coded:?}");
    let settled: Vec<f64> = (4..=steps.len())
        .step_by(3)
        .map(|n| code(true, 1, &steps[..n]).psnr)
        .collect();
    assert!(settled.is_sorted(), "{settled:?}");
}

/// The block beside it can stand for a still block without a residual and still be further from the
/// source than the copy, in luma or in chroma.
#[test]
fn a_pass_leaves_no_still_block_further_from_the_source() {
    let pairs = |moved| Some(Edit::Pairs(moved, false));
    let steps = [
        (24.0, Some(12), pairs(0)),
        (30.0, None, None),
        (24.0, Some(12), pairs(1)),
    ];
    let errors = |n| code(true, 1, &steps[..n]).errors;
    let (before, after) = (errors(2), errors(3));
    let still = (0..before.len()).filter(|b| b / (W / 16) % 2 == 1);
    let worse: Vec<_> = still.filter(|&b| after[b] > before[b]).collect();
    assert!(worse.is_empty(), "blocks {worse:?}");
}

/// CAVLC raises the QP of a block pointed at the other colour. The copy kept in its place is as fine
/// as before, so the next pass has nothing to do there.
#[test]
fn a_copy_kept_after_cavlc_raised_the_qp_is_not_coded_again() {
    let pairs = |moved| Some(Edit::Pairs(moved, true));
    let steps = [
        (24.0, Some(3), pairs(0)),
        (30.0, None, None),
        (24.0, Some(3), pairs(1)),
        (30.0, None, None),
        (24.0, Some(3), None),
    ];
    let update = |param: &mut ffi::x264_param_t| param.analyse.b_mb_info_update = 1;
    let run = |n| code_with(c"ultrafast", update, true, 1, &steps[..n]);
    let (before, after, next) = (run(2), run(3), run(5));
    let kept = |b: &usize| {
        let (x, row) = (b % (W / 16) * 16, b / (W / 16) * 16);
        (row..row + 16).all(|r| before.last[r * W + x..][..16] == after.last[r * W + x..][..16])
    };
    let still = (0..W * H / 256).filter(|b| (b % (W / 16) % 2, b / (W / 16) % 2) == (0, 1));
    let kept: Vec<_> = still.filter(kept).collect();
    let again: Vec<_> = kept.iter().filter(|b| next.coded[4].contains(b)).collect();
    assert!(kept.len() > 20 && again.is_empty(), "{again:?} of {kept:?}");
}

/// Between moving blocks a skip would take their motion, so it cannot stand for a copy.
#[test]
fn a_still_block_between_moving_ones_decodes_to_the_encoders_picture() {
    if without_ffmpeg("still blocks between moving ones") {
        return;
    }
    let mut steps = vec![(24.0, Some(12), None)];
    for n in 1..=8 {
        steps.extend([(30.0, None, None), (24.0, Some(12), Some(Edit::Shift))]);
        let coded = code(true, 1, &steps);
        let (_, frames, shown) = decode_as(&coded.stream, Codec::H264);
        assert_eq!(frames, steps.len());
        assert!(shown[..W * H] == coded.last, "after {n} passes");
    }
}

/// A still block among moving ones is coded with a residual, so its old QP no longer holds.
#[test]
fn a_still_block_coded_with_a_residual_takes_the_new_qp() {
    for (first, qp) in [
        (9, 11),
        (10, 12),
        (11, 13),
        (12, 14),
        (13, 15),
        (14, 16),
        (16, 18),
        (18, 20),
    ] {
        for crf in 10..=22 {
            let steps = [
                (24.0, Some(first), None),
                (24.0, Some(qp), Some(Edit::Shift)),
                (crf as f32, None, None),
            ];
            let (kept, plain) = (code(true, 1, &steps), code(false, 1, &steps));
            assert!(
                kept.stream == plain.stream,
                "QP {first}, then {qp}, CRF {crf}"
            );
        }
    }
}

/// Random swings of the CRF from `crf` up, with passes and edits, then a pass at QP 12.
fn swings(seed: &mut u32, crf: u32) -> Vec<Step> {
    let mut below = |n: u32| {
        *seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
        (*seed >> 8) % n
    };
    let mut steps: Vec<Step> = Vec::new();
    for _ in 0..12 {
        let crf = (crf + below(16)) as f32;
        let pass = (below(4) == 0).then(|| 14 + below(16) as i32);
        let edit = (below(2) == 0).then(|| Edit::Block(below((W * H / 256) as u32) as usize));
        steps.push((crf, pass, edit));
    }
    steps.push((24.0, Some(12), None));
    steps
}

#[test]
fn a_paint_over_settles_as_sharp_whatever_the_qps_were() {
    let (mut seed, mut different) = (99, 0);
    for run in 0..100 {
        // Above CRF 22 every picture is coarser than the pass.
        let steps = swings(&mut seed, 23);
        let threads = 1 + run % 2;
        let (kept, plain) = (code(true, threads, &steps), code(false, threads, &steps));
        assert!(
            kept.psnr > plain.psnr - 0.05,
            "run {run}: {:.2} dB, {:.2} without: {steps:?}",
            kept.psnr,
            plain.psnr
        );
        different += (kept.stream != plain.stream) as usize;
        if run < 4 && !without_ffmpeg("a_paint_over_settles_as_sharp_whatever_the_qps_were") {
            let (_, frames, last) = decode_as(&kept.stream, Codec::H264);
            assert_eq!(frames, steps.len());
            assert!(last == kept.last, "run {run} decodes differently");
        }
    }
    assert!(different > 10, "only {different} streams differ");
}

/// Blocks finer than the pass already are left alone. Without the true QP a swing codes some
/// twice, which can gain a little more, so the bound here is one coding at the pass's QP.
#[test]
fn a_still_picture_is_never_coarser_than_the_paint_over() {
    let once = code(true, 1, &[(30.0, None, None), (24.0, Some(12), None)]).psnr;
    let mut seed = 99;
    for run in 0..100 {
        let steps = swings(&mut seed, 16);
        let kept = code(true, 1 + run % 2, &steps).psnr;
        assert!(
            kept > once - 0.1,
            "run {run}: {kept:.2} dB, {once:.2} coded once: {steps:?}"
        );
    }
}

/// Only where a block's pixels stay as its own QP coded them; the rest codes as without it.
#[test]
fn settings_that_change_a_copy_or_its_qp_turn_the_true_qp_off() {
    type Set = fn(&mut ffi::x264_param_t);
    let aq: Set = |p| {
        p.rc.i_aq_mode = ffi::X264_AQ_VARIANCE as i32;
        p.rc.f_aq_strength = 1.0;
    };
    let qp_rd: Set = |p| {
        p.rc.i_aq_mode = ffi::X264_AQ_VARIANCE as i32;
        p.rc.f_aq_strength = 1.0;
        p.analyse.i_subpel_refine = 10;
        p.analyse.i_trellis = 2;
        p.b_cabac = 1;
    };
    let refresh: Set = |p| {
        p.b_intra_refresh = 1;
        p.i_keyint_max = 8;
    };
    let cases: [(&str, &std::ffi::CStr, Set, bool); 9] = [
        ("ultrafast", c"ultrafast", |_| {}, true),
        (
            "deblocking",
            c"ultrafast",
            |p| p.b_deblocking_filter = 1,
            false,
        ),
        ("AQ", c"ultrafast", aq, false),
        (
            "weighted prediction",
            c"ultrafast",
            |p| p.analyse.i_weighted_pred = ffi::X264_WEIGHTP_SIMPLE as i32,
            false,
        ),
        ("intra refresh", c"ultrafast", refresh, false),
        ("CABAC", c"ultrafast", |p| p.b_cabac = 1, true),
        ("QP-RD", c"ultrafast", qp_rd, false),
        ("superfast", c"superfast", |_| {}, false),
        ("medium", c"medium", |_| {}, false),
    ];
    for (name, preset, set, keeps) in cases {
        let (mut seed, mut different) = (7, 0);
        for run in 0..12 {
            let steps = swings(&mut seed, 16);
            let kept = code_with(preset, set, true, 1 + run % 2, &steps);
            let plain = code_with(preset, set, false, 1 + run % 2, &steps);
            assert_eq!((kept.keeps, plain.keeps), (keeps, false), "{name}");
            different += (kept.stream != plain.stream) as usize;
        }
        assert_eq!(different > 0, keeps, "{name}: {different} streams differ");
    }
    let frame_threads = |p: &mut ffi::x264_param_t| {
        p.i_threads = 2;
        p.b_sliced_threads = 0;
    };
    let opened = code_with(c"ultrafast", frame_threads, true, 1, &[]);
    assert!(!opened.keeps, "frame threads");
}

#[test]
fn a_block_coded_again_for_cavlc_takes_the_raised_qp() {
    let mut steps = vec![(24.0, Some(1), Some(Edit::Board)), (24.0, Some(14), None)];
    // The QP falls by at most 4 per picture.
    steps.extend([(1.0, None, None); 4]);
    let run = |true_qp| {
        let flat = |p: &mut ffi::x264_param_t| p.rc.f_qcompress = 1.0;
        code_with(c"ultrafast", flat, true_qp, 1, &steps)
    };
    let (kept, plain) = (run(true), run(false));
    let coded_once = code(true, 1, &steps[..1]).psnr;
    assert!(plain.psnr > coded_once + 1.0, "nothing left to sharpen");
    assert!(kept.stream == plain.stream);
}

/// Without the map x264 has no place for a block's QP: the raised one went to a null pointer.
#[test]
fn a_block_coded_again_for_cavlc_needs_no_map() {
    let steps = [(24.0, Some(1), Some(Edit::Board)), (24.0, Some(14), None)];
    let run = |true_qp| {
        let off = |p: &mut ffi::x264_param_t| p.analyse.b_mb_info = 0;
        code_with(c"ultrafast", off, true_qp, 1, &steps)
    };
    let (kept, plain) = (run(true), run(false));
    assert!(!kept.keeps && kept.stream == plain.stream);
}

/// A rate limit raises the QP within pictures and holds passes back, so they repeat. With two
/// threads each slice then also goes by how far the other has come: two runs of the same encoder
/// settle up to 0.7 dB apart, so only one thread has tight bounds.
#[test]
fn a_rate_limit_leaves_still_pictures_as_sharp() {
    let limit = |p: &mut ffi::x264_param_t| {
        p.rc.i_vbv_max_bitrate = 1500;
        p.rc.i_vbv_buffer_size = 150;
    };
    let (mut seed, mut different, mut sums) = (99, 0, [0.0; 2]);
    for run in 0..60 {
        let mut steps = swings(&mut seed, 23);
        steps.extend([(24.0, Some(12), None); 3]);
        let two = run % 2;
        let threads = 1 + two as i32;
        let kept = code_with(c"ultrafast", limit, true, threads, &steps);
        let plain = code_with(c"ultrafast", limit, false, threads, &steps);
        assert!(kept.keeps && !plain.keeps);
        let gain = kept.psnr - plain.psnr;
        assert!(
            gain > [-0.2, -1.0][two],
            "run {run}: {gain:.2} dB: {steps:?}"
        );
        sums[two] += gain;
        different += (threads == 1 && kept.stream != plain.stream) as usize;
    }
    let [one, two] = sums.map(|sum| sum / 30.0);
    assert!(
        one > -0.02 && two > -0.1,
        "{one:.3} dB on average, {two:.3} with two threads"
    );
    assert!(different > 10, "only {different} streams differ");
}
