//! Media Foundation streams from a helper process on a real Windows, with the H.264 encoder
//! Windows brings along in place of a graphics card's (`STARFOLD_SOFTWARE_MFT`, in debug builds
//! only). This program stands in for the server and, run again by it with starfold's own flags,
//! for its probe children and helpers. Every case runs in a process of its own, one after the
//! other: an encoder that is slow for lack of a processor would be given up.

#[cfg(not(windows))]
fn main() {}

#[cfg(windows)]
fn main() {
    windows::main()
}

#[cfg(windows)]
mod windows {
    use starfold::encoder::caps::{host_providers, Registry, PROBE_TIMEOUT};
    use starfold::encoder::isolate;
    use starfold::encoder::{
        self, AccessUnit, Backend, Codec, EncodeError, EncodeOptions, EncoderConfig, FrameView,
        RateConfig, VideoEncoder,
    };
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Command, Stdio};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const CASE: &str = "--case";
    const IS_KILLED: &str = "is_killed";
    const SIZE: (u32, u32) = (320, 240);

    const CASES: &[(&str, fn())] = &[
        ("a_helper_reports", a_helper_reports),
        ("streams", streams),
        ("a_killed_helper_costs_its_stream", a_killed_helper),
        ("the_helper_leaves_with_the_server", leaves_with_the_server),
    ];

    /// The process ids of the helpers this process opened, from its own log.
    static HELPERS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

    struct Log;

    impl log::Log for Log {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, r: &log::Record<'_>) {
            let line = r.args().to_string();
            eprintln!("{line}");
            let pid: Option<u32> = line
                .strip_prefix("mediafoundation helper ")
                .and_then(|l| l.split_once(": opened"))
                .and_then(|(pid, _)| pid.parse().ok());
            HELPERS.lock().unwrap().extend(pid);
        }

        fn flush(&self) {}
    }

    pub fn main() {
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.first().map(String::as_str) {
            Some(isolate::FLAG | encoder::HELPER_FLAG) => starfold::main(),
            Some(CASE) => {
                isolate::enable();
                log::set_logger(&Log).unwrap();
                log::set_max_level(log::LevelFilter::Info);
                match CASES.iter().find(|(name, _)| *name == args[1]) {
                    Some((_, run)) => run(),
                    None => is_killed(),
                }
            }
            _ => all(),
        }
    }

    fn all() {
        let mut failed: Vec<&str> = Vec::new();
        for (name, _) in CASES {
            let out = case(name).output().unwrap();
            let ok = out.status.success();
            println!("test {name} ... {}", if ok { "ok" } else { "FAILED" });
            println!("{}", String::from_utf8_lossy(&out.stderr));
            failed.extend((!ok).then_some(*name));
        }
        assert!(failed.is_empty(), "failed: {failed:?}");
    }

    fn case(name: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([CASE, name]).env("STARFOLD_SOFTWARE_MFT", "1");
        cmd
    }

    /// Probes as the server does when it starts.
    fn probe(backend: Backend) -> Registry {
        let probes = host_providers(true, true, true)
            .into_iter()
            .filter(|p| p.backend() == backend)
            .collect();
        Registry::probe(probes, PROBE_TIMEOUT)
    }

    /// Quick Sync's probe runs in a helper too, and its report arrives on every host: without
    /// an Intel adapter, or any graphics, it says so.
    fn a_helper_reports() {
        let found = probe(Backend::Qsv);
        let says = |r: &str| r.starts_with("no Intel") || r.starts_with("CreateDXGIFactory1");
        let reported = found.diagnostics.iter().any(|d| says(&d.reason));
        assert!(reported || !found.encoders.is_empty(), "{found:?}");
    }

    /// Probes and opens a stream.
    fn open() -> Box<dyn VideoEncoder> {
        let found = probe(Backend::MediaFoundation);
        assert!(
            found.eligible(Codec::H264).next().is_some(),
            "Windows has no H.264 encoder here, or it failed the probe: {found:?}"
        );
        reopen().unwrap()
    }

    fn reopen() -> Result<Box<dyn VideoEncoder>, EncodeError> {
        encoder::open(&EncoderConfig {
            backend: Backend::MediaFoundation,
            codec: Codec::H264,
            width: SIZE.0,
            height: SIZE.1,
            fps: 30,
            threads: 1,
            rate: RateConfig::new(24.0, 1000, 30),
            best_quality: 24.0,
            preset: String::new(),
        })
    }

    fn flat(luma: u8) -> Vec<u8> {
        vec![luma; (SIZE.0 * SIZE.1) as usize]
    }

    fn noise() -> Vec<u8> {
        let mut x = 1u32;
        let mut next = |_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        };
        (0..SIZE.0 * SIZE.1).map(&mut next).collect()
    }

    fn frame(
        enc: &mut dyn VideoEncoder,
        y: Vec<u8>,
        key: bool,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        let w = SIZE.0 as usize;
        let uv = vec![128; y.len() / 4];
        let f = FrameView {
            width: SIZE.0,
            height: SIZE.1,
            y: &y,
            u: &uv,
            v: &uv,
            stride_y: w,
            stride_uv: w / 2,
        };
        let opts = EncodeOptions {
            force_keyframe: key,
            ..Default::default()
        };
        enc.encode(&f, opts)
    }

    fn off() -> Option<String> {
        let mut all = encoder::turned_off().into_iter();
        all.find(|(b, _)| *b == Backend::MediaFoundation)
            .map(|(_, why)| why)
    }

    fn last_helper() -> u32 {
        *HELPERS.lock().unwrap().last().expect("a helper")
    }

    fn runs(pid: u32) -> bool {
        let out = Command::new("tasklist")
            .args(["/NH", "/FO", "CSV", "/FI", &format!("PID eq {pid}")])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
    }

    fn gone(pid: u32) -> bool {
        let end = Instant::now() + Duration::from_secs(15);
        while runs(pid) {
            if Instant::now() >= end {
                return false;
            }
        }
        true
    }

    fn streams() {
        let mut enc = open();
        let helper = last_helper();
        assert!(runs(helper));
        for (luma, key) in [(60, false), (90, false), (120, true), (150, false)] {
            let aus = frame(enc.as_mut(), flat(luma), key).unwrap();
            assert_eq!(aus.len(), 1);
            assert!(!aus[0].data.is_empty());
            assert!(aus[0].keyframe || !(key || luma == 60));
            assert!(aus[0].config.is_some() || luma != 60);
        }
        enc.set_rate(RateConfig::new(24.0, 6000, 30)).unwrap();
        let mut size = |y| frame(enc.as_mut(), y, true).unwrap()[0].data.len();
        let (plain, busy) = (size(flat(180)), size(noise()));
        assert!(busy > 4 * plain, "one picture for another: {plain}, {busy}");
        assert_eq!(last_helper(), helper, "one helper all along");
        drop(enc);
        assert!(gone(helper), "helper {helper} outlived its stream");
        assert_eq!(off(), None);
    }

    /// The first helper that dies costs its stream, the second Media Foundation.
    fn a_killed_helper() {
        let mut enc = open();
        for last in [false, true] {
            frame(enc.as_mut(), flat(60), true).unwrap();
            let helper = last_helper().to_string();
            let mut kill = Command::new("taskkill");
            assert!(kill
                .args(["/F", "/PID", &helper])
                .status()
                .unwrap()
                .success());
            let t = Instant::now();
            assert!(frame(enc.as_mut(), flat(90), false).is_err());
            assert!(t.elapsed() < Duration::from_secs(5));
            assert_eq!(off().is_some(), last, "{:?}", off());
            if !last {
                enc = reopen().unwrap();
            }
        }
        assert!(reopen().is_err());
    }

    /// A server that streams until it is killed; it says which helper it has.
    fn is_killed() {
        let mut enc = open();
        frame(enc.as_mut(), flat(60), true).unwrap();
        println!("{}", last_helper());
        std::thread::sleep(Duration::from_secs(60));
    }

    /// Killing the server takes its helper with it.
    fn leaves_with_the_server() {
        struct Server(Child);
        impl Drop for Server {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut cmd = case(IS_KILLED);
        let mut server = Server(cmd.stdout(Stdio::piped()).spawn().unwrap());
        let mut line = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper: u32 = line.trim().parse().expect("the helper's process id");
        assert!(runs(helper));
        drop(server);
        assert!(gone(helper), "helper {helper} outlived the server");
    }
}
