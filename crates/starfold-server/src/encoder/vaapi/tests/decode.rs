use super::*;
use crate::encoder::vaapi::decode::Decoder;

const SIZES: [(u32, u32); 4] = [(1920, 1080), (640, 352), (1366, 768), (2560, 1440)];
const KEYS: [bool; 9] = [true, false, false, false, true, false, true, true, false];

fn payload(_: bool) -> Vec<u8> {
    vec![0xa5; 24]
}

fn profile(codec: Codec) -> i32 {
    match codec {
        Codec::H264 => ffi::PROFILE_H264_HIGH,
        _ => ffi::PROFILE_HEVC_MAIN,
    }
}

fn stream(codec: Codec, size: (u32, u32)) -> (Vec<Vec<u8>>, Arc<Mutex<Log>>) {
    stream_with(codec, size, &[])
}

/// A session's stream, its slice headers written by starfold too, and what its driver got. The
/// device has the features in `extra`; the quality changes in the third picture.
fn stream_with(
    codec: Codec,
    (w, h): (u32, u32),
    extra: &[Option<u32>],
) -> (Vec<Vec<u8>>, Arc<Mutex<Log>>) {
    let (mut fake, log) = Fake::new(profile(codec), payload);
    fake.vendor = MESA;
    fake.rc = ffi::RC_CQP;
    fake.extra = extra.to_vec();
    let c = cfg(codec, w, h);
    let mut enc = session(Box::new(fake), &c).unwrap();
    let mut units = Vec::new();
    for (n, &key) in KEYS.iter().enumerate() {
        if n == 2 {
            let r = &c.rate;
            enc.set_rate(RateConfig::new(r.quality + 7.0, r.max_kbps, r.fps))
                .unwrap();
        }
        units.push(encode(enc.as_mut(), w, h, key).unwrap().remove(0).data);
    }
    (units, log)
}

fn decoder(codec: Codec) -> (Decoder, Arc<Mutex<Log>>) {
    let (mut fake, log) = Fake::new(profile(codec), payload);
    fake.profiles[0].1.push(ffi::ENTRYPOINT_VLD);
    (Decoder::open(Box::new(fake), codec).unwrap(), log)
}

fn one<T: Copy>(frame: &[(i32, Vec<u8>)], kind: i32) -> T {
    let found = find(frame, kind);
    assert_eq!(found.len(), 1, "buffers of kind {kind}");
    ffi::read(&found[0])
}

/// The length of the slice header starfold packed after its start code, in bits, with the
/// stop bit and zeros that fill its last byte.
fn header_bits(frame: &[(i32, Vec<u8>)]) -> u32 {
    find(frame, ffi::BUF_PACKED_PARAM)
        .iter()
        .map(|b| ffi::read::<ffi::VAEncPackedHeaderParameterBuffer>(b))
        .find(|p| p.kind == ffi::PACKED_TYPE_SLICE)
        .unwrap()
        .bit_length
        - 32
}

/// Where the slice header starfold packed ends, in bits after its start code.
fn header_end(frame: &[(i32, Vec<u8>)]) -> u32 {
    let data = find(frame, ffi::BUF_PACKED_DATA).pop().unwrap();
    let last = data.iter().rposition(|&b| b != 0).unwrap();
    last as u32 * 8 + 7 - data[last].trailing_zeros() - 32
}

type Frames = Vec<Vec<(i32, Vec<u8>)>>;

/// Fails unless the bits of `dec` are the ones of `enc`: each `(at in dec, at in enc, how many)`.
fn same_bits(dec: u32, enc: u32, bits: &[(u32, u32, u32)], what: &str) {
    for &(d, e, n) in bits {
        let of = |v: u32, at: u32| v >> at & ((1 << n) - 1);
        assert_eq!(of(dec, d), of(enc, e), "{what}: bit {d}");
    }
}

/// Decodes a session's stream: what its driver was asked to code, what the decoder's was
/// asked to decode, and into which surfaces.
fn round_trip(
    codec: Codec,
    size: (u32, u32),
    extra: &[Option<u32>],
) -> (Frames, Frames, Vec<VaId>) {
    let (units, coded) = stream_with(codec, size, extra);
    let (mut dec, decoded) = decoder(codec);
    for u in &units {
        let shown = dec.decode(u).unwrap();
        assert_eq!((shown.width as u32, shown.height as u32), size);
    }
    let coded = std::mem::take(&mut coded.lock().unwrap().frames);
    let mut decoded = decoded.lock().unwrap();
    assert_eq!(coded.len(), KEYS.len());
    let into = decoded.encoded.clone();
    (coded, std::mem::take(&mut decoded.frames), into)
}

