use crate::error::{Context, Result, err_msg};
#[cfg(unix)]
use nix::fcntl::{OFlag, open};
#[cfg(unix)]
use nix::sys::stat::Mode;
#[cfg(unix)]
use nix::unistd::{ForkResult, close, fork, setsid};
#[cfg(unix)]
use std::os::fd::IntoRawFd;
use std::env;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tracing::{Level, event};
use tracing_subscriber::fmt::writer::MakeWriterExt;

/// Initialize logging with file output
fn init_logging(log_dir: &str) -> Result<()> {
    // Create log directory if it doesn't exist
    let log_path = Path::new(log_dir);
    if !log_path.exists() {
        fs::create_dir_all(log_path).context("Failed to create log directory")?;
    }

    // Open log file (append mode) to validate path early
    let log_file_path = log_path.join("linastore.log");
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_file_path)
        .context("Failed to open log file")?;

    let file_path = log_file_path.clone();
    let file_writer = move || {
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file_path)
            .expect("Failed to open log file")
    };

    let max_level = if cfg!(debug_assertions) {
        Level::DEBUG
    } else {
        Level::INFO
    };

    let builder = tracing_subscriber::fmt()
        .with_thread_ids(false)
        .with_file(false)
        .with_ansi(false)
        .with_target(false)
        .with_max_level(max_level);

    if cfg!(debug_assertions) {
        let writer = std::io::stdout.and(file_writer);
        builder.with_writer(writer).init();
    } else {
        builder.with_writer(file_writer).init();
    }

    Ok(())
}

/// Daemonize the current process. Unix-only; on other platforms this returns an error.
#[cfg(unix)]
fn daemonize() -> Result<()> {
    match unsafe { fork().context("Failed to fork process")? } {
        ForkResult::Parent { .. } => {
            std::process::exit(0);
        }
        ForkResult::Child => {
            setsid().context("Failed to create new session")?;

            // Redirect stdin/stdout/stderr to /dev/null
            let devnull = open("/dev/null", OFlag::O_RDWR, Mode::empty())
                .context("Failed to open /dev/null")?;
            let devnull_fd = devnull.into_raw_fd();
            unsafe {
                libc::dup2(devnull_fd, libc::STDIN_FILENO);
                libc::dup2(devnull_fd, libc::STDOUT_FILENO);
                libc::dup2(devnull_fd, libc::STDERR_FILENO);
            }
            close(devnull_fd).ok();
        }
    }

    Ok(())
}

#[cfg(not(unix))]
fn daemonize() -> Result<()> {
    Err(err_msg(
        "Daemon mode is not supported on this platform; run with --foreground",
    ))
}

/// Wait for an interrupt (SIGINT) or a container stop request (SIGTERM).
///
/// Inside a container this process is PID 1, and the kernel drops signals
/// without an installed handler, so SIGTERM must be hooked explicitly or
/// `docker stop` falls through to the 10-second SIGKILL grace period.
async fn wait_for_shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())
            .context("Failed to install SIGTERM handler")?;
        tokio::select! {
            res = tokio::signal::ctrl_c() => res.context("Failed to listen for Ctrl+C")?,
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c()
            .await
            .context("Failed to listen for Ctrl+C")?;
    }
    Ok(())
}

pub async fn run_server(log_dir: Option<String>, daemon: bool) -> Result<()> {
    if daemon {
        daemonize()?;
    }

    // Write PID file after daemonizing so it contains the correct PID.
    write_pid_file()?;

    // Initialize logging
    let log_directory = log_dir.unwrap_or_else(|| {
        let current_dir = env::current_dir()
            .expect("Failed to get current directory")
            .to_str()
            .expect("Failed to convert path")
            .to_string();
        format!("{}/linadata/logs", current_dir)
    });

    init_logging(&log_directory)?;
    event!(
        tracing::Level::INFO,
        "Logging initialized, logs stored in: {}",
        log_directory
    );

    let current_dir = env::current_dir()
        .context("Failed to get current directory")?
        .to_str()
        .map(String::from)
        .context("Failed to convert current directory to string")?;

    let current_path = std::path::Path::new(&current_dir);

    // Build the shared application state (config, DB, auth, mapper, queue, shutdown).
    let state = crate::state::AppState::init(current_path).await?;
    event!(tracing::Level::INFO, "Application state initialized");

    // Initialize admin user if password protection is enabled
    if let Err(e) = crate::auth::init_admin_user(&state.db, &state.env).await {
        event!(
            tracing::Level::ERROR,
            "Failed to initialize admin user: {:?}",
            e
        );
        return Err(e);
    }

    // Spawn session cleanup task
    let cleanup_auth = Arc::clone(&state.auth);
    let cleanup_shutdown = Arc::clone(&state.cleanup_shutdown);
    let mut cleanup_handle = tokio::task::spawn(async move {
        crate::auth::cleanup_expired_sessions(cleanup_auth, cleanup_shutdown).await;
    });

    let porter_state = Arc::clone(&state);
    let mut porter_handle = tokio::task::spawn(async move {
        crate::porter::porter(porter_state).await;
    });

    let front_state = Arc::clone(&state);
    let mut front_handle = tokio::task::spawn(async move {
        crate::front::front(front_state).await;
    });

    // Graceful shutdown (Ctrl+C in a terminal, or SIGTERM from `docker stop`).
    // Ordered drain: front → porter → DbExecutor.
    match wait_for_shutdown_signal().await {
        Ok(()) => event!(tracing::Level::INFO, "Graceful shutdown requested"),
        Err(e) => event!(tracing::Level::ERROR, "Shutdown signal error: {:?}", e),
    }

    let shutdown_timeout = Duration::from_secs(5);

    // Session cleanup is independent of the request pipeline.
    state.cleanup_shutdown.shutdown();

    // 1. Front: stop accepting, close idle connections, wait for in-flight requests.
    state.front_shutdown.shutdown();
    stop_task("front", &mut front_handle, shutdown_timeout).await;

    // 2. Porter: stop consuming orders and drain active workers.
    state.porter_shutdown.shutdown();
    stop_task("porter", &mut porter_handle, shutdown_timeout).await;

    // 3. DbExecutor: finish pending metadata work and exit.
    match tokio::time::timeout(shutdown_timeout, state.store.shutdown()).await {
        Ok(Ok(())) => event!(tracing::Level::INFO, "[shutdown] DbExecutor stopped"),
        Ok(Err(e)) => event!(
            tracing::Level::ERROR,
            "[shutdown] DbExecutor shutdown error: {}",
            e
        ),
        Err(_) => event!(
            tracing::Level::WARN,
            "[shutdown] DbExecutor did not stop in time"
        ),
    }

    stop_task("session cleanup", &mut cleanup_handle, shutdown_timeout).await;

    Ok(())
}

