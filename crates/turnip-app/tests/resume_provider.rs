use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

struct MockServer {
    url: String,
    requests: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockServer {
    fn start() -> MockServer {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_requests = Arc::clone(&requests);
        let thread_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !thread_stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => handle_request(stream, &thread_requests, &thread_stop),
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        MockServer {
            url: format!("http://127.0.0.1:{port}/v1"),
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn chat_requests(&self) -> Vec<(String, serde_json::Value)> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|(path, _)| path.ends_with("/chat/completions"))
            .cloned()
            .collect()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn handle_request(
    mut stream: TcpStream,
    requests: &Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    stop: &Arc<AtomicBool>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                buffer.extend_from_slice(&chunk[..n]);
                if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                    break position + 4;
                }
            }
        }
    };
    let headers = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let length = headers
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buffer.len() < header_end + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buffer.extend_from_slice(&chunk[..n]),
        }
    }
    let path = headers
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .unwrap_or("")
        .to_string();
    let body = serde_json::from_slice::<serde_json::Value>(
        &buffer[header_end..buffer.len().min(header_end + length)],
    )
    .unwrap_or(serde_json::Value::Null);
    let hang = body.to_string().contains("hang");
    requests.lock().unwrap().push((path, body));

    let first = concat!(
        "data: {\"id\":\"x\",\"model\":\"mock\",\"choices\":[{\"index\":0,",
        "\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n",
    );
    let rest = concat!(
        "data: {\"id\":\"x\",\"model\":\"mock\",\"choices\":[{\"index\":0,",
        "\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: [DONE]\n\n",
    );
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        first.len() + rest.len(),
        first
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
    if hang {
        for _ in 0..500 {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
    let _ = stream.write_all(rest.as_bytes());
}

struct Fixture {
    root: PathBuf,
    cwd: PathBuf,
    config_home: PathBuf,
    state_home: PathBuf,
    session_path: PathBuf,
    alpha: MockServer,
    beta: MockServer,
}

impl Fixture {
    fn new() -> Fixture {
        let root = std::env::temp_dir().join(format!(
            "turnip-resume-provider-{}",
            uuid::Uuid::new_v4()
        ));
        let cwd = root.join("work");
        let config_home = root.join("config");
        let state_home = root.join("state");
        std::fs::create_dir_all(&cwd).unwrap();
        std::fs::create_dir_all(config_home.join("turnip")).unwrap();
        std::fs::create_dir_all(state_home.join("turnip")).unwrap();
        let alpha = MockServer::start();
        let beta = MockServer::start();
        let config = serde_json::json!({
            "providers": {
                "alpha": {
                    "base_url": alpha.url,
                    "api": "chat",
                    "api_key": "key",
                    "model": "alpha-model"
                },
                "beta": {
                    "base_url": beta.url,
                    "api": "chat",
                    "api_key": "key",
                    "model": "beta-model"
                }
            }
        });
        std::fs::write(
            config_home.join("turnip").join("config.json"),
            serde_json::to_string(&config).unwrap(),
        )
        .unwrap();
        std::fs::write(
            state_home.join("turnip").join("state.json"),
            serde_json::to_string(&serde_json::json!({
                "provider": "beta",
                "model": "beta-model",
                "effort": null
            }))
            .unwrap(),
        )
        .unwrap();
        let bucket = state_home
            .join("turnip")
            .join("sessions")
            .join(turnip_core::session::bucket_for(&cwd));
        std::fs::create_dir_all(&bucket).unwrap();
        let session_path = bucket.join(format!(
            "{}-{}.jsonl",
            turnip_core::session::file_timestamp_now(),
            uuid::Uuid::new_v4()
        ));
        let header = serde_json::json!({
            "type": "session",
            "id": "session-alpha",
            "timestamp": "20260101T000000Z",
            "cwd": cwd.to_string_lossy(),
            "provider": "alpha",
            "model": "alpha-model",
            "effort": null
        });
        let item = serde_json::json!({
            "type": "user",
            "text": "earlier prompt"
        });
        std::fs::write(
            &session_path,
            format!(
                "{}\n{}\n",
                serde_json::to_string(&header).unwrap(),
                serde_json::to_string(&item).unwrap()
            ),
        )
        .unwrap();
        Fixture {
            root,
            cwd,
            config_home,
            state_home,
            session_path,
            alpha,
            beta,
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_turnip"));
        command
            .args(args)
            .current_dir(&self.cwd)
            .env("HOME", &self.root)
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("XDG_CONFIG_HOME", &self.config_home)
            .env("XDG_STATE_HOME", &self.state_home);
        command
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        self.command(args).output().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[test]
fn resume_restores_recorded_provider_and_model() {
    let fixture = Fixture::new();
    let session = fixture.session_path.to_string_lossy().into_owned();
    let output = fixture.run(&[
        "--resume",
        &session,
        "--no-session",
        "-p",
        "continue",
    ]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let alpha = fixture.alpha.chat_requests();
    let beta = fixture.beta.chat_requests();
    assert_eq!(alpha.len(), 1, "alpha requests: {alpha:?}; beta: {beta:?}");
    assert!(beta.is_empty(), "beta unexpectedly received {beta:?}");
    assert_eq!(alpha[0].0, "/v1/chat/completions");
    assert_eq!(alpha[0].1["model"], "alpha-model");
}

#[test]
fn continue_restores_recorded_provider_and_model() {
    let fixture = Fixture::new();
    let output = fixture.run(&["--continue", "--no-session", "-p", "continue"]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let alpha = fixture.alpha.chat_requests();
    let beta = fixture.beta.chat_requests();
    assert_eq!(alpha.len(), 1, "alpha requests: {alpha:?}; beta: {beta:?}");
    assert!(beta.is_empty(), "beta unexpectedly received {beta:?}");
    assert_eq!(alpha[0].1["model"], "alpha-model");
}

#[cfg(unix)]
#[test]
fn oneshot_sigint_interrupts_turn() {
    use std::process::Stdio;
    use std::time::Instant;

    let fixture = Fixture::new();
    let mut child = fixture
        .command(&[
            "--provider",
            "alpha",
            "--model",
            "alpha-model",
            "--no-session",
            "-p",
            "hang",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while fixture.alpha.chat_requests().is_empty() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!fixture.alpha.chat_requests().is_empty(), "request never reached mock");
    unsafe {
        libc::kill(child.id() as i32, libc::SIGINT);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            assert_eq!(status.code(), Some(130), "status: {status:?}");
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("turnip did not exit after SIGINT");
        }
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn explicit_provider_override_wins_over_resume() {
    let fixture = Fixture::new();
    let session = fixture.session_path.to_string_lossy().into_owned();
    let output = fixture.run(&[
        "--provider",
        "beta",
        "--resume",
        &session,
        "--no-session",
        "-p",
        "continue",
    ]);
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let alpha = fixture.alpha.chat_requests();
    let beta = fixture.beta.chat_requests();
    assert!(alpha.is_empty(), "alpha unexpectedly received {alpha:?}");
    assert_eq!(beta.len(), 1, "beta requests: {beta:?}");
    assert_eq!(beta[0].1["model"], "beta-model");
}
