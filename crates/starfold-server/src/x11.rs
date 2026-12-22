use std::path::Path;
use x11rb::rust_connection::RustConnection;

pub fn connect(display: Option<&str>) -> Result<(RustConnection, usize), String> {
    RustConnection::connect(display).map_err(|e| {
        let env = std::env::var("DISPLAY").ok();
        let hint = display
            .or(env.as_deref())
            .and_then(|d| missing_socket_hint(d, |path| path.try_exists().unwrap_or(true)));
        match hint {
            Some(hint) => format!("{e}. {hint}"),
            None => e.to_string(),
        }
    })
}

fn missing_socket_hint(display: &str, exists: impl Fn(&Path) -> bool) -> Option<String> {
    let ("" | "unix", rest) = display.split_once(':')? else {
        return None;
    };
    if !rest.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
        return None;
    }
    let (number, screen) = rest.split_once('.').unwrap_or((rest, "0"));
    let n = number.parse::<u16>().ok()?;
    screen.parse::<u16>().ok()?;
    let socket = format!("/tmp/.X11-unix/X{n}");
    if exists(Path::new(&socket)) {
        return None;
    }
    Some(format!(
        "{socket} does not exist: starfold connects only through that socket file, not the \
         abstract socket an X server falls back to when it can't create that file. Make \
         /tmp/.X11-unix a directory with mode 1777 (sudo mkdir -p -m 1777 /tmp/.X11-unix && \
         sudo chmod 1777 /tmp/.X11-unix) and restart the X server."
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_local_socket() {
        for (display, n) in [(":1", 1), (":1.0", 1), ("unix:2", 2), ("unix:2.3", 2)] {
            let socket = format!("/tmp/.X11-unix/X{n}");
            let hint = missing_socket_hint(display, |_| false).unwrap();
            assert!(hint.contains(&socket));
            assert!(hint.contains("1777"));
            let present = missing_socket_hint(display, |p| p == Path::new(&socket));
            assert_eq!(present, None);
        }
    }

    #[test]
    fn other_displays() {
        for display in [
            "host:0",
            "localhost:10.0",
            "tcp/host:0",
            "/some/path:0",
            "",
            ":",
            ":1.",
            ":1.0.0",
            ":1.bad",
            "unix:+1",
        ] {
            assert_eq!(missing_socket_hint(display, |_| false), None, "{display}");
        }
    }
}