/// Wait for a spawned stage task to finish, aborting it after `timeout`.
async fn stop_task(name: &str, handle: &mut tokio::task::JoinHandle<()>, timeout: Duration) {
    match tokio::time::timeout(timeout, &mut *handle).await {
        Ok(Ok(())) => event!(tracing::Level::INFO, "[shutdown] {} stopped", name),
        Ok(Err(e)) => event!(
            tracing::Level::ERROR,
            "[shutdown] {} task failed: {}",
            name,
            e
        ),
        Err(_) => {
            event!(
                tracing::Level::WARN,
                "[shutdown] {} did not stop in time, aborting",
                name
            );
            handle.abort();
        }
    }
}

/// Handle stop command
pub fn handle_stop(force: bool) -> Result<()> {
    // Initialize basic logging for stop command
    tracing_subscriber::fmt()
        .with_thread_ids(false)
        .with_file(false)
        .with_ansi(false)
        .with_target(false)
        .init();

    // Look for PID file
    let pid_file = env::current_dir()
        .context("Failed to get current directory")?
        .join("linastore")
        .join("linastore.pid");

    if !pid_file.exists() {
        eprintln!("No running LiNaStore server found (PID file not found)");
        return Ok(());
    }

    let pid_str = fs::read_to_string(&pid_file).context("Failed to read PID file")?;
    let pid: i32 = pid_str.trim().parse().context("Invalid PID in file")?;

    event!(
        tracing::Level::INFO,
        "Stopping LiNaStore server (PID: {})",
        pid
    );

    // Signal the server process to terminate.
    stop_process(pid, force, &pid_file)?;

    // Remove PID file
    fs::remove_file(&pid_file).ok();

    if force {
        println!("LiNaStore server force stopped");
    } else {
        println!("LiNaStore server stopped gracefully");
    }

    Ok(())
}

#[cfg(unix)]
fn stop_process(pid: i32, force: bool, pid_file: &Path) -> Result<()> {
    let kill_result =
        unsafe { libc::kill(pid, if force { libc::SIGKILL } else { libc::SIGTERM }) };

    if kill_result != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            eprintln!("Server process not found (may have already stopped)");
            fs::remove_file(pid_file).ok();
            return Ok(());
        }
        return Err(err_msg(format!("Failed to stop server: {}", err)));
    }
    Ok(())
}

#[cfg(not(unix))]
fn stop_process(pid: i32, force: bool, pid_file: &Path) -> Result<()> {
    // On Windows we don't have POSIX signals. `taskkill` without /F asks the
    // process to close politely (WM_CLOSE for GUI apps / CTRL_BREAK semantics
    // for consoles); with /F it is terminated unconditionally.
    let mut cmd = std::process::Command::new("taskkill");
    cmd.arg("/PID").arg(pid.to_string());
    if force {
        cmd.arg("/F");
    }
    let output = cmd.output().context("Failed to invoke taskkill")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // taskkill exit code 128 == process not found
        if output.status.code() == Some(128) {
            eprintln!("Server process not found (may have already stopped)");
            fs::remove_file(pid_file).ok();
            return Ok(());
        }
        return Err(err_msg(format!(
            "Failed to stop server (taskkill exit {:?}): {}",
            output.status.code(),
            stderr.trim()
        )));
    }
    Ok(())
}

/// Write PID file for process management
pub fn write_pid_file() -> Result<()> {
    let pid_dir = env::current_dir()
        .context("Failed to get current directory")?
        .join("linastore");

    if !pid_dir.exists() {
        fs::create_dir_all(&pid_dir).context("Failed to create linastore directory")?;
    }

    let pid_file = pid_dir.join("linastore.pid");
    let pid = std::process::id();
    fs::write(&pid_file, pid.to_string()).context("Failed to write PID file")?;

    Ok(())
}
