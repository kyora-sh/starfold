//! HEVC headers for the decoder.

use super::super::bits::Reader;
use super::super::ffi::{self, VaId};
use super::super::session::Buffer;
use super::{cropped, narrow, need, signed, Size, Syntax};
use crate::encoder::hevc::{is_slice, nal_type, NAL_PPS, NAL_SPS};

const CURRENT: u32 = ffi::PICTURE_HEVC_RPS_ST_CURR_BEFORE;

/// The pictures a slice keeps: each one's distance in order count, and whether the current
/// picture may predict from it.
type RefSet = Vec<(i32, bool)>;

#[derive(Clone, Default)]
struct Sps {
    size: Size,
    pictures: u8,
    poc_bits: u32,
    blocks: [u8; 4],
    depths: [u8; 2],
    amp: bool,
    sao: bool,
    sets: Vec<RefSet>,
    long_term: bool,
    tmvp: bool,
    strong_intra: bool,
}

#[derive(Clone, Copy, Default)]
struct Pps {
    dependent: bool,
    output: bool,
    extra_bits: u32,
    sign_hiding: bool,
    cabac_init: bool,
    refs: [u32; 2],
    qp: i8,
    constrained: bool,
    transform_skip: bool,
    cu_qp_delta: Option<u8>,
    cb: i8,
    cr: i8,
    chroma_offsets: bool,
    bypass: bool,
    across_slices: bool,
    deblocking_override: bool,
    deblocking_off: bool,
    beta: i8,
    tc: i8,
    lists: bool,
    merge: u8,
    extension: bool,
}

#[derive(Default)]
struct Slice {
    irap: bool,
    idr: bool,
    kind: u32,
    poc_lsb: u32,
    set: RefSet,
    set_bits: u32,
    tmvp: bool,
    sao: [bool; 2],
    refs: [u32; 2],
    mvd_l1_zero: bool,
    cabac_init: bool,
    from_l1: bool,
    merge: u8,
    qp: i8,
    cb: i8,
    cr: i8,
    deblocking_off: bool,
    beta: i8,
    tc: i8,
    across: bool,
    bytes: u32,
}

#[derive(Default)]
pub struct Hevc {
    sps: Option<Sps>,
    pps: Option<Pps>,
    /// The order count of the last picture.
    last: i32,
}

fn ref_set(r: &mut Reader, first: bool) -> Result<RefSet, String> {
    need(first || !r.flag()?, "a predicted reference picture set")?;
    let (before, after) = (r.ue()?, r.ue()?);
    need(before + after <= 16, "a bad reference picture set")?;
    let mut set = RefSet::new();
    for (n, sign) in [(before, -1), (after, 1)] {
        let mut poc = 0;
        for _ in 0..n {
            poc += sign * (r.ue()?.min(1 << 15) as i32 + 1);
            set.push((poc, r.flag()?));
        }
    }
    Ok(set)
}

fn sps(n: &[u8]) -> Result<Sps, String> {
    let mut r = Reader::new(n);
    r.u(16)?;
    r.u(4)?;
    let layers = r.u(3)?;
    r.flag()?;
    r.skip(88)?;
    r.u(8)?;
    let mut present = Vec::new();
    for _ in 0..layers {
        present.push((r.flag()?, r.flag()?));
    }
    if layers > 0 {
        r.skip(2 * (8 - layers))?;
    }
    for (profile, level) in present {
        r.skip(88 * profile as u32 + 8 * level as u32)?;
    }
    need(r.ue()? == 0, "an SPS other than 0")?;
    need(r.ue()? == 1, "not 4:2:0")?;
    let coded = (r.ue()?, r.ue()?);
    need(coded.0 <= 16384 && coded.1 <= 16384, "a bad size")?;
    let mut crop = [0; 4];
    if r.flag()? {
        for c in &mut crop {
            *c = r.ue()?.min(1 << 16);
        }
    }
    need(crop[0] == 0 && crop[2] == 0, "cropped at the left or top")?;
    need(r.ue()? == 0 && r.ue()? == 0, "not 8 bit")?;
    let mut s = Sps {
        size: Size {
            coded,
            shown: cropped(coded, 2 * crop[1], 2 * crop[3])?,
        },
        poc_bits: r.ue()? + 4,
        ..Default::default()
    };
    need(s.poc_bits <= 16, "a bad SPS")?;
    let every_layer = r.flag()?;
    for _ in 0..if every_layer { layers + 1 } else { 1 } {
        s.pictures = narrow(r.ue()?, "sps_max_dec_pic_buffering_minus1")?;
        r.ue()?;
        r.ue()?;
    }
    for b in &mut s.blocks {
        *b = narrow(r.ue()?, "a block size")?;
    }
    let [min, more, ..] = s.blocks;
    need(min <= 3 && more <= 3 - min, "a bad block size")?;
    let inter = narrow(r.ue()?, "a transform depth")?;
    s.depths = [narrow(r.ue()?, "a transform depth")?, inter];
    need(!r.flag()?, "scaling lists")?;
    s.amp = r.flag()?;
    s.sao = r.flag()?;
    need(!r.flag()?, "PCM blocks")?;
    let sets = r.ue()?;
    need(sets <= 64, "a bad SPS")?;
    for i in 0..sets {
        s.sets.push(ref_set(&mut r, i == 0)?);
    }
    s.long_term = r.flag()?;
    need(
        !s.long_term || r.ue()? == 0,
        "long-term references in its SPS",
    )?;
    s.tmvp = r.flag()?;
    s.strong_intra = r.flag()?;
    Ok(s)
}

