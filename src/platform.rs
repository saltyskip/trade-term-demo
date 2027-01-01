//! What differs between operating systems: how clients reach the daemon, how it
//! is put in the background, and how files are kept private.
pub use os::*;

#[cfg(unix)]
mod os {
    use crate::protocol::home;
    use anyhow::{Context, Result};
    use std::fs::{OpenOptions, Permissions, set_permissions};
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use tokio::net::{UnixListener, UnixStream};
    use tokio::signal::unix::{SignalKind, signal};

    pub type Connection = UnixStream;
    pub type ServerConnection = UnixStream;

    fn socket_path() -> PathBuf {
        home().join("opentraded.sock")
    }

    pub async fn connect() -> std::io::Result<Connection> {
        UnixStream::connect(socket_path()).await
    }

    /// Gone again when dropped.
    pub struct Listener {
        socket: UnixListener,
        path: PathBuf,
    }

    impl Listener {
        /// Only for whoever holds the daemon's lock: it replaces what is there.
        pub fn bind() -> Result<Self> {
            let path = socket_path();
            let _ = std::fs::remove_file(&path);
            let socket = UnixListener::bind(&path).with_context(|| format!("listening on {}", path.display()))?;
            set_permissions(&path, Permissions::from_mode(0o600))?;
            Ok(Self { socket, path })
        }

        pub async fn accept(&mut self) -> Result<ServerConnection> {
            Ok(self.socket.accept().await?.0)
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    pub fn private_dir(path: &Path) -> Result<()> {
        std::fs::create_dir_all(path)?;
        Ok(set_permissions(path, Permissions::from_mode(0o700))?)
    }

    /// Makes a file that `options` creates readable by this user only.
    pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
        options.mode(0o600)
    }

    /// Lets a command outlive this terminal or Rex pane, in a session of its own.
    pub fn detach(command: &mut std::process::Command) {
        unsafe {
            command.pre_exec(|| if libc::setsid() == -1 { Err(std::io::Error::last_os_error()) } else { Ok(()) });
        }
    }

    /// Waits until the system asks this process to end.
    pub async fn terminated() {
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => drop(terminate.recv().await),
            Err(_) => std::future::pending().await,
        }
    }
}

/// Files need nothing extra here: the user's profile folder is already closed to
/// other users, and what is created in it inherits that.
#[cfg(windows)]
mod os {
    use crate::protocol::home;
    use anyhow::{Context, Result};
    use std::fs::OpenOptions;
    use std::io::{Error, ErrorKind};
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::time::Duration;
    use tokio::net::windows::named_pipe::{ClientOptions, NamedPipeClient, NamedPipeServer, ServerOptions};
    use windows_sys::Win32::Foundation::{ERROR_PIPE_BUSY, HANDLE_FLAG_INHERIT, SetHandleInformation};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};

    pub type Connection = NamedPipeClient;
    pub type ServerConnection = NamedPipeServer;

    /// Holds the name of the daemon's pipe. Any user can create a pipe of any
    /// name, so a fixed one could be taken by someone else to collect keys. This
    /// one is random, and only this user can read it.
    fn name_path() -> PathBuf {
        home().join("opentraded.pipe")
    }

    pub async fn connect() -> std::io::Result<Connection> {
        let name = std::fs::read_to_string(name_path())?;
        for _ in 0..100 {
            match ClientOptions::new().open(&name) {
                // Another client got there first; the next instance is on its way.
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_BUSY as i32) => {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                result => return result,
            }
        }
        Err(Error::new(ErrorKind::TimedOut, "the daemon is too busy to answer"))
    }

    /// Gone again when dropped.
    pub struct Listener {
        name: String,
        /// Made ahead of time, so there is always one to connect to.
        next: NamedPipeServer,
    }

    impl Listener {
        /// Only for whoever holds the daemon's lock: it replaces what is there.
        pub fn bind() -> Result<Self> {
            let mut bytes = [0u8; 16];
            aws_lc_rs::rand::fill(&mut bytes).ok().context("no random numbers")?;
            let name = format!(r"\\.\pipe\opentrade-{}", bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
            let next = ServerOptions::new().first_pipe_instance(true).create(&name).context("creating the pipe")?;
            std::fs::write(name_path(), &name)?;
            Ok(Self { name, next })
        }

        pub async fn accept(&mut self) -> Result<ServerConnection> {
            self.next.connect().await?;
            let next = ServerOptions::new().create(&self.name)?;
            Ok(std::mem::replace(&mut self.next, next))
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(name_path());
        }
    }

    pub fn private_dir(path: &Path) -> Result<()> {
        Ok(std::fs::create_dir_all(path)?)
    }

    pub fn private(options: &mut OpenOptions) -> &mut OpenOptions {
        options
    }

    /// Lets a command outlive this terminal.
    pub fn detach(command: &mut std::process::Command) {
        // Or it would hold on to our output, and a script reading that would
        // wait for as long as the command runs.
        for stream in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            unsafe { SetHandleInformation(GetStdHandle(stream), HANDLE_FLAG_INHERIT, 0) };
        }
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }

    /// There is no such request here; `opentrade stop` or ctrl-C ends the daemon.
    pub async fn terminated() {
        std::future::pending().await
    }
}
