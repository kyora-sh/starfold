use super::*;

/// With sliced threads x264 deblocks after the call, by the picture's map. What becomes of the
/// caller's map then must not reach the stream. The first two pictures are coded without a map,
/// so that every block has edge strengths before x264 reads one's.
#[test]
fn x264_codes_the_same_whatever_becomes_of_the_map() {
    const W: usize = 2560;
    const H: usize = 1440;
    let mut cfg = config(Backend::X264, W as u32, H as u32, 0);
    cfg.preset = "superfast".into();
    cfg.threads = 2;
    let run = |then: Option<u8>| {
        let mut enc = open(&cfg).unwrap();
        let mut p = Picture::new(W, H);
        let mut stream = Vec::new();
        for f in 0..12 {
            let mut map = vec![1u8; W * H / 256];
            if f > 1 {
                for i in (f * 7 % 13..map.len()).step_by(13) {
                    map[i] = 0;
                    let (x, y) = (i % (W / 16) * 16, i / (W / 16) * 16);
                    p.texture(f as u32, x, y, x + 16, y + 16, f);
                }
            }
            let opts = EncodeOptions {
                pts_ms: f as i64 * 16,
                force_keyframe: false,
                static_mbs: (f > 1).then_some(map.as_mut_slice()),
                refine: None,
            };
            for au in enc.encode(&p.view(), opts).unwrap() {
                stream.extend_from_slice(&au.data);
            }
            if let Some(value) = then {
                map.fill(value);
            }
        }
        stream
    };
    let left = run(None);
    for value in [0, 1] {
        assert!(
            run(Some(value)) == left,
            "a map set to {value} after the call"
        );
    }
}
