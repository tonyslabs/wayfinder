//! An X server of a test's own (Xvfb, with picom when a compositor is asked for), so the
//! user's desktop is never touched.

use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, WindowClass};

use super::desktop::X;
use crate::uia::Rect;

/// A test that cannot run says so; in CI it fails instead.
pub(super) fn missing(program: &str) {
    assert!(
        std::env::var_os("CI").is_none(),
        "{program} is not installed, and CI must run this test"
    );
    eprintln!("{program} is not installed: not tested");
}

pub(super) struct Server {
    pub display: String,
    compositor: Option<Child>,
    server: Child,
}

impl Drop for Server {
    fn drop(&mut self) {
        for child in self.compositor.iter_mut().chain([&mut self.server]) {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Server {
    /// `None`, said on the terminal, when Xvfb is not installed.
    pub fn plain() -> Option<Self> {
        let spawned = Command::new("Xvfb")
            .args(["-displayfd", "1", "-screen", "0", "800x600x24"])
            .args(["-nolisten", "tcp"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = spawned else {
            missing("Xvfb");
            return None;
        };
        let out = child.stdout.take()?;
        let mut server = Self {
            display: String::new(),
            compositor: None,
            server: child,
        };
        let mut number = String::new();
        BufReader::new(out).read_line(&mut number).ok()?;
        server.display = format!(":{}", number.trim().parse::<u32>().ok()?);
        Some(server)
    }

    /// With picom running on it; `None` when either is not installed.
    pub fn composited() -> Option<Self> {
        let mut server = Self::plain()?;
        let spawned = Command::new("picom")
            .args(["--config", "/dev/null", "--backend", "xrender"])
            .env("DISPLAY", &server.display)
            // Away from the user's D-Bus session.
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(child) = spawned else {
            missing("picom");
            return None;
        };
        server.compositor = Some(child);
        let x = server.x();
        let started = Instant::now();
        while !x.composited() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "picom did not start"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        Some(server)
    }

    pub fn kill_compositor(&mut self) {
        if let Some(mut child) = self.compositor.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    pub fn x(&self) -> X {
        X::connect(Some(&self.display)).unwrap()
    }

    /// Lets the server and the compositor take in what was asked.
    pub fn settle(&self, x: &X) {
        x.conn.get_input_focus().unwrap().reply().unwrap();
        std::thread::sleep(Duration::from_millis(400));
    }
}

/// A mapped window of one colour.
pub(super) fn window(x: &X, at: Rect, colour: u32, override_redirect: bool) -> u32 {
    let id = x.conn.generate_id().unwrap();
    x.conn
        .create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            id,
            x.root,
            at.left as i16,
            at.top as i16,
            at.width() as u16,
            at.height() as u16,
            0,
            WindowClass::INPUT_OUTPUT,
            x11rb::COPY_FROM_PARENT,
            &CreateWindowAux::new()
                .background_pixel(colour)
                .override_redirect(u32::from(override_redirect)),
        )
        .unwrap();
    x.conn.map_window(id).unwrap().check().unwrap();
    id
}
