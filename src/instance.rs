//! One running copy. Two copies would both hear the shortcut, so every dictation would be
//! recorded and pasted twice. The first copy owns a local socket (a named pipe on Windows, an
//! abstract socket on Linux), and a later launch only connects to it, which asks the first copy
//! to open its window.

use std::io;
use std::thread;

use interprocess::local_socket::prelude::*;
use interprocess::local_socket::{GenericNamespaced, Listener, ListenerOptions, Stream};

const NAME: &str = "stt-typer.instance";

/// Claims the name for this copy. When another copy already holds it, tells that copy to open
/// its window and returns `None`, and this copy should exit.
pub fn claim() -> io::Result<Option<Listener>> {
    let name = || NAME.to_ns_name::<GenericNamespaced>();
    match ListenerOptions::new().name(name()?).create_sync() {
        Ok(listener) => Ok(Some(listener)),
        Err(err) => match Stream::connect(name()?) {
            Ok(_) => Ok(None),
            Err(_) => Err(err),
        },
    }
}

/// Calls `on_launch` each time another copy is started, until the app exits.
pub fn watch(listener: Listener, on_launch: impl Fn() + Send + 'static) {
    thread::Builder::new()
        .name("instance".into())
        .spawn(move || {
            for conn in listener.incoming() {
                match conn {
                    Ok(_) => {
                        tracing::debug!("second instance requested app window");
                        on_launch();
                    }
                    Err(err) => {
                        tracing::error!(error = %err, "single-instance listener failed");
                        break;
                    }
                }
            }
        })
        .expect("spawn instance thread");
}
