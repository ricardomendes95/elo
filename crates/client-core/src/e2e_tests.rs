//! Full-stack end-to-end tests: a real relay on an ephemeral port, two clients
//! doing the Noise handshake, password auth, key pinning, codec, input, chat
//! and file transfer — all on Linux via mock capture/input.

use std::time::Duration;

use elo_protocol::{InputEvent, MouseButton, Permissions};
use tokio::net::TcpListener;
use tokio::sync::mpsc::Receiver;
use tokio::time::timeout;

use crate::controller::{run_controller, ControllerConfig, ControllerEvent};
use crate::host::{run_host, HostConfig};
use crate::{MockCapture, RecordingInput};

async fn start_relay() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { elo_relay::serve(listener).await.unwrap() });
    addr
}

/// Wait for the next event of a given shape, with a timeout.
async fn next_event(rx: &mut Receiver<ControllerEvent>) -> ControllerEvent {
    timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for a controller event")
        .expect("event channel closed")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_session_input_chat_and_file() {
    let relay = start_relay().await;
    let host_kp = elo_session::generate_keypair().unwrap();
    let ctl_kp = elo_session::generate_keypair().unwrap();
    let device_id = "123456789".to_string();
    let password = "hunter2".to_string();

    let tmp = std::env::temp_dir().join(format!("elo-e2e-{}", std::process::id()));
    tokio::fs::create_dir_all(&tmp).await.unwrap();

    // Host with a synthetic screen and an input recorder we can inspect.
    let recorder = RecordingInput::default();
    let injected = recorder.events.clone();
    let host_cfg = HostConfig {
        relay: relay.clone(),
        device_id: device_id.clone(),
        keypair: host_kp,
        password: password.clone(),
        permissions: Permissions::FULL,
        fps: 30,
        download_dir: tmp.clone(),
    };
    let host = tokio::spawn(run_host(host_cfg, MockCapture::new(320, 200), recorder));

    // Give the host a moment to register before the controller dials in.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let (handle, mut events) = run_controller(ControllerConfig {
        relay: relay.clone(),
        target_id: device_id.clone(),
        keypair: ctl_kp,
        password: password.clone(),
        download_dir: tmp.clone(),
    })
    .await
    .expect("controller failed to connect");

    assert_eq!(handle.screen, (320, 200));
    assert_eq!(handle.permissions, Permissions::FULL);

    // We should receive a decoded frame of the right dimensions.
    let mut got_frame = false;
    for _ in 0..10 {
        if let ControllerEvent::Frame { width, height, bgra } = next_event(&mut events).await {
            assert_eq!((width, height), (320, 200));
            assert_eq!(bgra.len(), 320 * 200 * 4);
            got_frame = true;
            break;
        }
    }
    assert!(got_frame, "never received a video frame");

    // Drive input; it must reach the host's injector.
    handle.send_input(InputEvent::MouseMove { x: 42, y: 24 }).await.unwrap();
    handle
        .send_input(InputEvent::MouseButton { button: MouseButton::Left, down: true })
        .await
        .unwrap();
    handle.send_input(InputEvent::Key { code: 0x41, down: true }).await.unwrap();

    // Send a chat and a file.
    handle.send_chat("olá host").await.unwrap();
    let payload: Vec<u8> = (0..50_000u32).map(|i| i as u8).collect();
    handle.send_file(1, "evidence.bin", &payload).await.unwrap();

    // Poll until the injector has recorded all three input events.
    let mut ok = false;
    for _ in 0..50 {
        if injected.lock().unwrap().len() >= 3 {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(ok, "host did not receive the injected input");
    let evs = injected.lock().unwrap().clone();
    assert_eq!(evs[0], InputEvent::MouseMove { x: 42, y: 24 });
    assert_eq!(evs[1], InputEvent::MouseButton { button: MouseButton::Left, down: true });
    assert_eq!(evs[2], InputEvent::Key { code: 0x41, down: true });

    // The host should have written the received file.
    let received = tmp.join("evidence.bin");
    let mut file_ok = false;
    for _ in 0..50 {
        if let Ok(data) = tokio::fs::read(&received).await {
            assert_eq!(data, payload);
            file_ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(file_ok, "host never wrote the transferred file");

    host.abort();
    let _ = tokio::fs::remove_dir_all(&tmp).await;
}

/// An input sink whose `set_block_local` just flips a shared flag.
struct BlockableInput(std::sync::Arc<std::sync::atomic::AtomicBool>);

impl crate::InputSink for BlockableInput {
    fn inject(&mut self, _ev: InputEvent) -> anyhow::Result<()> {
        Ok(())
    }
    fn set_block_local(&mut self, on: bool) -> anyhow::Result<()> {
        self.0.store(on, std::sync::atomic::Ordering::SeqCst);
        Ok(())
    }
}

async fn expect_input_blocked(rx: &mut Receiver<ControllerEvent>) -> (bool, Option<String>) {
    for _ in 0..200 {
        if let ControllerEvent::InputBlocked { on, error } = next_event(rx).await {
            return (on, error);
        }
    }
    panic!("never received InputBlocked");
}

async fn block_session<I: crate::InputSink + 'static>(
    device_id: &str,
    permissions: Permissions,
    input: I,
) -> (crate::controller::ControllerHandle, Receiver<ControllerEvent>, tokio::task::JoinHandle<anyhow::Result<()>>) {
    let relay = start_relay().await;
    let tmp = std::env::temp_dir();
    let host = tokio::spawn(run_host(
        HostConfig {
            relay: relay.clone(),
            device_id: device_id.into(),
            keypair: elo_session::generate_keypair().unwrap(),
            password: "pw".into(),
            permissions,
            fps: 15,
            download_dir: tmp.clone(),
        },
        MockCapture::new(64, 64),
        input,
    ));
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (h, ev) = run_controller(ControllerConfig {
        relay,
        target_id: device_id.into(),
        keypair: elo_session::generate_keypair().unwrap(),
        password: "pw".into(),
        download_dir: tmp,
    })
    .await
    .expect("controller failed to connect");
    (h, ev, host)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_input_round_trip_and_unblock_on_disconnect() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let flag = std::sync::Arc::new(AtomicBool::new(false));
    let (h, mut ev, _host) = block_session("555000111", Permissions::FULL, BlockableInput(flag.clone())).await;

    h.set_block_input(true).await.unwrap();
    assert_eq!(expect_input_blocked(&mut ev).await, (true, None));
    assert!(flag.load(Ordering::SeqCst));

    h.set_block_input(false).await.unwrap();
    assert_eq!(expect_input_blocked(&mut ev).await, (false, None));
    assert!(!flag.load(Ordering::SeqCst));

    // Block again and drop the session: the host must release the block.
    h.set_block_input(true).await.unwrap();
    assert_eq!(expect_input_blocked(&mut ev).await, (true, None));
    h.close();
    let mut released = false;
    for _ in 0..100 {
        if !flag.load(Ordering::SeqCst) {
            released = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(released, "host kept the input blocked after the session ended");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn block_input_reports_unsupported_and_missing_permission() {
    // Default `set_block_local` (RecordingInput) -> error, state stays off.
    let (h, mut ev, _host) = block_session("555000222", Permissions::FULL, RecordingInput::default()).await;
    h.set_block_input(true).await.unwrap();
    let (on, err) = expect_input_blocked(&mut ev).await;
    assert!(!on);
    assert!(err.is_some());

    // View-only permissions -> refused even if the sink supports it.
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let view_only = Permissions { control: false, ..Permissions::FULL };
    let (h, mut ev, _host2) = block_session("555000333", view_only, BlockableInput(flag.clone())).await;
    h.set_block_input(true).await.unwrap();
    let (on, err) = expect_input_blocked(&mut ev).await;
    assert!(!on);
    assert!(err.is_some());
    assert!(!flag.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_password_is_rejected() {
    let relay = start_relay().await;
    let host_kp = elo_session::generate_keypair().unwrap();
    let ctl_kp = elo_session::generate_keypair().unwrap();
    let device_id = "222333444".to_string();
    let tmp = std::env::temp_dir();

    let host = tokio::spawn(run_host(
        HostConfig {
            relay: relay.clone(),
            device_id: device_id.clone(),
            keypair: host_kp,
            password: "correct".into(),
            permissions: Permissions::FULL,
            fps: 15,
            download_dir: tmp.clone(),
        },
        MockCapture::new(64, 64),
        RecordingInput::default(),
    ));

    tokio::time::sleep(Duration::from_millis(100)).await;

    let res = run_controller(ControllerConfig {
        relay,
        target_id: device_id,
        keypair: ctl_kp,
        password: "wrong".into(),
        download_dir: tmp,
    })
    .await;

    assert!(res.is_err(), "controller with wrong password should be rejected");
    host.abort();
}


// ---------------------------------------------------------------------------
// Access rules (protocol v2): approval, paired devices, 2FA, open access, kick.
// ---------------------------------------------------------------------------

mod access {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use elo_protocol::Permissions;
    use elo_session::Keypair;
    use tokio::net::{TcpListener, TcpStream};

    use crate::controller::{connect_on_opts, ConnectOptions, ControllerEvent, ERR_2FA_REQUIRED};
    use crate::host::{serve_host_opts, HostEvent, HostOptions, HostSessionHandle};
    use crate::{totp, MockCapture, RecordingInput};

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    fn opts() -> HostOptions {
        HostOptions::with_password("", Permissions::FULL, 15, std::env::temp_dir())
    }

    async fn spawn_host(opts: HostOptions) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let kp = elo_session::generate_keypair().unwrap();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let _ = serve_host_opts(s, &kp, opts, || Ok((MockCapture::new(64, 48), RecordingInput::default()))).await;
        });
        addr
    }

    async fn connect(
        addr: &str,
        kp: &Keypair,
        password: &str,
        code: Option<String>,
    ) -> anyhow::Result<(crate::controller::ControllerHandle, tokio::sync::mpsc::Receiver<ControllerEvent>)> {
        let s = TcpStream::connect(addr).await?;
        let o = ConnectOptions { name: Some("Teste".into()), totp_code: code, ..Default::default() };
        tokio::time::timeout(Duration::from_secs(10), connect_on_opts(s, kp, password, std::env::temp_dir(), o)).await?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_allows() {
        let mut o = opts();
        o.approver = Some(Arc::new(|peer| Box::pin(async move { peer.name == "Teste" })));
        let addr = spawn_host(o).await;
        let kp = elo_session::generate_keypair().unwrap();
        assert!(connect(&addr, &kp, "", None).await.is_ok(), "approved controller should connect");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_denies() {
        let mut o = opts();
        o.approver = Some(Arc::new(|_| Box::pin(async { false })));
        let addr = spawn_host(o).await;
        let kp = elo_session::generate_keypair().unwrap();
        assert!(connect(&addr, &kp, "", None).await.is_err(), "denied controller must not connect");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_denial_reason_reaches_the_controller() {
        let mut o = opts();
        o.approver = Some(Arc::new(|_| {
            Box::pin(async {
                crate::host::set_deny_reason("Computador bloqueado.");
                false
            })
        }));
        let addr = spawn_host(o).await;
        let kp = elo_session::generate_keypair().unwrap();
        let err = connect(&addr, &kp, "", None).await.err().expect("must be refused");
        assert_eq!(err.to_string(), "Computador bloqueado.");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_password_and_no_approver_is_rejected() {
        let mut o = opts();
        o.password = "secret".into();
        let addr = spawn_host(o).await;
        let kp = elo_session::generate_keypair().unwrap();
        assert!(connect(&addr, &kp, "", None).await.is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn paired_device_needs_no_password() {
        let kp = elo_session::generate_keypair().unwrap();
        let mut o = opts();
        o.password = "secret".into();
        o.trusted = vec![hex(&kp.public)];
        let addr = spawn_host(o).await;
        assert!(connect(&addr, &kp, "", None).await.is_ok(), "paired device should connect without password");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn open_access_lets_anyone_in() {
        let mut o = opts();
        o.open_access = true;
        let addr = spawn_host(o).await;
        let kp = elo_session::generate_keypair().unwrap();
        assert!(connect(&addr, &kp, "", None).await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn twofa_requires_a_valid_code() {
        let secret = totp::generate_secret();
        let kp = elo_session::generate_keypair().unwrap();

        // Password only → the controller is told a code is needed.
        let mut o = opts();
        o.password = "pw".into();
        o.totp_secret = Some(secret.clone());
        let addr = spawn_host(o.clone()).await;
        let err = connect(&addr, &kp, "pw", None).await.err().expect("must ask for 2FA").to_string();
        assert!(err.contains(ERR_2FA_REQUIRED), "got: {err}");

        // Password + correct code → in.
        let addr = spawn_host(o).await;
        let code = totp::code_at(&secret, totp::now());
        assert!(connect(&addr, &kp, "pw", Some(code)).await.is_ok());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn host_can_kick_the_operator() {
        let slot: Arc<Mutex<Option<HostSessionHandle>>> = Arc::new(Mutex::new(None));
        let s2 = slot.clone();
        let mut o = opts();
        o.open_access = true;
        o.on_event = Some(Arc::new(move |ev| {
            if let HostEvent::Connected { session, .. } = ev {
                *s2.lock().unwrap() = Some(session);
            }
        }));
        let addr = spawn_host(o).await;
        let kp = elo_session::generate_keypair().unwrap();
        let (_h, mut events) = connect(&addr, &kp, "", None).await.unwrap();
        for _ in 0..50 {
            if slot.lock().unwrap().is_some() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        slot.lock().unwrap().as_ref().expect("connected event").disconnect();
        let mut gone = false;
        for _ in 0..200 {
            match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
                Ok(Some(ControllerEvent::Disconnected)) | Ok(None) => {
                    gone = true;
                    break;
                }
                Ok(Some(_)) => continue,
                Err(_) => break,
            }
        }
        assert!(gone, "operator should be disconnected after a kick");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn raw_media_hands_over_h264_and_close_disconnects() {
        let mut o = opts();
        o.open_access = true;
        let addr = spawn_host(o).await;
        let kp = elo_session::generate_keypair().unwrap();
        let s = TcpStream::connect(&addr).await.unwrap();
        let co = ConnectOptions { name: Some("Teste".into()), raw_media: true, ..Default::default() };
        let (h, mut events) = connect_on_opts(s, &kp, "", std::env::temp_dir(), co).await.unwrap();

        // The host encodes H.264 (this build has OpenH264): the controller must
        // pass the Annex-B access unit through untouched, starting with an IDR.
        let mut got = false;
        for _ in 0..20 {
            match tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap() {
                ControllerEvent::FrameH264 { width, height, key, data } => {
                    assert_eq!((width, height), (64, 48));
                    assert!(key, "first access unit must be a keyframe");
                    assert!(data.starts_with(&[0, 0, 0, 1]) || data.starts_with(&[0, 0, 1]), "Annex-B start code");
                    got = true;
                    break;
                }
                ControllerEvent::Frame { .. } => panic!("raw mode must not decode video"),
                _ => continue,
            }
        }
        assert!(got, "expected a raw H.264 frame");

        h.close();
        let mut gone = false;
        for _ in 0..200 {
            match tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
                Ok(Some(ControllerEvent::Disconnected)) | Ok(None) => {
                    gone = true;
                    break;
                }
                Ok(Some(_)) => continue,
                Err(_) => break,
            }
        }
        assert!(gone, "close() must end the session");
    }
}

mod files_and_support {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use elo_protocol::Permissions;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use crate::controller::{connect_on_opts, ConnectOptions, ControllerEvent, ControllerHandle};
    use crate::host::{serve_host_opts, HostEvent, HostOptions};
    use crate::support::SupportPolicy;
    use crate::{MockCapture, RecordingInput};

    const KEY: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAbcdefghijklmnopqrstuvwxyz0123456789 teste@elo";

    fn tmpdir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("elo-e2e-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    async fn session(opts: HostOptions, dl: std::path::PathBuf) -> (ControllerHandle, tokio::sync::mpsc::Receiver<ControllerEvent>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let kp = elo_session::generate_keypair().unwrap();
        tokio::spawn(async move {
            let (s, _) = listener.accept().await.unwrap();
            let _ = serve_host_opts(s, &kp, opts, || Ok((MockCapture::new(64, 48), RecordingInput::default()))).await;
        });
        let ckp = elo_session::generate_keypair().unwrap();
        let s = TcpStream::connect(addr).await.unwrap();
        let o = ConnectOptions { name: Some("Teste".into()), ..Default::default() };
        tokio::time::timeout(Duration::from_secs(10), connect_on_opts(s, &ckp, "", dl, o)).await.unwrap().unwrap()
    }

    fn open_host(dir: std::path::PathBuf) -> HostOptions {
        let mut o = HostOptions::with_password("", Permissions::FULL, 15, dir);
        o.open_access = true;
        o
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn parallel_files_arrive_intact_and_never_overwrite() {
        let dir = tmpdir("par");
        let (handle, _ev) = session(open_host(dir.clone()), dir.clone()).await;
        let a: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let b: Vec<u8> = (0..250_000u32).map(|i| (i % 241) as u8).collect();
        let c = b"mesmo nome".to_vec();
        let (h1, h2, h3, h4) = (handle.clone(), handle.clone(), handle.clone(), handle.clone());
        let (a2, b2, c2, c3) = (a.clone(), b.clone(), c.clone(), c.clone());
        let t = vec![
            tokio::spawn(async move { h1.send_file(1, "a.bin", &a2).await.unwrap() }),
            tokio::spawn(async move { h2.send_file(2, "b.bin", &b2).await.unwrap() }),
            tokio::spawn(async move { h3.send_file(3, "x.txt", &c2).await.unwrap() }),
            tokio::spawn(async move { h4.send_file(4, "x.txt", &c3).await.unwrap() }),
        ];
        for j in t {
            j.await.unwrap();
        }
        for _ in 0..100 {
            if dir.join("x (1).txt").exists() && std::fs::read(dir.join("b.bin")).map(|v| v.len()).unwrap_or(0) == b.len() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), a);
        assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), b);
        assert_eq!(std::fs::read(dir.join("x.txt")).unwrap(), c);
        assert_eq!(std::fs::read(dir.join("x (1).txt")).unwrap(), c);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn clipboard_files_are_moved_to_clip_dir_with_original_names() {
        let dir = tmpdir("clip");
        let src = dir.join("origem");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("foto.txt"), b"conteudo").unwrap();
        let host_dir = dir.join("host");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::write(host_dir.join("foto.txt"), b"ja existe").unwrap();
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let ev2 = events.clone();
        let mut o = open_host(host_dir.clone());
        o.on_event = Some(Arc::new(move |e| {
            if let HostEvent::ClipboardFilesReceived { count } = e {
                ev2.lock().unwrap().push(format!("recebidos {count}"));
            }
        }));
        let clip_dir = o.clip_dir.clone();
        let (handle, _ev) = session(o, dir.clone()).await;
        let out = handle.outbound_for_test();
        let mut seen = Vec::new();
        crate::clipboard::send_files(&out, vec![src.join("foto.txt"), src.clone()], &mut |p| seen.push(format!("{p:?}"))).await;
        assert!(seen.iter().any(|s| s.contains("Sent")), "{seen:?}");
        assert!(seen.iter().any(|s| s.contains("Notice")), "pasta deveria gerar aviso: {seen:?}");
        for _ in 0..100 {
            if !events.lock().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(events.lock().unwrap().as_slice(), ["recebidos 1"]);
        // O arquivo foi para clip_dir/<timestamp>/foto.txt e saiu de Downloads.
        let sub = std::fs::read_dir(&clip_dir).unwrap().next().unwrap().unwrap().path();
        assert_eq!(std::fs::read(sub.join("foto.txt")).unwrap(), b"conteudo");
        assert_eq!(std::fs::read(host_dir.join("foto.txt")).unwrap(), b"ja existe");
        assert!(!host_dir.join("foto (1).txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn support_tunnel_echoes_and_is_gated() {
        // Servidor de eco no lugar do sshd.
        let echo = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let (mut s, _) = echo.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    loop {
                        match s.read(&mut buf).await {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if s.write_all(&buf[..n]).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
            }
        });
        let dir = tmpdir("sup");
        let mut o = open_host(dir.clone());
        o.support_policy = SupportPolicy::Allow;
        o.support_skip_provision = true;
        o.support_target = echo_addr.to_string();
        let active = Arc::new(Mutex::new(Vec::<bool>::new()));
        let a2 = active.clone();
        o.on_event = Some(Arc::new(move |e| {
            if let HostEvent::SupportActive { active, .. } = e {
                a2.lock().unwrap().push(active);
            }
        }));
        let (handle, mut ev) = session(o, dir.clone()).await;
        // Consome os eventos (senão os frames enchem o canal e travam o leitor).
        let ports = Arc::new(Mutex::new(Vec::<u16>::new()));
        let p2 = ports.clone();
        tokio::spawn(async move {
            while let Some(e) = ev.recv().await {
                if let ControllerEvent::SupportState { active: true, port, .. } = e {
                    p2.lock().unwrap().push(port);
                }
            }
        });

        // Sem pedido, o listener não sobe.
        assert!(handle.support_listen("127.0.0.1:0".parse().unwrap()).await.is_err());
        assert!(handle.support_request("lixo").await.is_err());
        let user = handle.support_request(KEY).await.unwrap();
        assert_eq!(user, "teste");
        assert!(handle.support_listen("0.0.0.0:0".parse().unwrap()).await.is_err());
        let addr = handle.support_listen("127.0.0.1:0".parse().unwrap()).await.unwrap();

        let mut c1 = TcpStream::connect(addr).await.unwrap();
        let mut c2 = TcpStream::connect(addr).await.unwrap();
        let big: Vec<u8> = (0..100_000u32).map(|i| (i % 253) as u8).collect();
        c1.write_all(&big).await.unwrap();
        c2.write_all(b"ola").await.unwrap();
        let mut got2 = [0u8; 3];
        tokio::time::timeout(Duration::from_secs(5), c2.read_exact(&mut got2)).await.unwrap().unwrap();
        assert_eq!(&got2, b"ola");
        let mut got1 = vec![0u8; big.len()];
        tokio::time::timeout(Duration::from_secs(5), c1.read_exact(&mut got1)).await.unwrap().unwrap();
        assert_eq!(got1, big);

        assert!(ports.lock().unwrap().contains(&addr.port()));

        handle.support_stop().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(active.lock().unwrap().as_slice(), [true, false]);
        // Listener parou.
        assert!(TcpStream::connect(addr).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn support_is_refused_by_default_policy() {
        let dir = tmpdir("supno");
        let mut o = open_host(dir.clone());
        o.support_skip_provision = true; // política padrão (Ask) sem approver: nega
        let (handle, _ev) = session(o, dir.clone()).await;
        let err = handle.support_request(KEY).await.unwrap_err().to_string();
        assert!(err.contains("não foi autorizado"), "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
