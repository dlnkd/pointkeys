//! Single instance + `--toggle/--show/--hide` over a Unix socket.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use smithay_client_toolkit::reexports::calloop::channel::Sender;

use crate::Msg;

fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).unwrap_or_else(std::env::temp_dir).join("pointkeys.sock")
}

/// Send a command to the running instance. Ok(false) if none is running.
pub fn send(command: &str) -> std::io::Result<bool> {
    match UnixStream::connect(socket_path()) {
        Ok(mut stream) => {
            stream.write_all(command.as_bytes())?;
            stream.write_all(b"\n")?;
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// Whether an instance is running: its socket accepts connections.
pub fn running() -> bool {
    UnixStream::connect(socket_path()).is_ok()
}

/// Ask a running instance to quit and wait (up to `timeout`) until it has:
/// its socket stops accepting connections when the process is gone.
pub fn quit_and_wait(timeout: Duration) {
    if !matches!(send("quit"), Ok(true)) {
        return;
    }
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline && UnixStream::connect(socket_path()).is_ok() {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Listen for commands on a background thread. If another instance is
/// already listening, its socket is left alone and commands go to it.
pub fn listen(tx: Sender<Msg>) {
    let path = socket_path();
    if UnixStream::connect(&path).is_ok() {
        eprintln!("pointkeys: another instance is listening on {}", path.display());
        return;
    }
    // Left behind by an instance that has exited.
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("pointkeys: could not listen on {}: {err}", path.display());
            return;
        }
    };
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut line = String::new();
            if BufReader::new(stream).read_line(&mut line).is_err() {
                continue;
            }
            let msg = match line.trim() {
                "toggle" => Msg::Toggle,
                "show" => Msg::Show,
                "hide" => Msg::Hide,
                "quit" => Msg::Quit,
                _ => continue,
            };
            if tx.send(msg).is_err() {
                break;
            }
        }
    });
}