fn pps(n: &[u8]) -> Result<Pps, String> {
    let mut r = Reader::new(n);
    r.u(16)?;
    need(r.ue()? == 0 && r.ue()? == 0, "a PPS or SPS other than 0")?;
    let mut p = Pps {
        dependent: r.flag()?,
        output: r.flag()?,
        extra_bits: r.u(3)?,
        sign_hiding: r.flag()?,
        cabac_init: r.flag()?,
        refs: [r.ue()? + 1, r.ue()? + 1],
        qp: signed(r.se()?, "init_qp")?,
        constrained: r.flag()?,
        transform_skip: r.flag()?,
        ..Default::default()
    };
    if r.flag()? {
        p.cu_qp_delta = Some(narrow(r.ue()?, "diff_cu_qp_delta_depth")?);
    }
    p.cb = signed(r.se()?, "pps_cb_qp_offset")?;
    p.cr = signed(r.se()?, "pps_cr_qp_offset")?;
    p.chroma_offsets = r.flag()?;
    need(!r.flag()? && !r.flag()?, "weighted prediction")?;
    p.bypass = r.flag()?;
    need(!r.flag()? && !r.flag()?, "tiles or wavefronts")?;
    p.across_slices = r.flag()?;
    if r.flag()? {
        p.deblocking_override = r.flag()?;
        p.deblocking_off = r.flag()?;
        if !p.deblocking_off {
            p.beta = signed(r.se()?, "pps_beta_offset_div2")?;
            p.tc = signed(r.se()?, "pps_tc_offset_div2")?;
        }
    }
    need(!r.flag()?, "scaling lists")?;
    p.lists = r.flag()?;
    p.merge = narrow(r.ue()?, "log2_parallel_merge_level")?;
    p.extension = r.flag()?;
    Ok(p)
}

