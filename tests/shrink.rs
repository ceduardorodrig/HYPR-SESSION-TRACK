//! End-to-end: the real binary against a fake compositor, for both event paths.

use std::env;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const APPS: [&str; 5] = ["stt.a", "stt.b", "stt.c", "stt.d", "stt.e"];

struct Harness {
    root: PathBuf,
    child: Child,
    feed: Box<dyn Write>,
    hyprland: bool,
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn script(path: &Path, body: &str) -> io::Result<()> {
    fs::write(path, format!("#!/bin/sh\n{body}\n"))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
}

fn accept(listener: &UnixListener) -> io::Result<UnixStream> {
    listener.set_nonblocking(true)?;
    let limit = Instant::now() + Duration::from_secs(8);
    loop {
        match listener.accept() {
            Ok((stream, _)) => return Ok(stream),
            Err(err) if Instant::now() > limit => return Err(err),
            Err(_) => thread::sleep(Duration::from_millis(20)),
        }
    }
}

impl Harness {
    fn start(tag: &str, hyprland: bool, config: &str) -> io::Result<Self> {
        let root = env::temp_dir().join(format!("stt-{}-{tag}", std::process::id()));
        fs::create_dir_all(&root)?;
        let fifo = root.join("events");
        Command::new("mkfifo").arg(&fifo).status()?;
        script(
            &root.join("umbriel"),
            &format!(
                "case \"$1\" in subscribe) exec cat '{}';; *) echo '[]';; esac",
                fifo.display()
            ),
        )?;
        script(&root.join("hyprctl"), "exit 0")?;
        fs::write(root.join("config.conf"), config)?;
        let socket = root.join("s.sock");
        let listener = UnixListener::bind(&socket)?;
        let path = format!(
            "{}:{}",
            root.display(),
            env::var("PATH").unwrap_or_default()
        );
        let child = Command::new(env!("CARGO_BIN_EXE_session-track"))
            .args([
                "--compositor",
                if hyprland { "hyprland" } else { "umbriel" },
            ])
            .arg("--socket")
            .arg(&socket)
            .arg("--out")
            .arg(root.join("saved.json"))
            .arg("--config")
            .arg(root.join("config.conf"))
            .env("PATH", path)
            .env("HOME", &root)
            .env("XDG_CONFIG_HOME", &root)
            .stderr(Stdio::null())
            .spawn()?;
        // Neither side may block forever if the binary under test exits early.
        let feed: Box<dyn Write> = if hyprland {
            Box::new(accept(&listener)?)
        } else {
            let both_ends = fs::OpenOptions::new().read(true).write(true).open(&fifo)?;
            Box::new(both_ends)
        };
        Ok(Self {
            root,
            child,
            feed,
            hyprland,
        })
    }

    /// Moves the fake compositor from `before` open windows to `after`.
    fn step(&mut self, before: &[&str], after: &[&str]) -> io::Result<()> {
        let mut out = String::new();
        if self.hyprland {
            for app in before.iter().filter(|app| !after.contains(app)) {
                out.push_str(&format!("closewindow>>{app}\n"));
            }
            for app in after.iter().filter(|app| !before.contains(app)) {
                out.push_str(&format!("openwindow>>{app},1,{app},t\n"));
            }
        } else {
            let windows: Vec<String> = after
                .iter()
                .map(|app| format!(r#"{{"id":"{app}","app_id":"{app}","workspace":"1","pid":0}}"#))
                .collect();
            out = format!(
                "{{\"event\":\"windows\",\"data\":[{}]}}\n",
                windows.join(",")
            );
        }
        self.feed.write_all(out.as_bytes())?;
        self.feed.flush()?;
        thread::sleep(Duration::from_millis(150));
        Ok(())
    }

    fn file(&self, name: &str) -> String {
        fs::read_to_string(self.root.join(name)).unwrap_or_default()
    }

    fn saved(&self) -> Vec<&'static str> {
        let text = self.file("saved.json");
        APPS.iter()
            .copied()
            .filter(|app| text.contains(&format!("\"class\": \"{app}\"")))
            .collect()
    }

    fn wait_for(&self, want: &[&str]) -> Vec<&'static str> {
        let limit = Instant::now() + Duration::from_secs(8);
        while self.saved() != want && Instant::now() < limit {
            thread::sleep(Duration::from_millis(50));
        }
        self.saved()
    }

