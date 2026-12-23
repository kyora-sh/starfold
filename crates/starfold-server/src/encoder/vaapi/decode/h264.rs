//! H.264 headers for the decoder.

use super::super::bits::Reader;
use super::super::ffi::{self, VaId};
use super::super::session::Buffer;
use super::{cropped, narrow, need, signed, Size, Syntax};
use crate::encoder::h264::nal_type;

#[derive(Clone, Copy, Default)]
struct Sps {
    size: Size,
    mbs: (u32, u32),
    frame_num_bits: u32,
    poc_type: u32,
    poc_bits: u32,
    refs: u8,
    fields: u32,
}

#[derive(Clone, Copy, Default)]
struct Pps {
    cabac: bool,
    pic_order: bool,
    refs: u32,
    qp: i8,
    qs: i8,
    cb: i8,
    cr: i8,
    deblocking: bool,
    redundant: bool,
    fields: u32,
}

struct Slice {
    idr: bool,
    first_mb: u16,
    kind: u8,
    frame_num: u32,
    poc_lsb: u32,
    poc_bottom: i32,
    refs: u32,
    cabac_init: u8,
    qp: i8,
    deblocking: (u8, i8, i8),
    bits: u16,
}

#[derive(Default)]
pub struct H264 {
    sps: Option<Sps>,
    pps: Option<Pps>,
    /// Of the last picture: frame_num, and its order count in the stream.
    last: (u32, i32),
    wraps: u32,
}

fn sps(n: &[u8]) -> Result<Sps, String> {
    let mut r = Reader::new(n);
    r.u(8)?;
    let profile = r.u(8)?;
    r.u(8)?;
    let level = r.u(8)?;
    need(r.ue()? == 0, "an SPS other than 0")?;
    let mut chroma = 1;
    if matches!(profile, 100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128) {
        chroma = r.ue()?;
        need(chroma == 1, "not 4:2:0")?;
        need(r.ue()? == 0 && r.ue()? == 0, "not 8 bit")?;
        r.flag()?;
        need(!r.flag()?, "scaling lists")?;
    }
    let mut s = Sps {
        frame_num_bits: r.ue()? + 4,
        poc_type: r.ue()?,
        ..Default::default()
    };
    match s.poc_type {
        0 => s.poc_bits = r.ue()? + 4,
        2 => {}
        t => return Err(format!("picture order count type {t}")),
    }
    need(s.frame_num_bits <= 16 && s.poc_bits <= 16, "a bad SPS")?;
    s.refs = narrow(r.ue()?, "max_num_ref_frames")?;
    let gaps = r.flag()?;
    s.mbs = (r.ue()? + 1, r.ue()? + 1);
    need(s.mbs.0 <= 1024 && s.mbs.1 <= 1024, "a bad size")?;
    need(r.flag()?, "interlaced")?;
    let direct = r.flag()?;
    let coded = (s.mbs.0 * 16, s.mbs.1 * 16);
    let mut crop = [0; 4];
    if r.flag()? {
        for c in &mut crop {
            *c = r.ue()?.min(1 << 16);
        }
    }
    need(crop[0] == 0 && crop[2] == 0, "cropped at the left or top")?;
    s.size = Size {
        coded,
        shown: cropped(coded, 2 * crop[1], 2 * crop[3])?,
    };
    s.fields = chroma
        | (gaps as u32) << 3
        | 1 << 4
        | (direct as u32) << 6
        | ((level >= 31) as u32) << 7
        | (s.frame_num_bits - 4) << 8
        | s.poc_type << 12
        | s.poc_bits.saturating_sub(4) << 14;
    Ok(s)
}

fn pps(n: &[u8]) -> Result<Pps, String> {
    let mut r = Reader::new(n);
    r.u(8)?;
    need(r.ue()? == 0 && r.ue()? == 0, "a PPS or SPS other than 0")?;
    let cabac = r.flag()?;
    let pic_order = r.flag()?;
    need(r.ue()? == 0, "slice groups")?;
    let refs = r.ue()? + 1;
    r.ue()?;
    need(!r.flag()?, "weighted prediction")?;
    let bipred = r.u(2)?;
    let qp = signed(r.se()?, "pic_init_qp")?;
    let qs = signed(r.se()?, "pic_init_qs")?;
    let cb = signed(r.se()?, "chroma_qp_index_offset")?;
    let deblocking = r.flag()?;
    let constrained = r.flag()?;
    let redundant = r.flag()?;
    let (mut t8x8, mut cr) = (false, cb);
    if r.more() {
        t8x8 = r.flag()?;
        need(!r.flag()?, "scaling lists")?;
        cr = signed(r.se()?, "second_chroma_qp_index_offset")?;
    }
    Ok(Pps {
        cabac,
        pic_order,
        refs,
        qp,
        qs,
        cb,
        cr,
        deblocking,
        redundant,
        fields: cabac as u32
            | bipred << 2
            | (t8x8 as u32) << 4
            | (constrained as u32) << 6
            | (pic_order as u32) << 7
            | (deblocking as u32) << 8
            | (redundant as u32) << 9,
    })
}

