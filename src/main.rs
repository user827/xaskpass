#![warn(clippy::all, clippy::pedantic)]
#![allow(clippy::used_underscore_binding)]
#![allow(clippy::non_ascii_literal)]
#![allow(clippy::cast_sign_loss, clippy::cast_possible_truncation)]
#![allow(clippy::option_if_let_else)]

use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::path::PathBuf;

use clap::{crate_name, Args, Command, FromArgMatches as _, Parser};
use log::{debug, error, info};
use tokio::signal::unix::{signal, SignalKind};
use tokio::time::Instant;

mod backend;
mod charset;
mod config;
mod dialog;
mod errors;
mod keyboard;
mod secret;
#[cfg(feature = "wayland")]
mod wayland;
#[cfg(feature = "x11")]
mod x11;

#[cfg(not(any(feature = "x11", feature = "wayland")))]
compile_error!("there is nothing to show the dialog with: enable the feature x11 or wayland");

use dialog::{Answer, Prompt};
use errors::{Context as _, Result};

/// The class of the window with X.
#[cfg(feature = "x11")]
pub const CLASS: &str = "SshAskpass";
pub const NAME: &str = crate_name!();

/// The name of the host the dialog runs on.
fn hostname() -> OsString {
    std::env::var_os("HOSTNAME").unwrap_or_else(gethostname::gethostname)
}

/// The title of the window of the dialog. Without one in the configuration it tells who asks:
/// the name and the id of the parent process.
fn window_title(title: Option<String>, show_hostname: bool, hostname: &OsStr) -> String {
    let mut title = if let Some(t) = title {
        t
    } else {
        let ppid = std::os::unix::process::parent_id();
        let name = i32::try_from(ppid).ok().and_then(|pid| {
            procfs::process::Process::new(pid)
                .ok()
                .and_then(|p| p.status().ok().map(|s| s.name))
        });
        format!("{}[{ppid}]", name.as_deref().unwrap_or(""))
    };
    if show_hostname {
        title.push('@');
        title.push_str(&hostname.to_string_lossy());
    }
    title
}

/// Tells if the environment has the variable and it is not empty.
#[cfg(feature = "wayland")]
fn env_is_set(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

/// Shows the dialog with what the configuration and the environment tell to use. `None` tells
/// the dialog was cancelled.
#[cfg_attr(
    not(all(feature = "x11", feature = "wayland")),
    allow(clippy::unused_async)
)]
async fn run_dialog(
    config: config::Config,
    opts: Opts,
    prompt: Prompt,
    startup_time: Instant,
) -> Result<Option<Answer>> {
    use config::WindowSystem;

    #[cfg(feature = "wayland")]
    {
        let wanted = match config.window_system {
            WindowSystem::Wayland => true,
            WindowSystem::X11 => false,
            WindowSystem::Auto => {
                // Without X there is nothing else to try.
                cfg!(not(feature = "x11"))
                    || env_is_set("WAYLAND_DISPLAY")
                    || env_is_set("WAYLAND_SOCKET")
            }
        };
        if wanted {
            match wayland::connect() {
                Ok(conn) => return wayland::run(conn, config, opts, prompt, startup_time).await,
                // The compositor the environment tells about can be gone while its X server
                // or another one is there.
                Err(err)
                    if cfg!(feature = "x11")
                        && config.window_system == WindowSystem::Auto
                        && env_is_set("DISPLAY") =>
                {
                    debug!("{err}: trying X11");
                }
                Err(err) => return Err(err),
            }
        }
    }
    #[cfg(not(feature = "wayland"))]
    if config.window_system == WindowSystem::Wayland {
        bail!("window_system is Wayland but this xaskpass is built without it");
    }

    #[cfg(feature = "x11")]
    return x11::run(config, opts, prompt, startup_time).await;
    #[cfg(not(feature = "x11"))]
    bail!("window_system is X11 but this xaskpass is built without it");
}

#[derive(Parser)]
#[command(
    version = env!("XASKPASS_BUILD_FULL_VERSION"),
    about,
    )]
struct Opts {
    #[arg(long, default_value = NAME)]
    /// The instance name
    name: String,

    #[arg(short, long)]
    /// Quiet; silence all logging, no matter the value of verbosity.
    quiet: bool,

    #[arg(short, long, action = clap::ArgAction::Count)]
    /// Increases the level of verbosity (the max level is -vv)
    verbose: u8,

    #[arg(short, long)]
    /// Configuration file path [default: see below]
    config: Option<PathBuf>,

    #[arg(short, long)]
    /// Include additional and sensitive information in logs.
    debug: bool,

