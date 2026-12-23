//! VA-API and NVENC stream from a helper process, with drivers of our own (`fake_drivers/`)
//! that hang, abort or crash on cue: what a driver does wrong costs the helper, never the server.
//! This program stands in for the server and, run again by it with starfold's own flags, for
//! its probe children and helpers. A backend is given up for the whole process, so every
//! case runs in one of its own.

#[cfg(not(target_os = "linux"))]
fn main() {}

#[cfg(target_os = "linux")]
fn main() {
    linux::main()
}

#[cfg(target_os = "linux")]
mod linux {
    use starfold::encoder::caps::{host_providers, Registry, PROBE_TIMEOUT};
    use starfold::encoder::isolate;
    use starfold::encoder::{
        self, AccessUnit, Backend, Codec, EncodeError, EncodeOptions, EncoderConfig, FrameView,
        RateConfig, VideoEncoder,
    };
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::sync::OnceLock;
    use std::time::{Duration, Instant};

    const CASE: &str = "--case";
    const NODES: &str = "FAKE_NODES";
    const SIZE: (u32, u32) = (320, 240);

    /// `fault` is what goes wrong in the processes with `within` on their command line, on the
    /// first of `devices`.
    struct Case {
        name: &'static str,
        fault: &'static str,
        within: &'static str,
        devices: &'static str,
        run: fn(),
    }

    const STREAM: &str = encoder::HELPER_FLAG;
    const PREFLIGHT: &str = isolate::SESSION;
    const PROBE: &str = "--experimental-hw-probes";

    const ONE: &str = "one";
    const TWO: &str = "two";

    const CASES: &[(Backend, &[Case])] = &[(Backend::Vaapi, VAAPI), (Backend::Nvenc, NVENC)];

    /// The backend of the case this process runs.
    static BACKEND: OnceLock<Backend> = OnceLock::new();

    fn backend() -> Backend {
        *BACKEND.get().unwrap()
    }

    const NVENC: &[Case] = &[
        Case {
            name: "streams",
            fault: "",
            within: STREAM,
            devices: ONE,
            run: streams,
        },
        Case {
            name: "a_hang_costs_the_helper",
            fault: "hang@3",
            within: STREAM,
            devices: ONE,
            run: a_hang_costs_the_helper,
        },
        Case {
            name: "an_abort_costs_the_helper",
            fault: "abort@3",
            within: STREAM,
            devices: ONE,
            run: a_death_costs_the_helper,
        },
        Case {
            name: "a_crash_costs_the_helper",
            fault: "segv@3",
            within: STREAM,
            devices: ONE,
            run: a_death_costs_the_helper,
        },
        Case {
            name: "a_hang_while_opening",
            fault: "init@0",
            within: STREAM,
            devices: ONE,
            run: a_hang_while_opening,
        },
        Case {
            name: "a_hang_in_the_preflight",
            fault: "hang@1",
            within: PREFLIGHT,
            devices: ONE,
            run: a_hang_in_the_preflight,
        },
        Case {
            name: "a_crash_in_the_preflight",
            fault: "segv@1",
            within: PREFLIGHT,
            devices: ONE,
            run: a_crash_in_the_preflight,
        },
        Case {
            name: "a_hang_at_exit_costs_nothing",
            fault: "exit@0",
            within: isolate::FLAG,
            devices: ONE,
            run: a_hang_at_exit_costs_nothing,
        },
        Case {
            name: WITHOUT_HELPERS,
            fault: "",
            within: STREAM,
            devices: ONE,
            run: a_program_without_helpers_has_none,
        },
        Case {
            name: "a_device_the_probe_refused_is_left_alone",
            fault: "refuse@0",
            within: PROBE,
            devices: TWO,
            run: a_device_the_probe_refused_is_left_alone,
        },
        Case {
            name: "a_device_that_refuses_a_stream_is_passed_over",
            fault: "refuse@0",
            within: PREFLIGHT,
            devices: TWO,
            run: the_next_device_is_used,
        },
        Case {
            name: "another_gpu_than_the_probes_is_refused",
            fault: "other@0",
            within: STREAM,
            devices: ONE,
            run: || another_than_the_probes_is_refused("Another GPU"),
        },
        Case {
            name: "a_gpu_that_is_gone_is_refused",
            fault: "gone@0",
            within: STREAM,
            devices: ONE,
            run: || another_than_the_probes_is_refused("no CUDA device 0"),
        },
        Case {
            name: "nothing_opens_without_a_probe",
            fault: "",
            within: STREAM,
            devices: ONE,
            run: nothing_opens_without_a_probe,
        },
        Case {
            name: "the_first_good_device_is_used",
            fault: "",
            within: STREAM,
            devices: TWO,
            run: the_first_good_device_is_used,
        },
    ];