fn slice(n: &[u8], s: &Sps, p: &Pps) -> Result<Slice, String> {
    const P: u32 = 0;
    const I: u32 = 2;
    let mut r = Reader::new(n);
    let idr = nal_type(n) == 5;
    need(n[0] & 0x60 != 0, "it may not be predicted from")?;
    r.u(8)?;
    let first_mb = narrow(r.ue()?, "first_mb_in_slice")?;
    let kind = r.ue()? % 5;
    need(kind == P || kind == I, "neither an I nor a P slice")?;
    need(r.ue()? == 0, "a PPS other than 0")?;
    let frame_num = r.u(s.frame_num_bits)?;
    if idr {
        r.ue()?;
    }
    let (mut poc_lsb, mut poc_bottom) = (0, 0);
    if s.poc_type == 0 {
        poc_lsb = r.u(s.poc_bits)?;
        if p.pic_order {
            poc_bottom = r.se()?;
        }
    }
    if p.redundant {
        r.ue()?;
    }
    let mut refs = 0;
    if kind == P {
        refs = if r.flag()? { r.ue()? + 1 } else { p.refs };
        need(refs == 1, "more than one reference")?;
        need(s.refs > 0, "no reference is kept")?;
        if r.flag()? {
            while r.ue()? != 3 {
                r.ue()?;
            }
        }
    }
    if idr {
        r.u(2)?;
    } else if r.flag()? {
        loop {
            match r.ue()? {
                0 => break,
                3 => (r.ue()?, r.ue()?),
                5 => return Err("a reference reset".into()),
                _ => (r.ue()?, 0),
            };
        }
    }
    let cabac_init = match p.cabac && kind == P {
        true => narrow(r.ue()?, "cabac_init_idc")?,
        false => 0,
    };
    let qp = signed(r.se()?, "slice_qp_delta")?;
    let mut deblocking = (0, 0, 0);
    if p.deblocking {
        deblocking.0 = narrow(r.ue()?, "disable_deblocking_filter_idc")?;
        if deblocking.0 != 1 {
            deblocking.1 = signed(r.se()?, "slice_alpha_c0_offset_div2")?;
            deblocking.2 = signed(r.se()?, "slice_beta_offset_div2")?;
        }
    }
    Ok(Slice {
        idr,
        first_mb,
        kind: kind as u8,
        frame_num,
        poc_lsb,
        poc_bottom,
        refs,
        cabac_init,
        qp,
        deblocking,
        bits: narrow(r.pos() as u32, "the slice header's length")?,
    })
}

fn invalid() -> ffi::VAPictureH264 {
    let mut p: ffi::VAPictureH264 = ffi::zeroed();
    p.picture_id = ffi::INVALID_ID;
    p.flags = ffi::PICTURE_H264_INVALID;
    p
}

fn picture(id: VaId, frame_num: u32, poc: (i32, i32), flags: u32) -> ffi::VAPictureH264 {
    let mut p: ffi::VAPictureH264 = ffi::zeroed();
    p.picture_id = id;
    p.frame_idx = frame_num;
    p.flags = flags;
    p.top_field_order_cnt = poc.0;
    p.bottom_field_order_cnt = poc.1;
    p
}

impl H264 {
    /// The order counts of the picture `s` starts.
    fn order(&mut self, sps: &Sps, s: &Slice) -> (i32, i32) {
        if s.idr {
            self.wraps = 0;
            self.last = (0, 0);
        }
        if sps.poc_type == 2 {
            self.wraps += (self.last.0 > s.frame_num) as u32;
            let n = (self.wraps << sps.frame_num_bits) + s.frame_num;
            return (2 * n as i32, 2 * n as i32);
        }
        let max = 1i32 << sps.poc_bits;
        let lsb = s.poc_lsb as i32;
        let (msb, last) = (self.last.1 & !(max - 1), self.last.1 & (max - 1));
        let msb = if lsb < last && last - lsb >= max / 2 {
            msb + max
        } else if lsb > last && lsb - last > max / 2 {
            msb - max
        } else {
            msb
        };
        (msb + lsb, msb + lsb + s.poc_bottom)
    }
}

