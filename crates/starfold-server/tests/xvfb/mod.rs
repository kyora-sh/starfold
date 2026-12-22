use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;

pub fn prepare() {
    let dir = Path::new("/tmp/.X11-unix");
    if dir.is_dir() {
        return;
    }
    let result = fs::DirBuilder::new()
        .mode(0o1777)
        .create(dir)
        .and_then(|()| fs::set_permissions(dir, fs::Permissions::from_mode(0o1777)));
    if let Err(e) = result {
        if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() {
            return;
        }
        panic!("Xvfb needs /tmp/.X11-unix ({e}). Run sudo mkdir -m 1777 /tmp/.X11-unix.");
    }
}
