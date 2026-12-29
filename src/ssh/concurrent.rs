//! Real russh handshakes over in-memory streams. The peers only echo
//! tagged bytes. They never open sockets, read key files or start shells.
use super::*;
use crate::vault;
use russh::{ChannelId, Pty, keys::ssh_key::private::Ed25519Keypair, server};

type Handled<T = ()> = std::result::Result<T, russh::Error>;

struct Echo(&'static str, Option<ChannelId>);

impl server::Handler for Echo {
    type Error = russh::Error;

    async fn auth_password(&mut self, user: &str, password: &str) -> Handled<server::Auth> {
        Ok(
            if user == self.0 && password == format!("fixture-{}", self.0) {
                server::Auth::Accept
            } else {
                server::Auth::reject()
            },
        )
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<server::Msg>,
        reply: server::ChannelOpenHandle,
        _: &mut server::Session,
    ) -> Handled {
        reply.accept().await;
        Ok(())
    }

    async fn pty_request(
        &mut self,
        channel: ChannelId,
        term: &str,
        cols: u32,
        rows: u32,
        _: u32,
        _: u32,
        _: &[(Pty, u32)],
        session: &mut server::Session,
    ) -> Handled {
        assert_eq!((term, cols, rows), ("xterm-256color", 100, 40));
        session.channel_success(channel)
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut server::Session,
    ) -> Handled {
        session.channel_success(channel)
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut server::Session,
    ) -> Handled {
        assert_eq!(name, "sftp");
        if self.0 == "files" {
            self.1 = Some(channel);
            session.channel_success(channel)
        } else {
            session.channel_failure(channel)
        }
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        bytes: &[u8],
        session: &mut server::Session,
    ) -> Handled {
        if self.1 == Some(channel) {
            // Empty fixture home directory over a separate, real russh channel.
            let id = &bytes[5..9];
            let body = match bytes[4] {
                1 => vec![2, 0, 0, 0, 3],
                16 => [&[104][..], id, &[0, 0, 0, 1, 0, 0, 0, 5], b"/home", &[0; 8]].concat(),
                11 => [&[102][..], id, &[0, 0, 0, 1, 9]].concat(),
                12 | 4 => [
                    &[101][..],
                    id,
                    &[0, 0, 0, u8::from(bytes[4] == 12)],
                    &[0; 8],
                ]
                .concat(),
                op => panic!("unexpected SFTP operation {op}"),
            };
            return session.data(
                channel,
                [
                    (body.len() as u32).to_be_bytes().as_slice(),
                    body.as_slice(),
                ]
                .concat(),
            );
        }
        session.data(channel, [self.0.as_bytes(), b":", bytes].concat())
    }
}

struct Peer {
    tx: mpsc::Sender<Input>,
    rx: mpsc::Receiver<Event>,
    fingerprint: String,
    task: tokio::task::JoinHandle<Result<String>>,
}

fn profile(name: &str) -> Profile {
    Profile::parse(&format!("{name}.invalid"), "22", name, "").unwrap()
}

fn remember(password: &str) -> Login {
    Login {
        password: Some(Zeroizing::new(password.to_owned())),
        remember: true,
    }
}

impl Peer {
    fn start(name: &'static str, test_seed: u8, prefilled: bool) -> Self {
        let password = prefilled.then(|| Zeroizing::new(format!("fixture-{name}")));
        Self::with_login(
            name,
            test_seed,
            None,
            Login {
                password,
                remember: false,
            },
        )
    }

    fn with_login(
        name: &'static str,
        test_seed: u8,
        pinned: Option<&str>,
        credentials: Login,
    ) -> Self {
        let pinned = pinned.map(str::to_owned);
        let key = keys::PrivateKey::from(Ed25519Keypair::from_seed(&[test_seed; 32]));
        let fingerprint = key.public_key().fingerprint(HashAlg::Sha256).to_string();
        let mut config = server::Config::default();
        config.keys.push(key);
        // Keep the fixture's rejection path deterministic and fast.
        config.auth_rejection_time = Duration::from_millis(1);
        let (events, rx) = mpsc::channel(8);
        let (tx, input) = mpsc::channel(8);
        let task = tokio::spawn(async move {
            let mut ui = Ui {
                input,
                events: &events,
                size: (100, 40),
            };
            let (host_io, client_io) = tokio::io::duplex(65536);
            let (query, challenge) = oneshot::channel();
            // Only replace the TCP dial. Keep TideTTY's actual trust,
            // password, PTY, shell acknowledgement and byte paths.
            let (host, connection, trust) = tokio::join!(
                server::run_stream(Arc::new(config), host_io, Echo(name, None)),
                client::connect_stream(Arc::default(), client_io, Verifier(Some(query))),
                async {
                    ui.approve(pinned.as_deref(), challenge.await.unwrap())
                        .await
                },
            );
            let verified = trust?;
            let _host = host.unwrap();
            let mut session = connection.unwrap();
            login(profile(name), &mut session, &mut ui, credentials, verified).await?;
            let channel = open_terminal(&session, &mut ui).await?;
            ui.emit(Event::Connected).await?;
            let result = interactive(&session, channel, &mut ui).await;
            let _ = session.disconnect(Disconnect::ByApplication, "", "").await;
            result
        });
        Self {
            tx,
            rx,
            fingerprint,
            task,
        }
    }

    async fn check_identity(&mut self) {
        let Some(Event::HostKey { fingerprint, .. }) = self.rx.recv().await else {
            panic!("expected fingerprint before password");
        };
        assert_eq!(fingerprint, self.fingerprint);
    }

    async fn approve_and_login(&mut self, password: Option<&str>) {
        self.send(Input::Trust(Trust::Once)).await;
        if let Some(password) = password {
            assert!(matches!(
                self.rx.recv().await,
                Some(Event::Password { key: false, .. })
            ));
            self.send(Input::Secret(password.to_owned(), false)).await;
        }
        self.expect_connected(false).await;
    }

    async fn next_event(&mut self) -> Event {
        loop {
            match self.rx.recv().await {
                Some(Event::Status(_)) => continue,
                Some(event) => return event,
                None => panic!("session closed before starting the terminal"),
            }
        }
    }

    async fn expect_connected(&mut self, saved: bool) {
        if saved {
            assert!(matches!(
                self.next_event().await,
                Event::Notice("密码已在本机加密保存")
            ));
        }
        // In particular, a saved password should not cause a second prompt.
        assert!(matches!(self.next_event().await, Event::Connected));
    }

    async fn send(&self, input: Input) {
        assert!(self.tx.send(input).await.is_ok());
    }

    async fn expect_data(&mut self, expected: &[u8]) {
        let mut received = Vec::new();
        while received.len() < expected.len() {
            let Some(Event::Data(bytes)) = self.rx.recv().await else {
                panic!("expected echo from this session");
            };
            received.extend(bytes);
        }
        assert_eq!(received, expected);
    }

    async fn close(self) {
        self.send(Input::Close).await;
        assert_eq!(self.task.await.unwrap().unwrap(), "会话已关闭");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn remembered_password_reconnects_silently_and_survives_failed_override() {
    timeout(Duration::from_secs(5), async {
        let p = profile("cedar");
        let mut first = Peer::with_login("cedar", 3, None, remember("fixture-cedar"));
        let pin = first.fingerprint.clone();
        first.check_identity().await;
        assert!(vault::read(&p, &pin).unwrap().is_none());
        first.send(Input::Trust(Trust::Save)).await;
        first.expect_connected(true).await;
        first.close().await;
        assert!(vault::read(&p, &pin).unwrap().unwrap().as_str() == "fixture-cedar");

        let mut second = Peer::with_login("cedar", 3, Some(&pin), Login::default());
        second.expect_connected(false).await;
        second.send(Input::Data(b"again".to_vec())).await;
        second.expect_data(b"cedar:again").await;
        second.close().await;

        // An explicit password supersedes the saved one for this attempt only.
        let wrong = Peer::with_login("cedar", 3, Some(&pin), remember("incorrect-fixture"));
        let failure = wrong.task.await.unwrap().unwrap_err();
        assert!(failure.contains("认证失败"));
        assert!(vault::read(&p, &pin).unwrap().unwrap().as_str() == "fixture-cedar");
        vault::delete(&p, &pin).unwrap();
    })
    .await
    .expect("remembered-password handshakes stalled");
}

#[tokio::test(flavor = "current_thread")]
async fn first_prompt_saves_password_for_two_more_simultaneous_tabs() {
    timeout(Duration::from_secs(10), async {
        let p = profile("fir");
        let mut first = Peer::with_login("fir", 6, None, Login::default());
        let pin = first.fingerprint.clone();
        first.check_identity().await;
        first.send(Input::Trust(Trust::Save)).await;
        assert!(matches!(
            first.next_event().await,
            Event::Password {
                key: false,
                can_remember: true,
                ..
            }
        ));
        assert!(vault::read(&p, &pin).unwrap().is_none());
        first.send(Input::Secret("fixture-fir".into(), true)).await;
        first.expect_connected(true).await;

        // Both new tabs start with just a saved host and its trusted fingerprint.
        let mut second = Peer::with_login("fir", 6, Some(&pin), Login::default());
        let mut third = Peer::with_login("fir", 6, Some(&pin), Login::default());
        tokio::join!(
            second.expect_connected(false),
            third.expect_connected(false)
        );
        first.send(Input::Data(b"one".to_vec())).await;
        second.send(Input::Data(b"two".to_vec())).await;
        third.send(Input::Data(b"three".to_vec())).await;
        tokio::join!(
            first.expect_data(b"fir:one"),
            second.expect_data(b"fir:two"),
            third.expect_data(b"fir:three")
        );
        tokio::join!(second.close(), third.close());
        first.send(Input::Data(b"still-open".to_vec())).await;
        first.expect_data(b"fir:still-open").await;
        first.close().await;
        vault::delete(&p, &pin).unwrap();
    })
    .await
    .expect("simultaneous saved-host logins stalled");
}

#[tokio::test(flavor = "current_thread")]
async fn stale_saved_password_prompts_then_updates_only_after_success() {
    timeout(Duration::from_secs(5), async {
        let p = profile("delta");
        let mut peer = Peer::start("delta", 4, false);
        let pin = peer.fingerprint.clone();
        peer.check_identity().await;
        vault::write(&p, &pin, "expired-fixture").unwrap();
        peer.send(Input::Trust(Trust::Save)).await;
        assert!(matches!(peer.next_event().await,
            Event::Password { key: false, can_remember: true, reason } if !reason.is_empty()));
        assert!(vault::read(&p, &pin).unwrap().unwrap().as_str() == "expired-fixture");
        peer.send(Input::Secret("fixture-delta".to_owned(), true))
            .await;
        peer.expect_connected(true).await;
        peer.close().await;
        assert!(vault::read(&p, &pin).unwrap().unwrap().as_str() == "fixture-delta");
        vault::delete(&p, &pin).unwrap();
    })
    .await
    .expect("expired-password retry stalled");
}

#[tokio::test(flavor = "current_thread")]
async fn trust_once_never_reads_or_saves_passwords_even_if_requested() {
    timeout(Duration::from_secs(5), async {
        let p = profile("elm");
        let mut first = Peer::with_login("elm", 5, None, remember("fixture-elm"));
        let pin = first.fingerprint.clone();
        first.check_identity().await;
        first.approve_and_login(None).await;
        first.close().await;
        assert!(vault::read(&p, &pin).unwrap().is_none());

        // Even with a vault match, one-off trust must require manual entry.
        vault::write(&p, &pin, "fixture-elm").unwrap();
        let mut second = Peer::start("elm", 5, false);
        second.check_identity().await;
        second.send(Input::Trust(Trust::Once)).await;
        assert!(matches!(
            second.next_event().await,
            Event::Password {
                key: false,
                can_remember: false,
                reason: ""
            }
        ));
        vault::delete(&p, &pin).unwrap();
        second
            .send(Input::Secret("fixture-elm".to_owned(), true))
            .await;
        second.expect_connected(false).await;
        second.close().await;
        assert!(vault::read(&p, &pin).unwrap().is_none());
    })
    .await
    .expect("one-off trust handshake stalled");
}

#[tokio::test(flavor = "current_thread")]
async fn concurrent_password_sessions_keep_trust_input_output_and_close_independent() {
    timeout(Duration::from_secs(10), async {
        let mut a = Peer::start("atlas", 1, false);
        let mut b = Peer::start("bay", 2, true);
        tokio::join!(a.check_identity(), b.check_identity());
        assert_ne!(a.fingerprint, b.fingerprint);

        // B can finish login while A is still waiting for confirmation.
        b.approve_and_login(None).await;
        assert!(matches!(
            a.rx.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        a.approve_and_login(Some("fixture-atlas")).await;
        a.send(Input::Data(b"one".to_vec())).await;
        b.send(Input::Data(b"two".to_vec())).await;
        tokio::join!(a.expect_data(b"atlas:one"), b.expect_data(b"bay:two"));

        a.close().await;
        b.send(Input::Data(b"still-open".to_vec())).await;
        b.expect_data(b"bay:still-open").await;
        b.close().await;
    })
    .await
    .expect("in-memory SSH sessions stalled");
}

#[tokio::test(flavor = "current_thread")]
async fn persistent_trust_alone_never_opts_in_to_password_storage() {
    timeout(Duration::from_secs(5), async {
        let p = profile("willow");
        let mut first = Peer::start("willow", 7, false);
        let pin = first.fingerprint.clone();
        first.check_identity().await;
        first.send(Input::Trust(Trust::Save)).await;
        assert!(matches!(
            first.next_event().await,
            Event::Password {
                can_remember: true,
                ..
            }
        ));
        first
            .send(Input::Secret("fixture-willow".into(), false))
            .await;
        first.expect_connected(false).await;
        first.close().await;
        assert!(vault::read(&p, &pin).unwrap().is_none());

        let mut second = Peer::with_login("willow", 7, Some(&pin), Login::default());
        assert!(matches!(
            second.next_event().await,
            Event::Password {
                can_remember: true,
                ..
            }
        ));
        second
            .send(Input::Secret("fixture-willow".into(), true))
            .await;
        second.expect_connected(true).await;
        second.close().await;
        vault::delete(&p, &pin).unwrap();

        let mut after_forget = Peer::with_login("willow", 7, Some(&pin), Login::default());
        assert!(matches!(
            after_forget.next_event().await,
            Event::Password {
                can_remember: true,
                ..
            }
        ));
        after_forget.send(Input::Close).await;
        assert_eq!(after_forget.task.await.unwrap().unwrap_err(), CANCELLED);
    })
    .await
    .expect("password opt-in flow stalled");
}

#[tokio::test(flavor = "current_thread")]
async fn sftp_reuses_login_and_keeps_terminal_isolated_even_when_refused() {
    use crate::files::{Browser, Operation, Update};
    timeout(Duration::from_secs(5), async {
        for name in ["files", "no-files"] {
            let mut peer = Peer::start(name, 17, true);
            peer.check_identity().await;
            peer.approve_and_login(None).await;
            let job = Browser::default().start(Operation::List(".".into()));
            peer.send(Input::Files(Box::new(job))).await;
            peer.send(Input::Data(b"typing".to_vec())).await;
            let mut echoed = false;
            let mut listed = false;
            while !echoed || !listed {
                match peer.next_event().await {
                    Event::Files(Update::Directory { path, entries }) if name == "files" => {
                        assert_eq!(path, "/home");
                        assert!(entries.is_empty());
                        listed = true
                    }
                    Event::Files(Update::Failed(s)) if name == "no-files" => {
                        assert!(s.contains("SFTP"));
                        listed = true;
                    }
                    Event::Files(other) => panic!("unexpected file result {other:?}"),
                    Event::Data(data) => {
                        assert_eq!(data, format!("{name}:typing").as_bytes());
                        echoed = true
                    }
                    _ => panic!("file request must not trigger authentication or disconnect"),
                }
            }
            peer.send(Input::Data(b"shell".to_vec())).await;
            peer.expect_data(format!("{name}:shell").as_bytes()).await;
            peer.close().await;
        }
    })
    .await
    .expect("SFTP blocked the PTY");
}
