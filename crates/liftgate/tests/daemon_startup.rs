use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};

use serde_json::Value;
use uuid::Uuid;

struct Gateway {
    dir: PathBuf,
    addr: SocketAddr,
}

impl Gateway {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("liftgate-start-{}", Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("providers.json"),
            r#"{"active_provider":"codex-app-server"}"#,
        )
        .unwrap();
        let addr = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        Self { dir, addr }
    }

    fn command(&self, action: &str) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lg"));
        cmd.env_clear();
        for name in ["PATH", "SystemRoot", "WINDIR", "TMPDIR", "TMP", "TEMP"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        cmd.env("HOME", &self.dir)
            .env("USERPROFILE", &self.dir)
            .arg("--state-dir")
            .arg(&self.dir)
            .arg(action)
            .env("AGY_GATEWAY_LISTEN", self.addr.to_string())
            .env("AGY_BIN", self.dir.join("no-agy"))
            .env("AGY_ACP_CWD", self.dir.join("sessions"))
            .env("AGY_PROXY", "off")
            .env("AGY_AUTO_UPDATE", "false")
            .env("LG_AUTO_UPDATE", "false")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        cmd
    }

    fn start(&self) -> Child {
        self.command("start").spawn().unwrap()
    }

    fn state(&self) -> Option<Value> {
        fs::read(self.dir.join("daemon.json"))
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).unwrap())
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        let _ = self.command("stop").output();
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn success(output: Output) -> Output {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

#[test]
fn concurrent_starts_share_the_instance_and_reject_foreign_ownership() {
    let gateway = Gateway::new();
    let a = gateway.start();
    let b = gateway.start();
    success(a.wait_with_output().unwrap());
    success(b.wait_with_output().unwrap());
    let pid = gateway.state().unwrap()["pid"].as_u64().unwrap();

    let mut foreign = Gateway::new();
    foreign.addr = gateway.addr;
    let refused = foreign.start().wait_with_output().unwrap();
    assert!(!refused.status.success());
    assert!(foreign.state().is_none());
    success(foreign.command("stop").output().unwrap());
    let status = success(gateway.command("status").arg("--json").output().unwrap());
    assert_eq!(
        serde_json::from_slice::<Value>(&status.stdout).unwrap()["pid"],
        pid
    );
    success(gateway.command("stop").output().unwrap());
    assert!(TcpListener::bind(gateway.addr).is_ok());
}

#[cfg(unix)]
#[test]
fn interrupted_launcher_leaves_a_manageable_starting_gateway() {
    use std::thread;
    use std::time::{Duration, Instant};

    let gateway = Gateway::new();
    // Hold startup after bind and registration, without credentials, network I/O or sleeps
    // that guess when the child will reach the startup window.
    let fifo = gateway.dir.join("cache-telemetry.json");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut launcher = gateway.start();
    let deadline = Instant::now() + Duration::from_secs(15);
    let pid = loop {
        if let Some(state) = gateway.state()
            && state["phase"] == "starting"
        {
            break state["pid"].as_u64().unwrap();
        }
        assert!(Instant::now() < deadline, "daemon never registered");
        thread::sleep(Duration::from_millis(10));
    };
    launcher.kill().unwrap();
    launcher.wait().unwrap();
    let status = success(gateway.command("status").arg("--json").output().unwrap());
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["status"], "starting (managed)");
    assert_eq!(status["pid"], pid);
    let retry = gateway.start();
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    loop {
        match fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
        {
            Ok(mut writer) => {
                writer.write_all(b"{}").unwrap();
                break;
            }
            Err(err) if err.raw_os_error() == Some(libc::ENXIO) && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(err) => panic!("startup did not reach its checkpoint: {err}"),
        }
    }
    success(retry.wait_with_output().unwrap());
    let ready = gateway.state().unwrap();
    assert_eq!(ready["pid"], pid);
    assert_eq!(ready["phase"], "ready");
    success(gateway.command("stop").output().unwrap());
    assert!(TcpListener::bind(gateway.addr).is_ok());
}