fn slice(n: &[u8], s: &Sps, p: &Pps) -> Result<Slice, String> {
    const B: u32 = 0;
    const I: u32 = 2;
    let mut r = Reader::new(n);
    let t = nal_type(n);
    r.u(16)?;
    need(r.flag()?, "more than one slice")?;
    let mut h = Slice {
        irap: (16..=23).contains(&t),
        idr: matches!(t, 19 | 20),
        deblocking_off: p.deblocking_off,
        beta: p.beta,
        tc: p.tc,
        across: p.across_slices,
        ..Default::default()
    };
    if h.irap {
        r.flag()?;
    }
    need(r.ue()? == 0, "a PPS other than 0")?;
    r.skip(p.extra_bits)?;
    h.kind = r.ue()?;
    need(h.kind <= I, "a bad slice type")?;
    if p.output {
        r.flag()?;
    }
    if !h.idr {
        h.poc_lsb = r.u(s.poc_bits)?;
        if !r.flag()? {
            let at = r.pos();
            h.set = ref_set(&mut r, s.sets.is_empty())?;
            h.set_bits = (r.pos() - at) as u32;
        } else {
            let bits = s.sets.len().next_power_of_two().trailing_zeros();
            let i = r.u(bits)? as usize;
            h.set = s
                .sets
                .get(i)
                .ok_or("no such reference picture set")?
                .clone();
        }
        need(!s.long_term || r.ue()? == 0, "long-term references")?;
        h.tmvp = s.tmvp && r.flag()?;
    }
    if s.sao {
        h.sao = [r.flag()?, r.flag()?];
    }
    if h.kind != I {
        h.refs = [p.refs[0], if h.kind == B { p.refs[1] } else { 0 }];
        if r.flag()? {
            h.refs[0] = r.ue()? + 1;
            if h.kind == B {
                h.refs[1] = r.ue()? + 1;
            }
        }
        need(h.refs[0] <= 15 && h.refs[1] <= 15, "too many references")?;
        let used = h.set.iter().filter(|p| p.1).count();
        need(used == 1, "not one reference")?;
        h.mvd_l1_zero = h.kind == B && r.flag()?;
        h.cabac_init = p.cabac_init && r.flag()?;
        if h.tmvp {
            h.from_l1 = h.kind == B && !r.flag()?;
            if h.refs[h.from_l1 as usize] > 1 {
                r.ue()?;
            }
        }
        h.merge = narrow(r.ue()?, "five_minus_max_num_merge_cand")?;
    }
    h.qp = signed(r.se()?, "slice_qp_delta")?;
    if p.chroma_offsets {
        h.cb = signed(r.se()?, "slice_cb_qp_offset")?;
        h.cr = signed(r.se()?, "slice_cr_qp_offset")?;
    }
    if p.deblocking_override && r.flag()? {
        h.deblocking_off = r.flag()?;
        if !h.deblocking_off {
            h.beta = signed(r.se()?, "slice_beta_offset_div2")?;
            h.tc = signed(r.se()?, "slice_tc_offset_div2")?;
        }
    }
    if p.across_slices && (h.sao[0] || h.sao[1] || !h.deblocking_off) {
        h.across = r.flag()?;
    }
    if p.extension {
        let bytes = r.ue()?;
        r.skip(bytes.min(256) * 8)?;
    }
    need(r.flag()?, "a slice header without its end")?;
    h.bytes = r.pos().div_ceil(8) as u32;
    Ok(h)
}

fn picture(id: VaId, poc: i32, flags: u32) -> ffi::VAPictureHEVC {
    let mut p: ffi::VAPictureHEVC = ffi::zeroed();
    p.picture_id = id;
    p.pic_order_cnt = poc;
    p.flags = flags;
    p
}

impl Hevc {
    fn order(&self, sps: &Sps, s: &Slice) -> i32 {
        if s.irap {
            return s.poc_lsb as i32;
        }
        let max = 1i32 << sps.poc_bits;
        let lsb = s.poc_lsb as i32;
        let (msb, last) = (self.last & !(max - 1), self.last & (max - 1));
        if lsb < last && last - lsb >= max / 2 {
            msb + max + lsb
        } else if lsb > last && lsb - last > max / 2 {
            msb - max + lsb
        } else {
            msb + lsb
        }
    }
}

impl Syntax for Hevc {
    fn sets(&mut self, units: &[&[u8]]) -> Result<Size, String> {
        for n in units {
            match nal_type(n) {
                NAL_SPS => self.sps = Some(sps(n)?),
                NAL_PPS => self.pps = Some(pps(n)?),
                _ => {}
            }
        }
        self.sps
            .as_ref()
            .map(|s| s.size)
            .ok_or_else(|| "no SPS".into())
    }