#[test]
fn an_h264_picture_is_decoded_as_it_was_coded() {
    for size in SIZES {
        let (coded, decoded, into) = round_trip(Codec::H264, size, &[]);
        let q: ffi::VAEncSequenceParameterBufferH264 = one(&coded[0], ffi::BUF_SEQUENCE);
        for (n, (c, d)) in coded.iter().zip(&decoded).enumerate() {
            let e: ffi::VAEncPictureParameterBufferH264 = one(c, ffi::BUF_PICTURE);
            let es: ffi::VAEncSliceParameterBufferH264 = one(c, ffi::BUF_SLICE);
            let p: ffi::VAPictureParameterBufferH264 = one(d, ffi::BUF_DEC_PICTURE);
            let s: ffi::VASliceParameterBufferH264 = one(d, ffi::BUF_DEC_SLICE);
            let at = format!("{size:?}, picture {n}");
            assert_eq!(p.curr_pic.picture_id, into[n], "{at}");
            assert_eq!(p.frame_num, e.frame_num, "{at}");
            let poc = |p: &ffi::VAPictureH264| (p.top_field_order_cnt, p.bottom_field_order_cnt);
            assert_eq!(poc(&p.curr_pic), poc(&e.curr_pic), "{at}");
            assert_eq!(
                p.picture_width_in_mbs_minus1 as u32 + 1,
                size.0.div_ceil(16)
            );
            assert_eq!(
                p.picture_height_in_mbs_minus1 as u32 + 1,
                size.1.div_ceil(16)
            );
            assert_eq!(p.pic_init_qp_minus26 + 26, e.pic_init_qp as i8, "{at}");
            assert_eq!(p.chroma_qp_index_offset, e.chroma_qp_index_offset);
            assert_eq!(
                p.second_chroma_qp_index_offset,
                e.second_chroma_qp_index_offset
            );
            let order = [
                (0, 0, 2),
                (4, 2, 1),
                (6, 5, 1),
                (8, 6, 4),
                (12, 10, 2),
                (14, 12, 4),
            ];
            same_bits(p.seq_fields, q.seq_fields, &order, &at);
            assert_eq!(p.seq_fields & 0b10_1100, 0, "{at}");
            let tools = [(0, 3, 1), (4, 8, 1), (6, 7, 1), (8, 9, 1)];
            same_bits(p.pic_fields, e.pic_fields, &tools, &at);
            assert_eq!(p.pic_fields >> 10, 1, "{at}: a reference");
            assert_eq!(s.slice_type % 5, es.slice_type % 5, "{at}");
            assert_eq!(s.slice_qp_delta, es.slice_qp_delta, "{at}");
            assert_eq!(
                s.disable_deblocking_filter_idc,
                es.disable_deblocking_filter_idc
            );
            assert_eq!(s.slice_qp_delta != 0, n == 2 || n == 3, "{at}");
            assert_eq!(s.slice_data_bit_offset as u32, header_end(c), "{at}");
            assert_eq!(
                s.slice_data_size as usize,
                find(d, ffi::BUF_DEC_DATA)[0].len()
            );
            if KEYS[n] {
                assert_eq!(p.reference_frames[0].picture_id, ffi::INVALID_ID, "{at}");
                assert_eq!(s.ref_pic_list0[0].picture_id, ffi::INVALID_ID, "{at}");
                continue;
            }
            assert_eq!(s.cabac_init_idc, es.cabac_init_idc, "{at}");
            for (r, want) in [
                (p.reference_frames[0], e.reference_frames[0]),
                (s.ref_pic_list0[0], es.ref_pic_list0[0]),
            ] {
                assert_eq!(r.picture_id, into[n - 1], "{at}");
                assert_eq!(r.flags, ffi::PICTURE_H264_SHORT_TERM_REFERENCE, "{at}");
                assert_eq!(r.frame_idx, want.frame_idx, "{at}");
                assert_eq!(poc(&r), poc(&want), "{at}");
            }
        }
    }
}

/// Devices with every HEVC tool, with none and with each one alone, and with block sizes that
/// tell the fields apart.
fn devices() -> Vec<Vec<Option<u32>>> {
    let blocks = 3 | 1 << 4 | 3 << 6 | 1 << 10 | 2 << 14;
    let tools = [4, 6, 10, 12, 16, 20, 22].map(|at| 2 << at);
    let all = tools.iter().sum::<u32>();
    let each = [all, 0].into_iter().chain(tools);
    each.map(|t| vec![Some(t), Some(blocks)]).collect()
}

