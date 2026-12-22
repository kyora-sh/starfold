use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

fn ensure_dir(dir: &Path) {
    if dir.is_dir() {
        return;
    }
    let result = fs::DirBuilder::new()
        .mode(0o1777)
        .create(dir)
        .and_then(|()| fs::set_permissions(dir, fs::Permissions::from_mode(0o1777)));
    if let Err(e) = result {
        if e.kind() == ErrorKind::AlreadyExists && dir.is_dir() {
            return;
        }
        panic!("Xvfb needs /tmp/.X11-unix ({e}). Run sudo mkdir -m 1777 /tmp/.X11-unix.");
    }
}

pub fn prepare() {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = Path::new("/tmp/.X11-unix");
    ensure_dir(dir);
    let probe = dir.join(format!(".starfold-probe-{}", std::process::id()));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut created = false;
    let mut check = || {
        if !created {
            fs::File::create_new(&probe)?;
            created = true;
        }
        fs::remove_file(&probe)
    };
    while let Err(e) = check() {
        if e.kind() != ErrorKind::PermissionDenied {
            panic!("cannot probe /tmp/.X11-unix: {e}");
        }
        if Instant::now() >= deadline {
            panic!("Xvfb needs a writable /tmp/.X11-unix (mode 1777): run sudo chmod 1777 /tmp/.X11-unix.");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
