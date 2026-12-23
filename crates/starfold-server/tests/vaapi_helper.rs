//! VA-API streams from a helper process, with a libva of our own (`fake_va/va.c`) that hangs,
//! aborts or crashes on cue: what a driver does wrong costs the helper, never the server.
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
    use starfold::encoder::isolate;
    use starfold::encoder::{
        self, AccessUnit, Backend, Codec, EncodeError, EncodeOptions, EncoderConfig, FrameView,
        RateConfig, VideoEncoder,
    };
    use std::io::{BufRead, BufReader};
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    const CASE: &str = "--case";
    const NODES: &str = "FAKE_VA_NODES";
    const SIZE: (u32, u32) = (320, 240);

    /// `fault` is what goes wrong in the processes with `within` on their command line.
    struct Case {
        name: &'static str,
        fault: &'static str,
        within: &'static str,
        run: fn(),
    }

    const STREAM: &str = encoder::HELPER_FLAG;
    const PREFLIGHT: &str = isolate::FLAG;

    const CASES: &[Case] = &[
        Case {
            name: "streams",
            fault: "",
            within: STREAM,
            run: streams,
        },
        Case {
            name: "a_hang_costs_the_helper",
            fault: "hang@3",
            within: STREAM,
            run: a_hang_costs_the_helper,
        },
        Case {
            name: "an_abort_costs_the_helper",
            fault: "abort@3",
            within: STREAM,
            run: a_death_costs_the_helper,
        },
        Case {
            name: "a_crash_costs_the_helper",
            fault: "segv@3",
            within: STREAM,
            run: a_death_costs_the_helper,
        },
        Case {
            name: "a_hang_while_opening",
            fault: "init@0",
            within: STREAM,
            run: a_hang_while_opening,
        },
        Case {
            name: "a_hang_in_the_preflight",
            fault: "hang@1",
            within: PREFLIGHT,
            run: a_hang_in_the_preflight,
        },
        Case {
            name: "a_grey_picture_is_noticed",
            fault: "grey@4",
            within: PREFLIGHT,
            run: a_wrong_picture_is_noticed,
        },
        Case {
            name: "a_stale_picture_is_noticed",
            fault: "stale@6",
            within: PREFLIGHT,
            run: a_wrong_picture_is_noticed,
        },
        Case {
            name: "a_refused_rate_change_is_noticed",
            fault: "rate@3",
            within: PREFLIGHT,
            run: a_refused_rate_change_is_noticed,
        },
        Case {
            name: "a_program_without_helpers_has_no_vaapi",
            fault: "",
            within: STREAM,
            run: a_program_without_helpers_has_no_vaapi,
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
                if args[1] != "a_program_without_helpers_has_no_vaapi" {
                    isolate::enable();
                }
                match CASES.iter().find(|c| c.name == args[1]) {
                    Some(c) => (c.run)(),
                    None => is_killed(),
                }
            }
            _ => all(&args),
        }
    }

    /// Builds the fake and runs the cases the command line names, or all, at once.
    fn all(args: &[String]) {
        let dir = std::env::temp_dir().join(format!("starfold-fake-va-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("dri")).unwrap();
        std::fs::write(dir.join("dri/renderD128"), "").unwrap();
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake_va/va.c");
        let lib = dir.join("libva.so.2");
        let cc = Command::new("cc")
            .args(["-shared", "-fPIC", "-O1", "-w", "-o"])
            .args([&lib, &src])
            .status();
        assert!(cc.expect("a C compiler").success());
        std::fs::copy(&lib, dir.join("libva-drm.so.2")).unwrap();

        let wanted = |name: &str| {
            let mut names = args.iter().filter(|a| !a.starts_with('-')).peekable();
            names.peek().is_none() || names.any(|a| name.contains(a.as_str()))
        };
        let mut failed = Vec::new();
        let running: Vec<_> = CASES
            .iter()
            .filter(|c| wanted(c.name))
            .map(|c| {
                let mut cmd = case(&dir, c.name, c.fault, c.within);
                cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
                (c.name, cmd.spawn().unwrap())
            })
            .collect();
        const LAST: &str = "the_helper_leaves_with_the_server";
        if wanted(LAST) {
            let ok = std::panic::catch_unwind(|| the_helper_leaves_with_the_server(&dir)).is_ok();
            println!("test {LAST} ... {}", if ok { "ok" } else { "FAILED" });
            failed.extend((!ok).then_some(LAST));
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

    fn case(dir: &Path, name: &str, fault: &str, within: &str) -> Command {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([CASE, name])
            .env(NODES, dir.join("dri"))
            .env("LD_LIBRARY_PATH", dir)
            .env("FAKE_VA", fault)
            .env("FAKE_VA_IN", within);
        cmd
    }

    fn open() -> Result<Box<dyn VideoEncoder>, EncodeError> {
        open_at(SIZE)
    }

    fn open_at((width, height): (u32, u32)) -> Result<Box<dyn VideoEncoder>, EncodeError> {
        encoder::open(&EncoderConfig {
            backend: Backend::Vaapi,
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
        assert!(!maps.contains("libva"), "the server loaded libva");
        assert_eq!(children(std::process::id()), Vec::<u32>::new());
    }

    fn off() -> Option<String> {
        let off = encoder::turned_off();
        off.into_iter()
            .find(|(b, _)| *b == Backend::Vaapi)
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
    /// death turns VA-API off.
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

    /// Only the first new size waits for a driver that hangs before it streams.
    fn a_hang_in_the_preflight() {
        assert!(open().is_err());
        let off = off().expect("off");
        assert!(off.contains("did not finish"), "{off}");
        let t = Instant::now();
        assert!(open_at((640, 480)).is_err());
        assert!(t.elapsed() < Duration::from_secs(1));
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

    /// An executable that can't be its own helper never calls the driver itself.
    fn a_program_without_helpers_has_no_vaapi() {
        let why = open().err().unwrap().0;
        assert!(why.contains("helper"), "{why}");
        assert_no_driver_here();
    }

    /// A server whose helper is stuck in the driver; it says so and waits to be killed.
    fn is_killed() {
        let mut enc = open().unwrap();
        for n in 0..3 {
            frame(enc.as_mut(), 1, n == 0).unwrap();
        }
        println!("{}", children(std::process::id())[0]);
        let _ = frame(enc.as_mut(), 1, false);
    }

    /// Killing the server takes a helper with it that is stuck in the driver.
    fn the_helper_leaves_with_the_server(dir: &Path) {
        let hung = dir.join("hung");
        let mut server = case(dir, "is_killed", "hang@3", STREAM)
            .env("FAKE_VA_HUNG", &hung)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(server.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let helper: u32 = line.trim().parse().unwrap();
        let within = |secs, done: &dyn Fn() -> bool| {
            let end = Instant::now() + Duration::from_secs(secs);
            while !done() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            done()
        };
        let gone = || {
            std::fs::read_to_string(format!("/proc/{helper}/stat"))
                .map_or(true, |s| s.contains(") Z "))
        };
        let stuck = within(5, &|| hung.exists()) && !gone();
        server.kill().unwrap();
        server.wait().unwrap();
        assert!(stuck, "the helper was not in the driver");
        assert!(within(5, &gone), "helper {helper} outlived the server");
    }
}