#[test]
fn an_hevc_picture_is_decoded_as_it_was_coded() {
    let sizes = SIZES.map(|s| (s, Vec::new())).into_iter();
    for (size, extra) in sizes.chain(devices().into_iter().map(|d| (SIZES[2], d))) {
        let (coded, decoded, into) = round_trip(Codec::Hevc, size, &extra);
        let q: ffi::VAEncSequenceParameterBufferHEVC = one(&coded[0], ffi::BUF_SEQUENCE);
        for (n, (c, d)) in coded.iter().zip(&decoded).enumerate() {
            let e: ffi::VAEncPictureParameterBufferHEVC = one(c, ffi::BUF_PICTURE);
            let es: ffi::VAEncSliceParameterBufferHEVC = one(c, ffi::BUF_SLICE);
            let p: ffi::VAPictureParameterBufferHEVC = one(d, ffi::BUF_DEC_PICTURE);
            let s: ffi::VASliceParameterBufferHEVC = one(d, ffi::BUF_DEC_SLICE);
            let at = format!("{size:?}, {extra:x?}, picture {n}");
            assert_eq!(p.curr_pic.picture_id, into[n], "{at}");
            let poc = e.decoded_curr_pic.pic_order_cnt;
            assert_eq!(p.curr_pic.pic_order_cnt, poc, "{at}");
            assert_eq!(p.pic_width_in_luma_samples, q.pic_width_in_luma_samples);
            assert_eq!(p.pic_height_in_luma_samples, q.pic_height_in_luma_samples);
            assert_eq!(
                [
                    p.log2_min_luma_coding_block_size_minus3,
                    p.log2_diff_max_min_luma_coding_block_size,
                    p.log2_min_transform_block_size_minus2,
                    p.log2_diff_max_min_transform_block_size,
                    p.max_transform_hierarchy_depth_inter,
                    p.max_transform_hierarchy_depth_intra,
                ],
                [
                    q.log2_min_luma_coding_block_size_minus3,
                    q.log2_diff_max_min_luma_coding_block_size,
                    q.log2_min_transform_block_size_minus2,
                    q.log2_diff_max_min_transform_block_size,
                    q.max_transform_hierarchy_depth_inter,
                    q.max_transform_hierarchy_depth_intra,
                ]
            );
            assert_eq!(p.init_qp_minus26 + 26, e.pic_init_qp as i8, "{at}");
            let tools = [(0, 0, 2), (4, 9, 1), (6, 11, 1), (7, 10, 1)];
            same_bits(p.pic_fields, q.seq_fields, &tools, &at);
            let tools = [(5, 8, 1), (8, 6, 1), (9, 7, 1), (10, 9, 1)];
            same_bits(p.pic_fields, e.pic_fields, &tools, &at);
            let parsing = p.slice_parsing_fields;
            same_bits(parsing, q.seq_fields, &[(2, 15, 1), (7, 12, 1)], &at);
            let key = KEYS[n] as u32 * 7;
            assert_eq!(parsing >> 11, key, "{at}: random access, IDR and intra");
            assert_eq!(p.diff_cu_qp_delta_depth, e.diff_cu_qp_delta_depth);
            assert_eq!(
                p.log2_parallel_merge_level_minus2,
                e.log2_parallel_merge_level_minus2
            );
            assert_eq!(s.long_slice_flags >> 2 & 3, es.slice_type as u32, "{at}");
            assert_eq!(s.long_slice_flags & 1, 1, "{at}: the last slice");
            let tools = [(6, 5, 1), (7, 6, 1), (10, 4, 1)];
            same_bits(s.long_slice_flags, es.slice_fields, &tools, &at);
            assert_eq!(s.collocated_ref_idx, e.collocated_ref_pic_index, "{at}");
            assert_eq!(s.slice_qp_delta, es.slice_qp_delta, "{at}");
            assert_eq!(s.slice_data_byte_offset, header_bits(c).div_ceil(8), "{at}");
            assert_eq!(
                s.slice_data_size as usize,
                find(d, ffi::BUF_DEC_DATA)[0].len()
            );
            if KEYS[n] {
                assert_eq!(p.reference_frames[0].picture_id, ffi::INVALID_ID, "{at}");
                assert_eq!(s.ref_pic_list, [[0xff; 15]; 2], "{at}");
                continue;
            }
            assert_eq!(
                5 - s.five_minus_max_num_merge_cand,
                es.max_num_merge_cand,
                "{at}"
            );
            let r = p.reference_frames[0];
            assert_eq!(r.picture_id, into[n - 1], "{at}");
            assert_eq!(r.flags, ffi::PICTURE_HEVC_RPS_ST_CURR_BEFORE, "{at}");
            assert_eq!(r.pic_order_cnt, e.reference_frames[0].pic_order_cnt, "{at}");
            assert_eq!(s.ref_pic_list[0][..2], [0, 0xff], "{at}");
        }
    }
}