    fn buffers(
        &mut self,
        units: &[&[u8]],
        target: VaId,
        reference: Option<VaId>,
    ) -> Result<Vec<Buffer>, String> {
        let (s, p) = self
            .sps
            .as_ref()
            .zip(self.pps.as_ref())
            .ok_or("no parameter sets")?;
        let mut slices = units.iter().filter(|n| is_slice(nal_type(n)));
        let n = *slices.next().ok_or("no slice")?;
        need(slices.next().is_none(), "more than one slice")?;
        let h = slice(n, s, p)?;
        let poc = self.order(s, &h);
        need(
            h.irap || poc > self.last,
            "it isn't shown after the one before",
        )?;
        let mut references = [picture(ffi::INVALID_ID, 0, ffi::PICTURE_HEVC_INVALID); 15];
        if let Some(&(distance, _)) = h.set.iter().find(|p| p.1) {
            let there = reference.filter(|_| poc + distance == self.last);
            let id = there.ok_or("it predicts from a picture that isn't there")?;
            references[0] = picture(id, self.last, CURRENT);
        }
        let [min_cb, max_cb, min_tb, max_tb] = s.blocks;
        let pic = ffi::param(|b: &mut ffi::VAPictureParameterBufferHEVC| {
            b.curr_pic = picture(target, poc, 0);
            b.reference_frames = references;
            b.pic_width_in_luma_samples = s.size.coded.0 as u16;
            b.pic_height_in_luma_samples = s.size.coded.1 as u16;
            b.pic_fields = 1
                | (p.transform_skip as u32) << 5
                | (s.amp as u32) << 6
                | (s.strong_intra as u32) << 7
                | (p.sign_hiding as u32) << 8
                | (p.constrained as u32) << 9
                | (p.cu_qp_delta.is_some() as u32) << 10
                | (p.bypass as u32) << 13
                | (p.across_slices as u32) << 16
                | 1 << 17;
            b.sps_max_dec_pic_buffering_minus1 = s.pictures;
            b.log2_min_luma_coding_block_size_minus3 = min_cb;
            b.log2_diff_max_min_luma_coding_block_size = max_cb;
            b.log2_min_transform_block_size_minus2 = min_tb;
            b.log2_diff_max_min_transform_block_size = max_tb;
            b.max_transform_hierarchy_depth_intra = s.depths[0];
            b.max_transform_hierarchy_depth_inter = s.depths[1];
            b.init_qp_minus26 = p.qp;
            b.diff_cu_qp_delta_depth = p.cu_qp_delta.unwrap_or(0);
            b.pps_cb_qp_offset = p.cb;
            b.pps_cr_qp_offset = p.cr;
            b.log2_parallel_merge_level_minus2 = p.merge;
            b.slice_parsing_fields = p.lists as u32
                | (s.long_term as u32) << 1
                | (s.tmvp as u32) << 2
                | (p.cabac_init as u32) << 3
                | (p.output as u32) << 4
                | (p.dependent as u32) << 5
                | (p.chroma_offsets as u32) << 6
                | (s.sao as u32) << 7
                | (p.deblocking_override as u32) << 8
                | (p.deblocking_off as u32) << 9
                | (p.extension as u32) << 10
                | (h.irap as u32) << 11
                | (h.idr as u32) << 12
                | (h.irap as u32) << 13;
            b.log2_max_pic_order_cnt_lsb_minus4 = (s.poc_bits - 4) as u8;
            b.num_short_term_ref_pic_sets = s.sets.len() as u8;
            b.num_ref_idx_l0_default_active_minus1 = (p.refs[0] - 1) as u8;
            b.num_ref_idx_l1_default_active_minus1 = (p.refs[1] - 1) as u8;
            b.pps_beta_offset_div2 = p.beta;
            b.pps_tc_offset_div2 = p.tc;
            b.num_extra_slice_header_bits = p.extra_bits as u8;
            b.st_rps_bits = h.set_bits;
        });
        let data = ffi::param(|b: &mut ffi::VASliceParameterBufferHEVC| {
            b.slice_data_size = n.len() as u32;
            b.slice_data_byte_offset = h.bytes;
            b.ref_pic_list = [[0xff; 15]; 2];
            for (list, &refs) in b.ref_pic_list.iter_mut().zip(&h.refs) {
                list[..refs as usize].fill(0);
            }
            b.long_slice_flags = 1
                | h.kind << 2
                | (h.sao[0] as u32) << 6
                | (h.sao[1] as u32) << 7
                | (h.mvd_l1_zero as u32) << 8
                | (h.cabac_init as u32) << 9
                | (h.tmvp as u32) << 10
                | (h.deblocking_off as u32) << 11
                | (!h.from_l1 as u32) << 12
                | (h.across as u32) << 13;
            b.collocated_ref_idx = if h.tmvp { 0 } else { 0xff };
            b.num_ref_idx_l0_active_minus1 = h.refs[0].saturating_sub(1) as u8;
            b.num_ref_idx_l1_active_minus1 = h.refs[1].saturating_sub(1) as u8;
            b.slice_qp_delta = h.qp;
            b.slice_cb_qp_offset = h.cb;
            b.slice_cr_qp_offset = h.cr;
            b.slice_beta_offset_div2 = h.beta;
            b.slice_tc_offset_div2 = h.tc;
            b.five_minus_max_num_merge_cand = h.merge;
        });
        self.last = poc;
        Ok(vec![
            Buffer::new(ffi::BUF_DEC_PICTURE, pic),
            Buffer::new(ffi::BUF_DEC_SLICE, data),
            Buffer::new(ffi::BUF_DEC_DATA, n.to_vec()),
        ])
    }
}
