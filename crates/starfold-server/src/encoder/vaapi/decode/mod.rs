//! Decodes what a session coded, on the same device, so that a probe can look at the
//! pictures. The driver's decoder is told what the stream's own headers say, never what the
//! encoder was asked for: a header the driver got wrong shows. Reads what the encoders here
//! write (progressive 8-bit 4:2:0, every picture predicted from the one before, no tiles,
//! weights or scaling lists, HEVC in one slice); anything else is an error.

mod h264;
mod hevc;

use super::driver::Driver;
use super::ffi::{self, VaId};
use super::session::Buffer;
use crate::encoder::{h264 as nals, Codec, EncodeError};
use std::ffi::c_int;

/// A codec's headers, as the driver's decoder wants them.
trait Syntax: Send {
    /// Takes the parameter sets among `units`, before their pictures.
    fn sets(&mut self, units: &[&[u8]]) -> Result<Size, String>;
    /// The buffers that decode the picture in `units` into `target`, given the surface the
    /// last picture was decoded into. It is an error if that isn't the one a viewer's decoder
    /// would predict from.
    fn buffers(
        &mut self,
        units: &[&[u8]],
        target: VaId,
        reference: Option<VaId>,
    ) -> Result<Vec<Buffer>, String>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Size {
    coded: (u32, u32),
    /// What the stream says a viewer shows of it: its size, from the top left.
    shown: (u32, u32),
}

/// A decoded picture, NV12 without padding.
pub struct Shown {
    pub width: usize,
    pub height: usize,
    pub nv12: Vec<u8>,
}

pub struct Decoder {
    drv: Box<dyn Driver>,
    syntax: Box<dyn Syntax>,
    profile: c_int,
    config: VaId,
    ctx: VaId,
    surfaces: Vec<VaId>,
    size: Size,
    /// The surface the next picture goes to; the other one holds the last picture.
    cur: usize,
    decoded: bool,
}

impl Decoder {
    /// Whether [`Decoder::open`] knows `codec`.
    pub fn knows(codec: Codec) -> bool {
        matches!(codec, Codec::H264 | Codec::Hevc)
    }

    pub fn open(mut drv: Box<dyn Driver>, codec: Codec) -> Result<Decoder, EncodeError> {
        let (profiles, syntax): (&[c_int], Box<dyn Syntax>) = match codec {
            Codec::H264 => (super::h264::PROFILES, Box::<h264::H264>::default()),
            Codec::Hevc => (super::hevc::PROFILES, Box::<hevc::Hevc>::default()),
            c => return Err(EncodeError(format!("no {c:?} decoder here"))),
        };
        let decodes = |p: &&c_int| {
            drv.entrypoints(**p)
                .is_ok_and(|e| e.contains(&ffi::ENTRYPOINT_VLD))
        };
        let Some(&profile) = profiles.iter().find(decodes) else {
            return Err(EncodeError(format!(
                "the device doesn't decode {codec:?}, so what it encodes can't be checked"
            )));
        };
        Ok(Decoder {
            drv,
            syntax,
            profile,
            config: ffi::INVALID_ID,
            ctx: ffi::INVALID_ID,
            surfaces: Vec::new(),
            size: Size::default(),
            cur: 0,
            decoded: false,
        })
    }

    fn close(&mut self) {
        self.drv.destroy(self.config, self.ctx, &self.surfaces);
        self.config = ffi::INVALID_ID;
        self.ctx = ffi::INVALID_ID;
        self.surfaces.clear();
        self.decoded = false;
    }

    fn resize(&mut self, size: Size) -> Result<(), EncodeError> {
        if size.coded != self.size.coded || self.surfaces.is_empty() {
            self.close();
            let (w, h) = size.coded;
            let format = [(ffi::ATTRIB_RT_FORMAT, ffi::RT_FORMAT_YUV420)];
            self.config = self
                .drv
                .create_config(self.profile, ffi::ENTRYPOINT_VLD, &format)?;
            self.surfaces = self.drv.create_surfaces(w, h, 2)?;
            self.ctx = self.drv.create_context(self.config, w, h, &self.surfaces)?;
        }
        self.size = size;
        Ok(())
    }

    /// Decodes one access unit (Annex B).
    pub fn decode(&mut self, unit: &[u8]) -> Result<Shown, EncodeError> {
        let units: Vec<&[u8]> = nals::nal_units(unit).collect();
        let bad = |e: String| EncodeError(format!("its stream can't be decoded: {e}"));
        let size = self.syntax.sets(&units).map_err(bad)?;
        self.resize(size)?;
        let target = self.surfaces[self.cur];
        let reference = self.decoded.then_some(self.surfaces[1 - self.cur]);
        let buffers = self
            .syntax
            .buffers(&units, target, reference)
            .map_err(bad)?;
        let mut ids = Vec::with_capacity(buffers.len());
        let mut res = Ok(());
        for b in &buffers {
            match self.drv.create_buffer(self.ctx, b.kind, &b.data) {
                Ok(id) => ids.push(id),
                Err(e) => {
                    res = Err(e);
                    break;
                }
            }
        }
        if res.is_ok() {
            res = self.drv.run(self.ctx, target, &ids);
        }
        for id in ids {
            self.drv.destroy_buffer(id);
        }
        res.map_err(|e| EncodeError(format!("decoding it back: {e}")))?;
        let nv12 = self.drv.download(target, size.coded, size.shown)?;
        self.cur = 1 - self.cur;
        self.decoded = true;
        Ok(Shown {
            width: size.shown.0 as usize,
            height: size.shown.1 as usize,
            nv12,
        })
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.close();
    }
}

/// An error unless `ok`.
fn need(ok: bool, what: &str) -> Result<(), String> {
    match ok {
        true => Ok(()),
        false => Err(what.into()),
    }
}

fn narrow<T: TryFrom<u32>>(v: u32, what: &str) -> Result<T, String> {
    T::try_from(v).map_err(|_| format!("{what} is {v}"))
}

fn signed(v: i32, what: &str) -> Result<i8, String> {
    i8::try_from(v).map_err(|_| format!("{what} is {v}"))
}

/// The coded size and what is left of it after cropping `right` and `bottom`.
fn cropped(coded: (u32, u32), right: u32, bottom: u32) -> Result<(u32, u32), String> {
    let left = |a: u32, b: u32| a.checked_sub(b).filter(|&v| v > 0);
    left(coded.0, right)
        .zip(left(coded.1, bottom))
        .ok_or_else(|| "it crops the whole picture".into())
}
