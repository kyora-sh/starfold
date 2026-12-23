//! Media Foundation: discovery of the hardware encoder MFTs for each output format, and
//! EXPERIMENTAL H.264, HEVC and AV1 encoders on them (8-bit 4:2:0, low-latency mode,
//! IDR + P, an IDR on request). None of this has run on real hardware yet: `--encoder auto`
//! never picks it, only `--encoder mediafoundation` does.
//!
//! An MFT is the vendor's code, so it only ever runs in another process: the probe's child,
//! and for streaming one helper per encoder ([`super::remote`]), which the server kills when
//! it stops answering. The server itself never loads Media Foundation.

#[cfg(windows)]
mod com;
mod driver;
mod session;
#[cfg(test)]
mod tests;

use super::remote::{helper::Served, HUNG};

/// Tells encoders with the same label apart by the order Windows lists them in: the second one
/// is `<label> #2`.
fn numbered(labels: &[String]) -> Vec<String> {
    let number = |i: usize| labels[..=i].iter().filter(|l| **l == labels[i]).count();
    let name = |(i, l): (usize, &String)| match number(i) {
        1 => l.clone(),
        n => format!("{l} #{n}"),
    };
    labels.iter().enumerate().map(name).collect()
}

/// Codes a sample on `enc`. An encoder that took too long isn't closed, as it may still be at
/// work, and the error says that it [`HUNG`].
fn sample(mut enc: session::Session, width: u32, height: u32) -> Result<(), super::EncodeError> {
    let r = super::hw::sample_with(&mut enc, width, height, true);
    if !enc.stopped() {
        return r;
    }
    std::mem::forget(enc);
    r.map_err(|e| super::EncodeError(format!("{HUNG}: {e}")))
}

#[cfg(windows)]
pub use windows_impl::{child_session, helper_main, off, open, provider, Probe};

#[cfg(windows)]
mod windows_impl {
    use super::super::caps::{
        Acceleration, Chroma, EncoderCapability, Probe as Found, ProbeProvider, ProbeStatus,
        ProfileCapability,
    };
    use super::super::remote::{helper, Kind, Policy, MOVED, TIMING};
    use super::super::{hw, isolate, Backend, Codec, EncodeError, EncoderConfig, VideoEncoder};
    use super::com::{self, MfDriver};
    use super::session::Session;
    use super::{numbered, sample};
    use windows::Win32::Media::MediaFoundation::IMFActivate;

    /// The side of the picture a probe encodes: the smallest `open` codes.
    const SAMPLE_SIDE: u32 = 128;

    const CODECS: [Codec; 3] = [Codec::H264, Codec::Hevc, Codec::Av1];

    /// Media Foundation as its helpers run it.
    static KIND: Kind = Kind {
        backend: Backend::MediaFoundation,
        name: "Media Foundation",
        codecs: &CODECS,
        low_power: false,
    };

    /// This process's Media Foundation.
    static POLICY: Policy = Policy::new(&KIND, TIMING);

    /// Why Media Foundation is off in this process, as it stands now.
    pub fn off() -> Option<String> {
        POLICY.off()
    }

    /// The MFTs that encode `codec`, best first, each with its [`com::label`], [`numbered`].
    fn encoders(codec: Codec) -> Result<Vec<(String, IMFActivate)>, String> {
        com::com()?;
        let mf = com::mf()?;
        let subtype = com::subtype(codec).ok_or_else(|| format!("no {codec:?} subtype"))?;
        let all = unsafe { mf.encoders(subtype) }?;
        let labels: Vec<_> = all.iter().map(|a| unsafe { com::label(a) }).collect();
        Ok(numbered(&labels).into_iter().zip(all).collect())
    }

    fn open_on(a: &IMFActivate, cfg: &EncoderConfig) -> Result<Session, EncodeError> {
        Session::new(Box::new(MfDriver::open(a)?), cfg)
    }

    /// A session for `cfg` on the MFT the probe called `device`.
    fn open_named(device: &str, cfg: &EncoderConfig) -> Result<Session, EncodeError> {
        let all = encoders(cfg.codec).map_err(EncodeError)?;
        match all.iter().find(|(d, _)| d == device) {
            Some((_, a)) => open_on(a, cfg),
            None => Err(EncodeError(format!("{MOVED}: no such encoder"))),
        }
    }

    /// The probe in a process of its own, for [`open`] to keep to the encoders it verifies.
    pub fn provider(child: isolate::Child) -> Box<dyn ProbeProvider> {
        POLICY.provider(child)
    }

    /// Every encoder in this process, one after the other.
    pub struct Probe;

    impl ProbeProvider for Probe {
        fn backend(&self) -> Backend {
            Backend::MediaFoundation
        }

        fn probe(&self) -> Found {
            let mut found = Found::default();
            for codec in CODECS {
                let mfts = match encoders(codec) {
                    Ok(m) => m,
                    Err(e) if e.starts_with("MFTEnumEx") => {
                        found.note(Backend::MediaFoundation, None, format!("{codec:?}: {e}"));
                        continue;
                    }
                    Err(e) => return Found::failed(Backend::MediaFoundation, e),
                };
                for (id, a) in mfts {
                    let mut c = EncoderCapability::new(
                        codec,
                        Backend::MediaFoundation,
                        Acceleration::Hardware,
                        id,
                    );
                    verify(&mut c, &a);
                    found.caps.push(c);
                }
            }
            found
        }
    }

    /// Marks `c` verified if a session on `a` encodes a sample, unavailable if not.
    fn verify(c: &mut EncoderCapability, a: &IMFActivate) {
        let cfg = hw::sample_config(
            Backend::MediaFoundation,
            c.codec,
            SAMPLE_SIDE,
            SAMPLE_SIDE,
            30,
        );
        let r = open_on(a, &cfg).and_then(|enc| sample(enc, SAMPLE_SIDE, SAMPLE_SIDE));
        match r {
            Ok(()) => {
                let profile = if c.codec == Codec::H264 {
                    "high"
                } else {
                    "main"
                };
                c.profiles = vec![ProfileCapability::new(profile, 8, Chroma::Yuv420)];
                c.status = ProbeStatus::Verified;
                c.low_latency = Some(true);
                c.keyframe_control = Some(true);
            }
            Err(e) => c.status = ProbeStatus::Unavailable(format!("sample encode: {e}")),
        }
    }

    /// Opens a Media Foundation encoder for `cfg` in a helper process, on the first MFT that
    /// takes it of those the probe verified its codec on. On each, each new session is first
    /// opened and run in a child process; one that crashes or fails there is never streamed
    /// from, one that hangs there turns Media Foundation off.
    pub fn open(cfg: &EncoderConfig) -> Result<Box<dyn VideoEncoder>, EncodeError> {
        Ok(Box::new(POLICY.open(cfg)?))
    }

    /// The helper's side of [`open`]: serves the session the server asks for, on its MFT.
    pub fn helper_main() -> i32 {
        helper::serve_here(|cfg, o| Ok((open_named(&o.device, cfg)?, o.device.clone())))
    }

    /// The child's side of [`open`]: opens the session `spec` names on its MFT and encodes a
    /// sample, in-process.
    pub fn child_session(spec: &str) -> Result<(), String> {
        let (cfg, device) = hw::parse_spec(Backend::MediaFoundation, spec)
            .ok_or_else(|| format!("bad session {spec:?}"))?;
        let enc = open_named(&device, &cfg)?;
        sample(enc, cfg.width, cfg.height).map_err(String::from)
    }
}