    const WITHOUT_HELPERS: &str = "a_program_without_helpers_has_none";

    const VAAPI: &[Case] = &[
        Case {
            name: "streams",
            fault: "",
            within: STREAM,
            devices: ONE,
            run: streams,
        },
        Case {
            name: "a_hang_costs_the_helper",
            fault: "hang@3",
            within: STREAM,
            devices: ONE,
            run: a_hang_costs_the_helper,
        },
        Case {
            name: "an_abort_costs_the_helper",
            fault: "abort@3",
            within: STREAM,
            devices: ONE,
            run: a_death_costs_the_helper,
        },
        Case {
            name: "a_crash_costs_the_helper",
            fault: "segv@3",
            within: STREAM,
            devices: ONE,
            run: a_death_costs_the_helper,
        },
        Case {
            name: "a_hang_while_opening",
            fault: "init@0",
            within: STREAM,
            devices: ONE,
            run: a_hang_while_opening,
        },
        Case {
            name: "a_hang_in_the_preflight",
            fault: "hang@1",
            within: PREFLIGHT,
            devices: ONE,
            run: a_hang_in_the_preflight,
        },
        Case {
            name: "a_grey_picture_is_noticed",
            fault: "grey@4",
            within: PREFLIGHT,
            devices: ONE,
            run: a_wrong_picture_is_noticed,
        },
        Case {
            name: "a_stale_picture_is_noticed",
            fault: "stale@6",
            within: PREFLIGHT,
            devices: ONE,
            run: a_wrong_picture_is_noticed,
        },
        Case {
            name: "a_refused_rate_change_is_noticed",
            fault: "rate@3",
            within: PREFLIGHT,
            devices: ONE,
            run: a_refused_rate_change_is_noticed,
        },
        Case {
            name: "a_device_the_probe_refused_is_left_alone",
            fault: "grey@4",
            within: PROBE,
            devices: TWO,
            run: a_device_the_probe_refused_is_left_alone,
        },
        Case {
            name: "another_driver_than_the_probes_is_refused",
            fault: "other@0",
            within: STREAM,
            devices: ONE,
            run: || another_than_the_probes_is_refused("(Another driver)"),
        },
        Case {
            name: "nothing_opens_without_a_probe",
            fault: "",
            within: STREAM,
            devices: ONE,
            run: nothing_opens_without_a_probe,
        },
        Case {
            name: WITHOUT_HELPERS,
            fault: "",
            within: STREAM,
            devices: ONE,
            run: a_program_without_helpers_has_none,
        },
        Case {
            name: "another_driver_is_left_alone",
            fault: "other@0",
            within: PREFLIGHT,
            devices: TWO,
            run: the_next_device_is_used,
        },
        Case {
            name: "a_hang_in_the_probe_costs_its_device",
            fault: "init@0",
            within: PROBE,
            devices: TWO,
            run: || costs_its_device(isolate::LATE),
        },
        Case {
            name: "a_crash_in_the_probe_costs_its_device",
            fault: "segv@1",
            within: PROBE,
            devices: TWO,
            run: || costs_its_device("signal"),
        },
        Case {
            name: "a_hang_at_exit_costs_nothing",
            fault: "exit@0",
            within: isolate::FLAG,
            devices: ONE,
            run: a_hang_at_exit_costs_nothing,
        },
        Case {
            name: "the_first_good_device_is_used",
            fault: "",
            within: STREAM,
            devices: TWO,
            run: the_first_good_device_is_used,
        },
    ];

