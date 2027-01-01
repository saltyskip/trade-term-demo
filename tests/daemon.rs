//! Runs the real program: the daemon in the background, and clients of it.
//! Nothing here needs a network.
use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};

/// A daemon with a home folder of its own, stopped at the end of the test.
struct Home(PathBuf);

impl Home {
    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_opentrade"));
        command.args(args).env("OPENTRADE_HOME", &self.0);
        command
    }

    /// Reads the output to its end, so this hangs if the daemon holds on to it.
    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.run(&["stop"]);
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn clients_share_a_daemon() {
    let home = Home(std::env::temp_dir().join(format!("opentrade-daemon-{}", std::process::id())));
    assert!(!home.run(&["view", "list"]).status.success(), "nothing is running yet");

    assert!(home.ok(&["start"]).starts_with("started"));
    assert!(home.ok(&["start"]).starts_with("already running"));
    assert!(!home.run(&["daemon"]).status.success(), "a second daemon must refuse to run");

    home.ok(&["account", "add", "hl", "--venue", "hyperliquid"]);
    assert!(home.ok(&["--json", "account", "list"]).contains(r#""name":"hl""#));

    // An attached client hears about a view that another one creates.
    let mut attached = home.command(&["attach"]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    let mut lines = BufReader::new(attached.stdout.take().unwrap()).lines();
    assert!(lines.next().unwrap().unwrap().contains(r#""views":[]"#));
    home.ok(&["view", "new", "btc", "--market", "BTC"]);
    assert!(lines.next().unwrap().unwrap().contains(r#""id":"btc""#));
    let mut input = attached.stdin.take().unwrap();
    input.write_all(b"{\"op\":\"view_remove\",\"id\":\"btc\"}\n").unwrap();
    assert!(lines.next().unwrap().unwrap().contains(r#""views":[]"#));
    drop(input);
    assert!(attached.wait().unwrap().success());

    // Many at once, each of which must get its own answer.
    let clients: Vec<_> = (0..20).map(|_| home.command(&["account", "list"]).stdout(Stdio::piped()).spawn().unwrap()).collect();
    for client in clients {
        let output = client.wait_with_output().unwrap();
        assert!(output.status.success() && output.stdout.starts_with(b"hl"));
    }

    assert!(home.ok(&["stop"]).starts_with("stopped"));
}