impl Syntax for H264 {
    fn sets(&mut self, units: &[&[u8]]) -> Result<Size, String> {
        for n in units {
            match nal_type(n) {
                7 => self.sps = Some(sps(n)?),
                8 => self.pps = Some(pps(n)?),
                _ => {}
            }
        }
        self.sps.map(|s| s.size).ok_or_else(|| "no SPS".into())
    }

    fn buffers(
        &mut self,
        units: &[&[u8]],
        target: VaId,
        reference: Option<VaId>,
    ) -> Result<Vec<Buffer>, String> {
        let (s, p) = self.sps.zip(self.pps).ok_or("no parameter sets")?;
        let slices = units
            .iter()
            .filter(|n| matches!(nal_type(n), 1 | 5))
            .map(|n| Ok((*n, slice(n, &s, &p)?)))
            .collect::<Result<Vec<_>, String>>()?;
        let Some((_, first)) = slices.first() else {
            return Err("no slice".into());
        };
        need(first.first_mb == 0, "its first slice is missing")?;
        let (last_num, last_poc) = self.last;
        let num = match first.idr {
            true => 0,
            false => (last_num + 1) % (1 << s.frame_num_bits),
        };
        need(
            slices
                .iter()
                .all(|(_, s)| (s.idr, s.frame_num) == (first.idr, num)),
            "it doesn't follow the picture before",
        )?;
        let poc = self.order(&s, first);
        need(
            first.idr || poc.0 > last_poc,
            "it isn't shown after the one before",
        )?;
        let reference = match reference {
            Some(r) if !first.idr => {
                let flags = ffi::PICTURE_H264_SHORT_TERM_REFERENCE;
                picture(r, last_num, (last_poc, last_poc), flags)
            }
            _ => invalid(),
        };
        let predicted = slices.iter().any(|(_, s)| s.refs > 0);
        need(
            !predicted || reference.picture_id != ffi::INVALID_ID,
            "it predicts from a picture that isn't there",
        )?;
        let pic = ffi::param(|b: &mut ffi::VAPictureParameterBufferH264| {
            b.curr_pic = picture(target, first.frame_num, poc, 0);
            b.reference_frames = [invalid(); 16];
            b.reference_frames[0] = reference;
            b.picture_width_in_mbs_minus1 = (s.mbs.0 - 1) as u16;
            b.picture_height_in_mbs_minus1 = (s.mbs.1 - 1) as u16;
            b.num_ref_frames = s.refs;
            b.seq_fields = s.fields;
            b.pic_init_qp_minus26 = p.qp;
            b.pic_init_qs_minus26 = p.qs;
            b.chroma_qp_index_offset = p.cb;
            b.second_chroma_qp_index_offset = p.cr;
            b.pic_fields = p.fields | 1 << 10;
            b.frame_num = first.frame_num as u16;
        });
        let flat = ffi::param(|b: &mut ffi::VAIQMatrixBufferH264| {
            b.scaling_list_4x4 = [[16; 16]; 6];
            b.scaling_list_8x8 = [[16; 64]; 2];
        });
        let mut out = vec![
            Buffer::new(ffi::BUF_DEC_PICTURE, pic),
            Buffer::new(ffi::BUF_DEC_MATRIX, flat),
        ];
        for (n, s) in &slices {
            let b = ffi::param(|b: &mut ffi::VASliceParameterBufferH264| {
                b.slice_data_size = n.len() as u32;
                b.slice_data_bit_offset = s.bits;
                b.first_mb_in_slice = s.first_mb;
                b.slice_type = s.kind;
                b.cabac_init_idc = s.cabac_init;
                b.slice_qp_delta = s.qp;
                b.disable_deblocking_filter_idc = s.deblocking.0;
                b.slice_alpha_c0_offset_div2 = s.deblocking.1;
                b.slice_beta_offset_div2 = s.deblocking.2;
                b.ref_pic_list0 = [invalid(); 32];
                b.ref_pic_list1 = [invalid(); 32];
                if s.refs > 0 {
                    b.ref_pic_list0[0] = reference;
                    b.luma_weight_l0[0] = 1;
                    b.chroma_weight_l0[0] = [1; 2];
                }
            });
            out.push(Buffer::new(ffi::BUF_DEC_SLICE, b));
            out.push(Buffer::new(ffi::BUF_DEC_DATA, n.to_vec()));
        }
        self.last = (first.frame_num, poc.0);
        Ok(out)
    }
}