    pub fn main() {
        if let Some(dir) = std::env::var_os(NODES) {
            encoder::render_nodes_in(dir.into());
        }
        let args: Vec<String> = std::env::args().skip(1).collect();
        match args.first().map(String::as_str) {
            Some(isolate::FLAG | encoder::HELPER_FLAG) => starfold::main(),
            Some(CASE) => {
                if args[2] != WITHOUT_HELPERS {
                    isolate::enable();
                }
                let (backend, cases) = CASES.iter().find(|(b, _)| b.name() == args[1]).unwrap();
                BACKEND.set(*backend).unwrap();
                match cases.iter().find(|c| c.name == args[2]) {
                    Some(c) => (c.run)(),
                    None => is_killed(),
                }
            }
            _ => all(&args),
        }
    }

    /// Builds the fakes and runs the cases the command line names, or all, at once.
    fn all(args: &[String]) {
        let dir =
            std::env::temp_dir().join(format!("starfold-fake-drivers-{}", std::process::id()));
        for (d, nodes) in [
            (ONE, &["renderD128"][..]),
            (TWO, &["renderD128", "renderD129"]),
        ] {
            std::fs::create_dir_all(dir.join(d)).unwrap();
            for n in nodes {
                std::fs::write(dir.join(d).join(n), "").unwrap();
            }
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_drivers");
        for (src, libs) in [
            (src.join("va.c"), ["libva.so.2", "libva-drm.so.2"]),
            (src.join("nv.c"), ["libcuda.so.1", "libnvidia-encode.so.1"]),
        ] {
            let lib = dir.join(libs[0]);
            let cc = Command::new("cc")
                .args(["-shared", "-fPIC", "-O1", "-w", "-o"])
                .args([&lib, &src])
                .status();
            assert!(cc.expect("a C compiler").success());
            std::fs::copy(&lib, dir.join(libs[1])).unwrap();
        }

        let wanted = |name: &str| {
            let mut names = args.iter().filter(|a| !a.starts_with('-')).peekable();
            names.peek().is_none() || names.any(|a| name.contains(a.as_str()))
        };
        let mut failed = Vec::new();
        let running: Vec<_> = CASES
            .iter()
            .flat_map(|(b, cases)| cases.iter().map(|c| (*b, c)))
            .map(|(b, c)| (b, c, format!("{}_{}", b.name(), c.name)))
            .filter(|(.., name)| wanted(name))
            .map(|(b, c, name)| {
                let mut cmd = case(&dir, b, c.name, c.fault, c.within, c.devices);
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                (name, cmd.spawn().unwrap())
            })
            .collect();
        const LAST: &str = "children_leave_with_the_server";
        if wanted(LAST) {
            let ok = std::panic::catch_unwind(|| children_leave_with_the_server(&dir)).is_ok();
            println!("test {LAST} ... {}", if ok { "ok" } else { "FAILED" });
            failed.extend((!ok).then(|| LAST.to_string()));
        }
        for (name, child) in running {
            let out = child.wait_with_output().unwrap();
            let ok = out.status.success();
            println!("test {name} ... {}", if ok { "ok" } else { "FAILED" });
            if !ok {
                println!("{}", String::from_utf8_lossy(&out.stderr));
                failed.push(name);
            }
        }
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(failed.is_empty(), "failed: {failed:?}");
    }

    fn case(
        dir: &Path,
        backend: Backend,
        name: &str,
        fault: &str,
        within: &str,
        devices: &str,
    ) -> Command {
        let first = match backend {
            Backend::Nvenc => "cuda:0",
            _ => "renderD128",
        };
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([CASE, backend.name(), name])
            .env(NODES, dir.join(devices))
            .env("LD_LIBRARY_PATH", dir)
            .env("FAKE_DRIVER", fault)
            .env("FAKE_DRIVER_IN", within)
            .env("FAKE_DRIVER_ON", first);
        cmd
    }

    /// Probes as the server does when it starts.
    fn registry() -> Registry {
        let probes = host_providers(true, true, true)
            .into_iter()
            .filter(|p| p.backend() == backend())
            .collect();
        Registry::probe(probes, PROBE_TIMEOUT)
    }

    /// Probes and returns the devices that can stream.
    fn probe() -> Vec<String> {
        registry()
            .eligible(Codec::H264)
            .map(|c| c.device_id.clone())
            .collect()
    }

    fn open() -> Result<Box<dyn VideoEncoder>, EncodeError> {
        probe();
        open_at(SIZE)
    }

    fn open_at((width, height): (u32, u32)) -> Result<Box<dyn VideoEncoder>, EncodeError> {
        encoder::open(&EncoderConfig {
            backend: backend(),
            codec: Codec::H264,
            width,
            height,
            fps: 30,
            threads: 1,
            rate: RateConfig::new(24.0, 4000, 30),
            best_quality: 24.0,
            preset: String::new(),
        })
    }

    fn frame(
        enc: &mut dyn VideoEncoder,
        luma: u8,
        key: bool,
    ) -> Result<Vec<AccessUnit>, EncodeError> {
        let (w, h) = (SIZE.0 as usize, SIZE.1 as usize);
        let (y, uv) = (vec![luma; w * h], vec![128; w * h / 4]);
        let f = FrameView {
            width: SIZE.0,
            height: SIZE.1,
            y: &y,
            u: &uv,
            v: &uv,
            stride_y: w,
            stride_uv: w / 2,
        };
        enc.encode(
            &f,
            EncodeOptions {
                force_keyframe: key,
                ..Default::default()
            },
        )
    }

    /// Encodes until an error: how many pictures came out, what it said and how long the
    /// failing one took.
    fn until_it_fails(enc: &mut dyn VideoEncoder) -> (usize, String, Duration) {
        for n in 0..10 {
            let t = Instant::now();
            if let Err(e) = frame(enc, 1, n == 0) {
                return (n, e.0, t.elapsed());
            }
        }
        panic!("no picture failed");
    }

    /// The processes the threads of `pid` started that are still there.
    fn children(pid: u32) -> Vec<u32> {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            return Vec::new();
        };
        tasks
            .flatten()
            .filter_map(|t| std::fs::read_to_string(t.path().join("children")).ok())
            .flat_map(|c| {
                c.split_whitespace()
                    .filter_map(|p| p.parse().ok())
                    .collect::<Vec<u32>>()
            })
            .collect()
    }