    fn open_all(&mut self) -> io::Result<()> {
        for count in 1..=APPS.len() {
            self.step(&APPS[..count - 1], &APPS[..count])?;
        }
        assert_eq!(self.wait_for(&APPS), APPS, "growth must be immediate");
        Ok(())
    }

    /// 5 -> 4 -> 1 -> 0, the sequence of a reboot.
    fn close_cascade(&mut self) -> io::Result<()> {
        self.step(&APPS, &APPS[..4])?;
        self.step(&APPS[..4], &APPS[..1])?;
        self.step(&APPS[..1], &[])
    }

    fn signal(&mut self, name: &str) -> io::Result<()> {
        Command::new("kill")
            .args([name, &self.child.id().to_string()])
            .status()?;
        self.child.wait()?;
        Ok(())
    }
}

fn terminated_during_cascade(tag: &str, hyprland: bool, signal: &str) -> io::Result<()> {
    let mut h = Harness::start(tag, hyprland, "")?;
    h.open_all()?;
    let prev = h.file("saved.json.prev");
    h.close_cascade()?;
    h.signal(signal)?;
    assert_eq!(h.saved(), APPS);
    assert_eq!(h.file("saved.json.prev"), prev, ".prev must be untouched");
    Ok(())
}

#[test]
fn umbriel_sigterm_during_close_cascade_keeps_all() -> io::Result<()> {
    terminated_during_cascade("uterm", false, "-TERM")
}

#[test]
fn hyprland_sigterm_during_close_cascade_keeps_all() -> io::Result<()> {
    terminated_during_cascade("hterm", true, "-TERM")
}

#[test]
fn umbriel_sigint_during_close_cascade_keeps_all() -> io::Result<()> {
    terminated_during_cascade("uint", false, "-INT")
}

fn compositor_lost(tag: &str, hyprland: bool) -> io::Result<()> {
    let mut h = Harness::start(tag, hyprland, "")?;
    h.open_all()?;
    h.close_cascade()?;
    h.feed = Box::new(io::sink());
    assert!(!h.child.wait()?.success());
    assert_eq!(h.saved(), APPS);
    Ok(())
}

#[test]
fn umbriel_compositor_loss_discards_pending_shrink() -> io::Result<()> {
    compositor_lost("ulost", false)
}

#[test]
fn hyprland_compositor_loss_discards_pending_shrink() -> io::Result<()> {
    compositor_lost("hlost", true)
}

fn close_survives_delay(tag: &str, hyprland: bool) -> io::Result<()> {
    let config = if tag.ends_with("short") {
        "shrink_delay_secs = 1\n"
    } else {
        ""
    };
    let mut h = Harness::start(tag, hyprland, config)?;
    h.open_all()?;
    h.step(&APPS, &APPS[..4])?;
    assert_eq!(h.saved(), APPS, "a close must not be written at once");
    assert_eq!(h.wait_for(&APPS[..4]), APPS[..4]);
    Ok(())
}

#[test]
fn umbriel_legit_close_is_written_after_delay() -> io::Result<()> {
    close_survives_delay("ushort", false)
}

#[test]
fn hyprland_legit_close_is_written_after_delay() -> io::Result<()> {
    close_survives_delay("hshort", true)
}

#[test]
fn umbriel_mixed_change_adds_at_once_and_keeps_vanished() -> io::Result<()> {
    let mut h = Harness::start("mixed", false, "")?;
    h.step(&[], &APPS[..4])?;
    h.step(&APPS[..4], &["stt.a", "stt.e"])?;
    assert_eq!(h.wait_for(&APPS), APPS);
    h.signal("-TERM")?;
    assert_eq!(h.saved(), APPS);
    Ok(())
}