/// Whatever a driver writes into its headers, reading them ends in an answer.
#[test]
fn damaged_headers_are_an_error_or_a_picture() {
    for codec in [Codec::H264, Codec::Hevc] {
        let (units, _) = stream(codec, (640, 352));
        let (key, next) = (&units[0], &units[1]);
        for cut in 0..key.len() {
            let _ = decoder(codec).0.decode(&key[..cut]);
        }
        for bit in 0..key.len() * 8 {
            let mut bad = key.clone();
            bad[bit / 8] ^= 0x80 >> (bit % 8);
            let mut d = decoder(codec).0;
            let _ = d.decode(&bad);
            let _ = d.decode(next);
        }
        for bit in 0..next.len() * 8 {
            let mut bad = next.clone();
            bad[bit / 8] ^= 0x80 >> (bit % 8);
            let mut d = decoder(codec).0;
            d.decode(key).unwrap();
            let _ = d.decode(&bad);
        }
    }
}

#[test]
fn a_picture_without_what_it_needs_is_an_error() {
    for codec in [Codec::H264, Codec::Hevc] {
        let (units, _) = stream(codec, (640, 352));
        let why = |d: &mut Decoder, u: &[u8]| d.decode(u).err().unwrap().0;
        let mut d = decoder(codec).0;
        assert!(why(&mut d, &units[1]).contains("no SPS"));
        let sets: Vec<u8> = {
            let slice = h264_nal::nal_units(&units[0]).last().unwrap().len();
            units[0][..units[0].len() - slice].to_vec()
        };
        assert!(why(&mut d, &sets).contains("no slice"));
        let e = why(&mut d, &units[1]);
        assert!(e.contains("a picture that isn't there"), "{codec:?}: {e}");
        let (fake, _) = Fake::new(profile(codec), payload);
        let e = Decoder::open(Box::new(fake), codec).err().unwrap().0;
        assert!(e.contains("doesn't decode"), "{e}");
    }
}

/// A viewer predicts from the last picture that may be predicted from, whatever the driver's
/// own decoder is told.
#[test]
fn an_h264_picture_has_to_follow_the_one_before() {
    let (units, _) = stream(Codec::H264, (640, 352));
    let decode = |units: &[&[u8]]| {
        let mut d = decoder(Codec::H264).0;
        let mut each = units.iter().map(|u| d.decode(u).map(|_| ()));
        each.find(|r| r.is_err()).unwrap_or(Ok(()))
    };
    let slice = |u: &[u8]| u.len() - h264_nal::nal_units(u).last().unwrap().len();
    let mut lone = units[1].clone();
    lone[slice(&units[1])] &= !0x60;
    decode(&[&units[0], &units[1], &units[2]]).unwrap();
    for (what, units) in [
        ("it may not be predicted from", [&units[0], &lone]),
        ("it doesn't follow", [&units[0], &units[2]]),
    ] {
        let e = decode(&[units[0], units[1]]).unwrap_err().0;
        assert!(e.contains(what), "{e}");
    }
}

/// The bits in `s`, with a stop bit after them if they are a parameter set.
fn packed(head: u8, s: &str, set: bool) -> Vec<u8> {
    let mut bits: String = s.split_whitespace().collect();
    bits.push('1');
    while !bits.len().is_multiple_of(8) {
        bits.push(if set { '0' } else { '1' });
    }
    let bytes = bits.as_bytes().chunks(8);
    let byte = |b: &[u8]| u8::from_str_radix(std::str::from_utf8(b).unwrap(), 2).unwrap();
    [0, 0, 0, 1, head]
        .into_iter()
        .chain(bytes.map(byte))
        .collect()
}

/// A driver that writes its own headers and counts the order of its pictures in them.
#[test]
fn an_h264_picture_has_to_be_shown_after_the_one_before() {
    let sps = packed(0, "1 1 1 1 010 0 00101 00101 1 1 0 0", true);
    let pps = packed(0x68, "1 1 0 0 1 1 1 0 00 1 1 1 0 0 0", true);
    let sets = [&[0, 0, 0, 1, 0x67, 66, 0, 30], &sps[5..], &pps[..]].concat();
    let unit = |n: u32, order: u32| match n {
        0 => [
            sets.clone(),
            packed(0x65, "1 0001000 1 0000 1 0000 0 0 1", false),
        ]
        .concat(),
        n => packed(
            0x61,
            &format!("1 00110 1 {n:04b} {order:04b} 0 0 0 1"),
            false,
        ),
    };
    let decode = |orders: &[u32]| {
        let mut d = decoder(Codec::H264).0;
        let mut each = (0..).zip(orders).map(|(n, &o)| d.decode(&unit(n, o)));
        each.find_map(|r| r.err()).map_or(Ok(()), |e| Err(e.0))
    };
    decode(&[0, 2, 4, 6, 8, 10, 12, 14, 0, 2]).unwrap();
    for wrong in [[0, 0, 0], [0, 2, 2], [0, 4, 2]] {
        let e = decode(&wrong).unwrap_err();
        assert!(e.contains("isn't shown after"), "{wrong:?}: {e}");
    }
}