    fn assert_no_driver_here() {
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        for lib in ["libva", "libcuda", "libnvidia"] {
            assert!(!maps.contains(lib), "the server loaded {lib}");
        }
        assert_eq!(children(std::process::id()), Vec::<u32>::new());
    }

    fn off() -> Option<String> {
        let off = encoder::turned_off();
        off.into_iter()
            .find(|(b, _)| *b == backend())
            .map(|(_, why)| why)
    }

    fn streams() {
        let mut enc = open().unwrap();
        for (luma, key) in [(1, true), (2, false), (3, false), (4, true)] {
            let aus = frame(enc.as_mut(), luma, key).unwrap();
            assert_eq!(aus.len(), 1);
            assert_eq!(aus[0].keyframe, key);
            assert_eq!(aus[0].data.last(), Some(&(luma | 0x80)), "its own picture");
            assert_eq!(aus[0].config.is_some(), luma == 1);
        }
        enc.set_rate(RateConfig::new(24.0, 900_000, 30)).unwrap();
        let raised = frame(enc.as_mut(), 5, false).unwrap();
        assert!(raised[0].keyframe, "a rate above the level takes a new one");
        assert_eq!(children(std::process::id()).len(), 1);
        drop(enc);
        assert_eq!(off(), None);
        assert_no_driver_here();
    }