    /// Label in the dialog.
    label: Option<OsString>,

    /// Output default config to stdout.
    #[arg(long)]
    gen_config: bool,
}

fn run() -> i32 {
    let startup_time = Instant::now();

    let cfg_loader = config::Loader::new();
    // The home directory is not always known, for example when the user has no entry in passwd
    // and HOME is not set. Then only the system directories are searched.
    let config_files: Vec<String> = cfg_loader
        .xdg_dirs
        .get_config_home()
        .into_iter()
        .chain(cfg_loader.xdg_dirs.get_config_dirs())
        .map(|dir| dir.join(format!("{NAME}.toml")).display().to_string())
        .collect();
    let mut help = format!(
        "CONFIGURATION FILE:\n    defaults: {}",
        config_files.join(",\n              ")
    );
    write!(
        help,
        "\n\nENVIRONMENT:\n    {}: 'confirm' to ask only yes or no,\n    {:width$}  'none' to only show the label",
        Prompt::ENV,
        "",
        width = Prompt::ENV.len(),
    )
    .expect("write");
    let app = Command::new(NAME).after_help(help);
    let app = Opts::augment_args(app);
    let opts = Opts::from_arg_matches(&app.get_matches()).expect("from_arg_matches");

    let mut log = stderrlog::new();
    log.quiet(opts.quiet)
        .verbosity(usize::from(opts.verbose) + 2);
    if opts.debug {
        log.timestamp(stderrlog::Timestamp::Millisecond)
            .show_module_names(true);
    }
    log.init().unwrap();
    debug!(
        "{} {} is starting",
        opts.name,
        env!("XASKPASS_BUILD_FULL_VERSION")
    );

    match run_logged(&cfg_loader, opts, startup_time) {
        Ok(ret) => ret,
        Err(err) => {
            error!("{err}");
            2
        }
    }
}

fn run_logged(cfg_loader: &config::Loader, opts: Opts, startup_time: Instant) -> Result<i32> {
    // A core dump would write the passphrase on the disk, and an abort by a panic makes one.
    // This also keeps the other processes of the user from reading the memory.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0) } != 0 {
        debug!(
            "could not disable core dumps: {}",
            std::io::Error::last_os_error()
        );
    }

    if opts.gen_config {
        let cfg = config::Config::default();
        config::Loader::print(&cfg)?;
        return Ok(0);
    }

    debug!("load config");
    let config = if let Some(ref path) = opts.config {
        config::Loader::load_path(path)?
    } else {
        cfg_loader.load()?
    };
    debug!("config loaded");

    //let locale_os = dialog::getlocale().context("getlocale")?;
    //debug!("string locale: {}", locale_os.to_string_lossy());
    dialog::set_locale_from_env();

    let prompt = Prompt::from_hint(std::env::var_os(Prompt::ENV).as_deref());
    debug!("prompt: {prompt:?}");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_io()
        .enable_time()
        .build()
        .expect("tokio runtime build failed");

    // bind the return value to prevent it from being dropped
    let _runtime_guard = runtime.enter();
    // Initialize signals soon so objects are dropped properly when a signal is received.
    let mut sigint = signal(SignalKind::interrupt()).unwrap();
    let mut sighup = signal(SignalKind::hangup()).unwrap();
    let mut sigterm = signal(SignalKind::terminate()).unwrap();

    let mut mainret = 1;
    runtime.block_on(async {
        tokio::select! {
            _ = sigint.recv() => {
                info!("got sigint");
            }
            _ = sighup.recv() => {
                info!("got sighup");
            }
            _ = sigterm.recv() => {
                if prompt == Prompt::Notify {
                    // This is how the one who shows a notification takes it away.
                    debug!("got sigterm");
                } else {
                    info!("got sigterm");
                }
            }
            ret = run_dialog(config, opts, prompt, startup_time) => {
                match ret? {
                    Some(Answer::Passphrase(pass)) => {
                        // The reader can be gone already.
                        pass.write_stdout().context("writing the passphrase")?;
                        mainret = 0;
                    }
                    Some(Answer::Confirmed) => {
                        debug!("confirmed");
                        mainret = 0;
                    }
                    None => {
                        debug!("cancelled");
                    },
                }
            }
        }
        Ok(()) as Result<()>
    })?;
    debug!("exit");
    Ok(mainret)
}

fn main() {
    // std::process::exit exits without dropping objects so call it in minimal stack
    std::process::exit(run());
}

#[test]
fn verify_app() {
    let app = Command::new(NAME);
    let app = Opts::augment_args(app);
    app.debug_assert();
}
