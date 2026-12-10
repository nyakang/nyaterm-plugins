//! Entry point: wire stdin to a UI thread that owns the webview.
//!
//! WebView2 objects are apartment-bound, so everything
//! that touches the controller — commands and callbacks alike — has to happen on
//! one thread that also pumps messages. A separate thread reads stdin, while
//! the main thread waits for the UI to finish and exits the process. A fatal UI
//! failure can therefore exit even while the parent keeps its command pipe open.

#[cfg(any(windows, target_os = "linux", test))]
mod accelerator;
mod args;
#[cfg(any(windows, target_os = "linux", test))]
mod certificate;
#[cfg(any(windows, target_os = "linux", test))]
mod credentials;
mod emitter;
#[cfg(windows)]
mod host;
#[cfg(target_os = "linux")]
mod linux_host;
#[cfg(any(windows, test))]
mod suspension;
#[cfg(windows)]
mod view;
#[cfg(windows)]
mod window;

fn main() {
    #[cfg(target_os = "linux")]
    if std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsString::from("--check-runtime")])
    {
        use glib::prelude::ObjectExt;
        if gtk::init().is_err()
            || !gdk::Display::default().is_some_and(|display| display.is::<gdkx11::X11Display>())
        {
            std::process::exit(3);
        }
        println!(
            "nyaterm-browser-ipc={}",
            nyaterm_native_protocol::browser::PROTOCOL_VERSION
        );
        return;
    }
    std::panic::set_hook(Box::new(|_| {}));
    let code = match args::Args::parse(std::env::args_os().skip(1)) {
        Ok(args) => std::panic::catch_unwind(|| run(args)).unwrap_or_else(|_| {
            emitter::Emitter::new().send(nyaterm_native_protocol::browser::BrowserEvent::Fatal {
                code: "panic".into(),
                message: "Browser helper panicked".into(),
            });
            4
        }),
        Err(message) => {
            eprintln!("nyaterm-browser-helper: {message}");
            2
        }
    };
    std::process::exit(code);
}

#[cfg(windows)]
fn run(args: args::Args) -> i32 {
    host::run(args)
}

#[cfg(target_os = "linux")]
fn run(args: args::Args) -> i32 {
    linux_host::run(args)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn run(_args: args::Args) -> i32 {
    // The policy layer already degrades `embedded` to the system browser on
    // these platforms; this exists so the workspace still builds and so a
    // mistaken direct launch explains itself.
    eprintln!(
        "nyaterm-browser-helper: this build has no webview host; open the connection in the system browser"
    );
    3
}