    fn a_hang_costs_the_helper() {
        let mut enc = open().unwrap();
        let (n, why, took) = until_it_fails(enc.as_mut());
        assert_eq!(n, 3);
        assert!(why.contains("missed its deadline (a frame)"), "{why}");
        assert!(took < Duration::from_secs(5), "{took:?}");
        assert_eq!(off(), Some(why.clone()));
        assert_eq!(frame(enc.as_mut(), 1, true).err().map(|e| e.0), Some(why));
        assert!(open().is_err(), "no helper starts after that");
        drop(enc);
        assert_no_driver_here();
    }

    /// The stream that lost its helper fails at once; one more may start, and a second
    /// death turns the backend off.
    fn a_death_costs_the_helper() {
        for death in 1..=2 {
            let mut enc = open().unwrap();
            let (n, why, took) = until_it_fails(enc.as_mut());
            assert_eq!(n, 3);
            assert!(why.contains("exited") || why.contains("closed"), "{why}");
            assert!(took < Duration::from_secs(1), "{took:?}");
            assert_eq!(off().is_some(), death == 2, "{why}");
        }
        assert!(open().is_err());
        assert_no_driver_here();
    }

    fn a_hang_while_opening() {
        let t = Instant::now();
        let why = open().err().unwrap().0;
        assert!(why.contains("missed its deadline (opening)"), "{why}");
        assert!(t.elapsed() < Duration::from_secs(15));
        assert!(off().is_some());
        assert_no_driver_here();
    }

    /// Only the first new size waits for a driver that hangs before it streams, also when
    /// two open at the same moment.
    fn a_hang_in_the_preflight() {
        probe();
        let t = Instant::now();
        std::thread::scope(|s| {
            for size in [SIZE, (800, 600)] {
                s.spawn(move || assert!(open_at(size).is_err()));
            }
        });
        assert!(t.elapsed() < PROBE_TIMEOUT * 3 / 2);
        let off = off().expect("off");
        assert!(off.contains("did not finish"), "{off}");
        let t = Instant::now();
        assert!(open_at((640, 480)).is_err());
        assert!(t.elapsed() < Duration::from_secs(1));
        assert_no_driver_here();
    }

    /// A driver that crashes before it streams is not used for that size; NVENC stays on.
    fn a_crash_in_the_preflight() {
        let why = open().err().unwrap().0;
        assert!(why.contains("signal"), "{why}");
        assert_eq!(off(), None);
        assert_no_driver_here();
    }

    /// A driver that codes something else than it was given, in units that look right, is not
    /// streamed from. VA-API stays on for other sizes.
    fn a_wrong_picture_is_noticed() {
        let why = open().err().unwrap().0;
        assert!(why.contains("doesn't show what was coded"), "{why}");
        assert_eq!(off(), None);
        assert_no_driver_here();
    }

    fn a_refused_rate_change_is_noticed() {
        let why = open().err().unwrap().0;
        assert!(why.contains("picture 4"), "{why}");
        assert_eq!(off(), None);
        assert_no_driver_here();
    }

    /// Opens a stream and checks that it comes from device `n`: NVENC's fake says so in each
    /// picture, for VA-API the helper has that device open and no other one.
    fn streams_from(n: u8) {
        let mut enc = open_at(SIZE).unwrap();
        let data = &frame(enc.as_mut(), 1, true).unwrap()[0].data;
        assert_eq!(off(), None);
        if backend() == Backend::Nvenc {
            assert_eq!(data[data.len() - 2], n | 0x80);
            return;
        }
        let node = format!("renderD{}", 128 + u32::from(n));
        let helper = children(std::process::id())[0];
        let open: Vec<_> = std::fs::read_dir(format!("/proc/{helper}/fd"))
            .unwrap()
            .filter_map(|f| std::fs::read_link(f.unwrap().path()).ok())
            .filter_map(|f| Some(f.file_name()?.to_str()?.to_string()))
            .filter(|f| f.starts_with("renderD"))
            .collect();
        assert!(
            !open.is_empty() && open.iter().all(|f| *f == node),
            "{open:?}"
        );
    }

    fn the_first_good_device_is_used() {
        assert_eq!(probe().len(), 2);
        streams_from(0);
    }

    /// The first device fails the probe, which says so for it alone, and the second streams.
    fn costs_its_device(why: &str) {
        let found = registry().diagnostics;
        let [d] = found.as_slice() else {
            panic!("{found:?}");
        };
        assert!(d.device.as_ref().unwrap().ends_with("renderD128"), "{d:?}");
        assert!(d.reason.contains(why), "{d:?}");
        streams_from(1);
    }

    /// Neither the probe nor the check before a stream waits for the driver to be unloaded.
    fn a_hang_at_exit_costs_nothing() {
        assert_eq!(probe().len(), 1);
        assert_eq!(
            frame(open_at(SIZE).unwrap().as_mut(), 1, true)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(off(), None);
    }

    /// The first device fails the probe and nothing later.
    fn a_device_the_probe_refused_is_left_alone() {
        assert_eq!(probe().len(), 1);
        streams_from(1);
    }

    /// The first device passes the probe and is refused when a stream opens.
    fn the_next_device_is_used() {
        assert_eq!(probe().len(), 2);
        streams_from(1);
    }

    /// The device is another one by the time the stream opens. It isn't tried again.
    fn another_than_the_probes_is_refused(now: &str) {
        let why = open().err().unwrap().0;
        assert!(why.contains("changed since the probe"), "{why}");
        assert!(why.contains(now), "{why}");
        let why = open_at((640, 480)).err().unwrap().0;
        assert!(why.contains("or it changed since"), "{why}");
        assert_eq!(off(), None);
        assert_no_driver_here();
    }

    fn nothing_opens_without_a_probe() {
        let why = open_at(SIZE).err().unwrap().0;
        assert!(why.contains("no device passed the"), "{why}");
        assert_no_driver_here();
    }

    /// An executable that can't be its own helper never calls the driver itself.
    fn a_program_without_helpers_has_none() {
        let why = open().err().unwrap().0;
        assert!(why.contains("helper"), "{why}");
        assert_no_driver_here();
    }

    /// A server with a child that gets stuck in the driver.
    fn is_killed() {
        until_it_fails(open().unwrap().as_mut());
    }

    /// Killing the server takes the child with it that is stuck in the driver: one that probes,
    /// one that tries a session out or a stream's helper.
    fn children_leave_with_the_server(dir: &Path) {
        for (n, within) in [(0, PROBE), (0, PREFLIGHT), (3, STREAM)] {
            let hung = dir.join(format!("hung{within}"));
            let fault = format!("hang@{n}");
            let mut server = case(dir, Backend::Vaapi, "is_killed", &fault, within, ONE)
                .env("FAKE_DRIVER_HUNG", &hung)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let child = || -> Option<u32> {
                let id = std::fs::read_to_string(&hung).ok()?;
                id.strip_suffix('\n')?.parse().ok()
            };
            let within_secs = |secs, done: &dyn Fn() -> bool| {
                let end = Instant::now() + Duration::from_secs(secs);
                while !done() && Instant::now() < end {
                    std::thread::sleep(Duration::from_millis(5));
                }
                done()
            };
            let stuck = within_secs(30, &|| child().is_some());
            let gone = || {
                std::fs::read_to_string(format!("/proc/{}/stat", child().unwrap_or(0)))
                    .map_or(true, |s| s.contains(") Z "))
            };
            let alive = stuck && !gone();
            server.kill().unwrap();
            server.wait().unwrap();
            assert!(alive, "{within}: no child was stuck in the driver");
            let left = within_secs(5, &gone);
            assert!(left, "{within}: child {:?} outlived the server", child());
        }
    }
}
