//! Exercise GPUI's actual focus tree, click targets and window lifecycle.
//! Each test window uses an in-memory store. No network or personal data.
use super::*;
use gpui::{TestAppContext, VisualTestContext, size};

// Capture the UI/transport boundary without opening a socket. The SSH
// suite exercises the corresponding handshakes with real in-memory peers.
struct Attempt {
    profile: Profile,
    pin: Option<String>,
    login: ssh::Login,
    input: mpsc::Receiver<Input>,
    events: mpsc::Sender<Event>,
}
#[derive(Default)]
pub(super) struct Dials(std::cell::RefCell<Vec<Attempt>>);
impl gpui::Global for Dials {}
impl Dials {
    pub(super) fn record(
        &self,
        profile: Profile,
        pin: Option<String>,
        login: ssh::Login,
        input: mpsc::Receiver<Input>,
        events: mpsc::Sender<Event>,
    ) {
        self.0.borrow_mut().push(Attempt {
            profile,
            pin,
            login,
            input,
            events,
        });
    }
}
fn attempt(v: &mut VisualTestContext) -> Attempt {
    v.update(|_, cx| {
        let mut pending = cx.global::<Dials>().0.borrow_mut();
        assert_eq!(
            pending.len(),
            1,
            "a click must start exactly one connection"
        );
        pending.pop().unwrap()
    })
}

fn active_tab(w: &Window, cx: &gpui::App) -> Entity<Tide> {
    let root = w.root::<Workspace>().unwrap().unwrap();
    let workspace = root.read(cx);
    workspace.tabs[workspace.active].clone()
}

fn workspace(cx: &mut TestAppContext) -> (Entity<Tide>, VisualTestContext) {
    cx.update(crate::field::init);
    cx.update(|cx| {
        cx.set_global(Dials::default());
        cx.set_global(Preferences::measure(
            crate::settings::Settings {
                motion: false,
                ..Default::default()
            },
            false,
            cx,
        ));
    });
    let window = cx.open_window(size(px(1140.), px(710.)), |w, cx| {
        Workspace::new(Start::Welcome, w, cx)
    });
    let mut visual = VisualTestContext::from_window(window.into(), cx);
    visual.update(|w, _| w.activate_window());
    visual.run_until_parked();
    let view = visual.update(|w, cx| active_tab(w, cx));
    (view, visual)
}
fn click(v: &mut VisualTestContext, x: f32, y: f32) {
    v.simulate_click(point(px(x), px(y)), Default::default());
}
#[gpui::test]
fn saved_host_roundtrip_and_masked_password_focus(cx: &mut TestAppContext) {
    let (view, mut v) = workspace(cx);
    click(&mut v, 80., 276.);
    v.update(|_, cx| assert_eq!(view.read(cx).panel, Some(Panel::Hosts)));
    click(&mut v, 750., 146.);
    v.update(|w, cx| {
        let t = view.read(cx);
        assert_eq!(t.panel, Some(Panel::New));
        assert_eq!(t.kind, FormKind::Create);
        assert!(t.fields[5].focus_handle(cx).is_focused(w));
    });
    v.simulate_input("lab");
    v.simulate_keystrokes("tab");
    v.simulate_input("test");
    v.simulate_keystrokes("tab tab");
    v.simulate_input("guest");
    v.simulate_keystrokes("enter");
    v.update(|_, cx| {
        let t = view.read(cx);
        assert_eq!(t.panel, Some(Panel::Hosts), "{}", t.message);
        assert_eq!(t.hosts.len(), 1);
        assert_eq!(t.hosts[0].name, "lab");
        assert_eq!(t.hosts[0].profile.address(), "guest@test:22");
    });
    click(&mut v, 800., 240.);
    let request = attempt(&mut v);
    assert!(request.login.password.is_none() && !request.login.remember && request.pin.is_none());
    v.update(|_, cx| {
        let t = view.read(cx);
        assert_eq!(t.panel, Some(Panel::Connecting));
        assert_eq!(t.info().title, "lab");
        assert_eq!(request.profile.address(), "guest@test:22");
    });
    // Only the transport can request credentials after verification.
    assert!(
        request
            .events
            .try_send(Event::Password {
                key: false,
                can_remember: true,
                reason: "未保存密码"
            })
            .is_ok()
    );
    v.run_until_parked();
    v.update(|w, cx| {
        let t = view.read(cx);
        assert_eq!(t.panel, Some(Panel::Password));
        assert!(t.fields[4].focus_handle(cx).is_focused(w));
    });
    v.simulate_input("temporary");
    v.update(|_, cx| assert_eq!(view.read(cx).fields[4].read(cx).value(), "temporary"));
    v.simulate_keystrokes("escape");
    v.update(|_, cx| {
        let t = view.read(cx);
        assert!(t.pipe.is_none() && t.fields[4].read(cx).value().is_empty());
    });
    v.simulate_keystrokes("cmd-k");
    click(&mut v, 710., 240.);
    v.update(|_, cx| assert!(matches!(view.read(cx).panel, Some(Panel::Remove(_)))));
    click(&mut v, 740., 417.);
    v.update(|_, cx| assert!(view.read(cx).hosts.is_empty()));
}

#[gpui::test]
fn auth_toggle_discards_secrets_and_hides_irrelevant_fields(cx: &mut TestAppContext) {
    let (view, mut v) = workspace(cx);
    v.simulate_keystrokes("cmd-n");
    v.update(|w, cx| {
        let t = view.read(cx);
        assert_eq!(t.panel, Some(Panel::New));
        assert!(t.fields[0].focus_handle(cx).is_focused(w));
    });
    v.simulate_keystrokes("tab tab tab");
    v.simulate_input("testonly");
    click(&mut v, 570., 402.);
    v.update(|w, cx| {
        let t = view.read(cx);
        assert_eq!(t.auth, Auth::Key);
        assert!(t.fields[4].read(cx).value().is_empty());
        assert!(t.fields[3].focus_handle(cx).is_focused(w));
    });
    click(&mut v, 473., 402.);
    v.update(|w, cx| assert!(view.read(cx).fields[4].focus_handle(cx).is_focused(w)));
    v.simulate_keystrokes("cmd-k");
    v.update(|_, cx| assert_eq!(view.read(cx).panel, Some(Panel::Hosts)));
}

fn connect_mock(
    v: &mut VisualTestContext,
    view: &Entity<Tide>,
    host: &str,
) -> (mpsc::Sender<Event>, mpsc::Receiver<Input>) {
    let (tx, incoming) = mpsc::channel(4);
    let (events, rx) = mpsc::channel(4);
    v.update(|_, cx| {
        view.update(cx, |t, cx| {
            assert!(t.front && t.pipe.is_none());
            t.selected = Some(Profile::parse(host, "22", "guest", "").unwrap());
            t.attach(tx, rx, cx);
            t.title_dirty = true;
            cx.notify();
        })
    });
    assert!(events.try_send(Event::Connected).is_ok());
    v.run_until_parked();
    v.update(|_, cx| assert!(view.read(cx).live));
    (events, incoming)
}

#[gpui::test]
fn opening_and_closing_another_window_leaves_the_first_pipe_live(cx: &mut TestAppContext) {
    let (view, mut v) = workspace(cx);
    let (events, mut incoming) = connect_mock(&mut v, &view, "alpha.test");
    assert!(events.try_send(Event::Data(b"first".to_vec())).is_ok());
    v.run_until_parked();
    v.update(|_, cx| {
        let screen = view.read(cx).pipe.as_ref().unwrap().terminal.screen();
        assert_eq!(screen.lines[0][0].text, "first");
    });
    v.simulate_keystrokes("cmd-shift-n");
    let other = v.update(|w, cx| {
        assert!(view.read(cx).live);
        assert_eq!(view.read(cx).panel, None);
        assert_eq!(cx.windows().len(), 2);
        cx.windows()
            .into_iter()
            .find(|other| other.window_id() != w.window_handle().window_id())
            .unwrap()
    });
    let mut next = VisualTestContext::from_window(other, cx);
    next.update(|w, cx| {
        assert_eq!(active_tab(w, cx).read(cx).panel, Some(Panel::Hosts));
    });
    next.simulate_keystrokes("cmd-q");
    next.update(|w, cx| {
        assert_eq!(active_tab(w, cx).read(cx).panel, Some(Panel::Quit));
    });
    next.simulate_keystrokes("escape cmd-w");
    v.update(|w, cx| {
        assert_eq!(cx.windows().len(), 1);
        assert!(view.read(cx).live);
        w.activate_window();
    });
    v.simulate_input("x");
    assert!(matches!(incoming.try_recv(),Ok(Input::Data(text)) if text==b"x"));
    v.simulate_keystrokes("cmd-w");
    v.update(|_, cx| assert_eq!(view.read(cx).panel, Some(Panel::End)));
    v.simulate_keystrokes("escape");
    v.update(|_, cx| assert!(view.read(cx).live));
    assert!(
        events
            .try_send(Event::Disconnected("closed".into()))
            .is_ok()
    );
    v.run_until_parked();
    v.update(|_, cx| {
        let t = view.read(cx);
        assert!(!t.live && t.pipe.is_none());
        assert_eq!(t.panel, Some(Panel::Error));
    });
    assert!(events.is_closed());
}

#[gpui::test]
fn tab_clicks_and_shortcuts_keep_background_sessions_isolated(cx: &mut TestAppContext) {
    let (first, mut v) = workspace(cx);
    let (a, mut input_a) = connect_mock(&mut v, &first, "alpha.test");

    // Click the real +, then switch away from the still-open connection sheet.
    click(&mut v, 582., 27.);
    let second = v.update(|w, cx| {
        assert_eq!(cx.windows().len(), 1);
        let second = active_tab(w, cx);
        assert!(second != first);
        let t = second.read(cx);
        assert_eq!(t.panel, Some(Panel::Hosts));
        assert_eq!(t.header.len(), 2);
        second
    });
    // Manual entry remains available even when there are no saved hosts.
    click(&mut v, 609., 146.);
    v.update(|w, cx| assert!(second.read(cx).fields[0].focus_handle(cx).is_focused(w)));
    v.simulate_input("beta");
    click(&mut v, 350., 27.);
    v.update(|w, cx| {
        assert!(active_tab(w, cx) == first);
        assert!(first.read(cx).live);
        assert!(first.read(cx).ime.focus_handle(cx).is_focused(w));
    });
    click(&mut v, 602., 27.);
    v.update(|w, cx| {
        assert!(active_tab(w, cx) == second);
        let t = second.read(cx);
        assert_eq!(t.panel, Some(Panel::New));
        assert_eq!(t.fields[0].read(cx).value(), "beta");
    });

    let (b, mut input_b) = connect_mock(&mut v, &second, "beta.test");
    assert!(a.try_send(Event::Data(b"alpha-log".to_vec())).is_ok());
    assert!(b.try_send(Event::Data(b"beta-log".to_vec())).is_ok());
    v.run_until_parked();
    v.simulate_input("b");
    assert!(matches!(input_b.try_recv(), Ok(Input::Data(bytes)) if bytes == b"b"));
    assert!(input_a.is_empty());
    v.simulate_keystrokes("cmd-1");
    v.update(|w, cx| {
        assert!(active_tab(w, cx) == first);
        let t = first.read(cx);
        assert!(t.header.iter().all(|tab| tab.state == TabState::Live));
        let screen = t.pipe.as_ref().unwrap().terminal.screen();
        assert_eq!(screen.lines[0][0].text, "alpha-log");
    });
    v.simulate_input("a");
    assert!(matches!(input_a.try_recv(), Ok(Input::Data(bytes)) if bytes == b"a"));
    assert!(input_b.is_empty());
    v.simulate_keystrokes("ctrl-tab");
    v.update(|w, cx| {
        assert!(active_tab(w, cx) == second);
        let screen = second.read(cx).pipe.as_ref().unwrap().terminal.screen();
        assert_eq!(screen.lines[0][0].text, "beta-log");
    });

    // Closing the background tab must confirm the correct session first.
    click(&mut v, 545., 27.);
    v.update(|w, cx| {
        assert!(active_tab(w, cx) == first);
        assert_eq!(first.read(cx).panel, Some(Panel::End));
        assert!(first.read(cx).live && second.read(cx).live);
    });
    click(&mut v, 738., 413.);
    v.run_until_parked();
    assert!(matches!(input_a.try_recv(), Ok(Input::Close)));
    assert!(a.is_closed() && !b.is_closed());
    v.update(|w, cx| {
        assert_eq!(cx.windows().len(), 1);
        assert!(active_tab(w, cx) == second);
        assert_eq!(second.read(cx).header.len(), 1);
        assert!(second.read(cx).live);
    });
    v.simulate_input("z");
    assert!(matches!(input_b.try_recv(), Ok(Input::Data(bytes)) if bytes == b"z"));
}

#[gpui::test]
fn hosts_can_be_paged_and_edited_without_starting_a_connection(cx: &mut TestAppContext) {
    let (view, mut v) = workspace(cx);
    v.update(|_, cx| {
        let db = view.read(cx).store.as_ref().unwrap();
        for i in 1..=7 {
            db.save_host(
                None,
                &format!("lab{i}"),
                &Profile::parse(&format!("lab{i}.test"), "22", "guest", "").unwrap(),
            )
            .unwrap();
        }
    });
    v.simulate_keystrokes("cmd-k right");
    v.update(|_, cx| assert_eq!(view.read(cx).page, 1));
    click(&mut v, 660., 240.);
    v.update(|_, cx| {
        let t = view.read(cx);
        assert_eq!(t.kind, FormKind::Edit(2));
        assert_eq!(t.name, "lab2");
    });
    v.simulate_keystrokes("cmd-a");
    v.simulate_input("edited");
    v.simulate_keystrokes("enter");
    v.update(|_, cx| {
        let t = view.read(cx);
        assert_eq!(t.hosts.len(), 7);
        assert_eq!(t.hosts[5].name, "edited");
        assert_eq!(t.hosts[5].profile.host, "lab2.test");
        assert!(t.pipe.is_none());
    });
}

#[gpui::test]
fn quick_save_clears_password_and_does_not_connect(cx: &mut TestAppContext) {
    let (view, mut v) = workspace(cx);
    v.simulate_keystrokes("cmd-n");
    v.simulate_input("gateway");
    v.simulate_keystrokes("tab tab");
    v.simulate_input("guest");
    v.simulate_keystrokes("tab");
    v.simulate_input("temporary");
    click(&mut v, 393., 565.);
    v.update(|_, cx| {
        let t = view.read(cx);
        assert_eq!(t.panel, Some(Panel::Hosts));
        assert_eq!(t.hosts[0].name, "guest@gateway:22");
        assert!(t.hosts[0].profile.key_file.is_none());
        assert!(t.fields[4].read(cx).value().is_empty());
        assert!(t.pipe.is_none());
    });
}

#[gpui::test]
fn quick_save_with_remember_defers_password_storage_until_login(cx: &mut TestAppContext) {
    let (view, mut v) = workspace(cx);
    let p = Profile::parse("quick-save.test", "22", "guest", "").unwrap();
    let pin = "SHA256:QuickSave";
    v.update(|_, cx| {
        view.read(cx)
            .store
            .as_ref()
            .unwrap()
            .trust(&p, pin)
            .unwrap()
    });
    v.simulate_keystrokes("cmd-n");
    v.simulate_input(&p.host);
    v.simulate_keystrokes("tab tab");
    v.simulate_input(&p.user);
    v.simulate_keystrokes("tab");
    v.simulate_input("temporary");
    click(&mut v, 655., 403.);
    click(&mut v, 393., 565.);
    let request = attempt(&mut v);
    assert_eq!(request.profile, p);
    assert_eq!(request.pin.as_deref(), Some(pin));
    assert!(request.login.remember);
    assert!(request.login.password.as_ref().unwrap().as_str() == "temporary");
    assert!(crate::vault::read(&p, pin).unwrap().is_none());
    v.update(|_, cx| {
        let t = view.read(cx);
        assert_eq!(t.panel, Some(Panel::Connecting));
        assert!(t.fields[4].read(cx).value().is_empty());
        assert_eq!(t.store.as_ref().unwrap().hosts().unwrap()[0].profile, p);
    });
}

#[gpui::test]
fn opening_same_saved_host_and_recent_target_never_reuses_a_live_tab(cx: &mut TestAppContext) {
    let (first, mut v) = workspace(cx);
    let p = Profile::parse("shared.test", "2222", "guest", "").unwrap();
    let pin = "SHA256:Example";
    v.update(|_, cx| {
        let db = first.read(cx).store.as_ref().unwrap();
        db.save_host(None, "dev", &p).unwrap();
        db.trust(&p, pin).unwrap();
    });
    v.simulate_keystrokes("cmd-k");
    click(&mut v, 800., 240.);
    let a = attempt(&mut v);
    assert!(a.events.try_send(Event::Connected).is_ok());
    v.run_until_parked();
    click(&mut v, 582., 27.);
    v.update(|w, cx| {
        let selected = active_tab(w, cx);
        let t = selected.read(cx);
        assert_eq!(t.panel, Some(Panel::Hosts));
        assert_eq!(t.hosts.len(), 1);
        assert_eq!(t.hosts[0].name, "dev");
        assert_eq!(t.header.len(), 2);
        assert_eq!(t.header[0].title, "dev");
        assert!(first.read(cx).live);
    });
    // Select a row in the new tab. It must dial in place without a third draft.
    click(&mut v, 365., 240.);
    let b = attempt(&mut v);
    let second = v.update(|w, cx| {
        let tab = active_tab(w, cx);
        assert!(tab != first && first.read(cx).live);
        assert_eq!(tab.read(cx).panel, Some(Panel::Connecting));
        assert_eq!(tab.read(cx).header.len(), 2);
        assert_eq!(
            tab.read(cx)
                .header
                .iter()
                .map(|e| e.ordinal)
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert!(tab.read(cx).header.iter().all(|entry| entry.title == "dev"));
        tab
    });
    assert!(b.events.try_send(Event::Connected).is_ok());
    v.run_until_parked();
    click(&mut v, 70., 370.);
    let c = attempt(&mut v);
    for request in [&a, &b, &c] {
        assert_eq!(request.profile, p);
        assert_eq!(request.pin.as_deref(), Some(pin));
        assert!(request.login.password.is_none() && !request.login.remember);
        assert!(request.input.is_empty() && !request.events.is_closed());
    }
    v.update(|w, cx| {
        let tab = active_tab(w, cx);
        assert!(tab != second && tab != first);
        assert_eq!(tab.read(cx).header.len(), 3);
        assert_eq!(
            tab.read(cx)
                .header
                .iter()
                .map(|e| e.ordinal)
                .collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(tab.read(cx).panel, Some(Panel::Connecting));
        assert!(tab.read(cx).header.iter().all(|entry| entry.title == "dev"));
        assert_eq!(cx.windows().len(), 1);
    });
    v.simulate_keystrokes("cmd-w cmd-n");
    v.update(|w, cx| {
        let tab = active_tab(w, cx);
        assert_eq!(tab.read(cx).panel, Some(Panel::New));
        assert_eq!(tab.read(cx).header.len(), 3);
        assert!(first.read(cx).live && second.read(cx).live);
        assert_eq!(cx.windows().len(), 1);
    });
    assert!(
        a.input.is_empty() && b.input.is_empty() && !a.events.is_closed() && !b.events.is_closed()
    );
}

#[gpui::test]
fn picker_cancel_and_saved_password_retry_stay_in_their_tab(cx: &mut TestAppContext) {
    let (first, mut v) = workspace(cx);
    let p = Profile::parse("saved.test", "22", "guest", "").unwrap();
    v.update(|_, cx| {
        let db = first.read(cx).store.as_ref().unwrap();
        db.save_host(None, "集群", &p).unwrap();
        db.trust(&p, "SHA256:trusted").unwrap();
    });
    let (_a, input_a) = connect_mock(&mut v, &first, "other.test");
    v.simulate_keystrokes("cmd-t escape");
    v.update(|w, cx| {
        assert!(first == active_tab(w, cx));
        assert_eq!(first.read(cx).header.len(), 1);
    });
    v.simulate_keystrokes("cmd-k");
    click(&mut v, 800., 240.);
    let mut request = attempt(&mut v);
    v.update(|w, cx| {
        let t = active_tab(w, cx);
        assert!(first != t);
        assert_eq!(t.read(cx).panel, Some(Panel::Connecting));
        assert_eq!(t.read(cx).info().title, "集群");
    });
    assert!(
        request
            .events
            .try_send(Event::Password {
                key: false,
                can_remember: true,
                reason: "已保存的密码未通过验证，请重新输入"
            })
            .is_ok()
    );
    v.run_until_parked();
    click(&mut v, 351., 402.);
    v.simulate_input("replacement");
    v.simulate_keystrokes("enter");
    assert!(matches!(request.input.try_recv(),Ok(Input::Secret(s,true)) if s=="replacement"));
    assert!(input_a.is_empty());
    v.update(|w, cx| {
        let t = active_tab(w, cx);
        assert_eq!(t.read(cx).panel, Some(Panel::Connecting));
        assert!(t.read(cx).fields[4].read(cx).value().is_empty());
    });
}

#[gpui::test]
fn direct_connection_discards_manual_draft_credentials_and_handles_key_hosts(
    cx: &mut TestAppContext,
) {
    let (first, mut v) = workspace(cx);
    let p = Profile::parse("other.test", "2222", "guest", "~/id_test").unwrap();
    v.update(|_, cx| {
        first
            .read(cx)
            .store
            .as_ref()
            .unwrap()
            .save_host(None, "文件服务器", &p)
            .unwrap();
    });
    v.simulate_keystrokes("cmd-n tab tab tab");
    v.simulate_input("draft-only");
    click(&mut v, 655., 403.);
    v.simulate_keystrokes("cmd-k");
    click(&mut v, 800., 240.);
    let request = attempt(&mut v);
    assert_eq!(request.profile, p);
    assert!(request.login.password.is_none() && !request.login.remember);
    v.update(|_, cx| {
        let t = first.read(cx);
        assert!(t.fields[4].read(cx).value().is_empty());
        assert_eq!(t.info().title, "文件服务器");
        assert_eq!(t.auth, Auth::Key);
        assert!(!t.remember);
    });
}

#[gpui::test]
fn remember_is_per_tab_and_forgetting_requires_confirmation(cx: &mut TestAppContext) {
    let (first, mut v) = workspace(cx);
    let p = Profile::parse("remember.test", "22", "guest", "").unwrap();
    let pin = "SHA256:Example";
    v.update(|_, cx| {
        first
            .read(cx)
            .store
            .as_ref()
            .unwrap()
            .trust(&p, pin)
            .unwrap()
    });
    crate::vault::write(&p, pin, "sample").unwrap();
    v.simulate_keystrokes("cmd-n");
    v.simulate_input(&p.host);
    v.simulate_keystrokes("tab tab");
    v.simulate_input(&p.user);
    v.simulate_keystrokes("tab");
    v.simulate_input("draft");
    click(&mut v, 655., 403.);
    v.update(|_, cx| assert!(first.read(cx).remember));
    v.simulate_keystrokes("cmd-t");
    v.update(|w, cx| {
        let tab = active_tab(w, cx);
        assert!(tab != first && !tab.read(cx).remember);
        assert!(tab.read(cx).fields[4].read(cx).value().is_empty());
    });
    v.simulate_keystrokes("cmd-1");
    v.update(|w, cx| {
        let t = first.read(cx);
        assert!(t.remember && t.fields[4].focus_handle(cx).is_focused(w));
        assert!(t.fields[4].read(cx).value() == "draft");
    });
    click(&mut v, 766., 444.);
    v.update(|_, cx| assert_eq!(first.read(cx).panel, Some(Panel::ForgetPassword)));
    v.simulate_keystrokes("escape");
    assert!(crate::vault::read(&p, pin).unwrap().is_some());
    click(&mut v, 766., 444.);
    click(&mut v, 745., 414.);
    v.run_until_parked();
    assert!(crate::vault::read(&p, pin).unwrap().is_none());
    v.update(|_, cx| {
        let t = first.read(cx);
        assert!(!t.remember && !t.forgetting_busy);
        assert_eq!(t.panel, Some(Panel::New));
        assert!(t.fields[4].read(cx).value().is_empty());
        assert_eq!(
            t.store.as_ref().unwrap().pin(&p).unwrap().as_deref(),
            Some(pin)
        );
    });
}

#[gpui::test]
fn settings_save_and_apply_to_new_windows(cx: &mut TestAppContext) {
    let (view, mut v) = workspace(cx);
    click(&mut v, 100., 670.);
    v.update(|_, cx| {
        let tab = view.read(cx);
        assert_eq!(tab.panel, Some(Panel::Settings));
        assert_eq!(tab.section, Section::General);
    });
    for y in [225., 310., 395.] {
        click(&mut v, 852., y);
    }
    v.update(|_, cx| {
        let tab = view.read(cx);
        let saved = tab.store.as_ref().unwrap().settings().unwrap();
        assert_eq!(tab.prefs.settings, saved);
        assert!(saved.start_hosts && !saved.sidebar && !saved.show_recent);
        assert!(
            tab.expanded,
            "a startup default must not resize the current session"
        );
    });
    click(&mut v, 825., 557.);
    v.update(|_, cx| assert_eq!(view.read(cx).panel, None));
    v.simulate_keystrokes("cmd-,");
    v.update(|_, cx| assert_eq!(view.read(cx).panel, Some(Panel::Settings)));
    v.simulate_keystrokes("escape");
    click(&mut v, 195., 592.);
    v.update(|_, cx| {
        let t = view.read(cx);
        assert!(t.prefs.settings.motion && t.store.as_ref().unwrap().settings().unwrap().motion);
    });
    click(&mut v, 195., 592.);
    let window = cx.open_window(size(px(1140.), px(710.)), |w, cx| {
        Workspace::new(Start::Welcome, w, cx)
    });
    let mut next = VisualTestContext::from_window(window.into(), cx);
    next.update(|w, _| w.activate_window());
    next.run_until_parked();
    next.update(|w, cx| {
        let active = active_tab(w, cx);
        let tab = active.read(cx);
        assert_eq!(tab.panel, Some(Panel::Hosts));
        assert!(!tab.expanded && !tab.prefs.settings.show_recent);
    });
    next.simulate_keystrokes("cmd-,");
    click(&mut next, 852., 395.);
    next.simulate_keystrokes("escape");
    next.update(|w, cx| {
        assert_eq!(active_tab(w, cx).read(cx).panel, Some(Panel::Hosts));
        assert!(view.read(cx).prefs.settings.show_recent);
        assert!(cx.global::<Dials>().0.borrow().is_empty());
    });
}

#[gpui::test]
fn appearance_updates_a_live_terminal_and_restores_input(cx: &mut TestAppContext) {
    use crate::settings::{FontChoice, Theme};
    let (view, mut v) = workspace(cx);
    let (events, mut incoming) = connect_mock(&mut v, &view, "theme.test");
    assert!(events.try_send(Event::Data(b"hello".to_vec())).is_ok());
    v.run_until_parked();
    click(&mut v, 100., 670.);
    click(&mut v, 310., 255.);
    click(&mut v, 806., 260.);
    v.update(|_, cx| {
        let t = view.read(cx);
        assert_eq!(t.prefs.settings.theme, Theme::Daylight);
        let screen = t.pipe.as_ref().unwrap().terminal.screen();
        assert_eq!(screen.lines[0][0].text, "hello");
        assert_eq!(screen.lines[0][0].fg, 0x263347);
    });
    assert!(incoming.try_recv().is_err());
    click(&mut v, 680., 344.);
    v.simulate_keystrokes("escape");
    v.update(|_, cx| {
        let t = view.read(cx);
        assert!(!t.font_menu);
        assert_eq!(t.panel, Some(Panel::Settings));
    });
    click(&mut v, 680., 344.);
    let count = v.update(|_, cx| {
        assert!(view.read(cx).font_menu);
        cx.global::<Fonts>().0.len()
    });
    let top = 118. + 249_f32.min(459. - (32. * count as f32 + 12.));
    click(&mut v, 650., top + 54.);
    let before = v.update(|_, cx| {
        let t = view.read(cx);
        assert!(!t.font_menu);
        assert_eq!(t.prefs.settings.font, FontChoice::Monaco);
        t.grid
    });
    while let Ok(input) = incoming.try_recv() {
        assert!(matches!(input, Input::Resize(..)));
    }
    click(&mut v, 858., 397.);
    let after = v.update(|_, cx| {
        let t = view.read(cx);
        assert_eq!(t.prefs.settings.size, 16);
        assert_eq!(
            t.prefs.settings,
            t.store.as_ref().unwrap().settings().unwrap()
        );
        assert!(t.live);
        t.grid
    });
    assert_ne!(before, after);
    assert!(matches!(incoming.try_recv(), Ok(Input::Resize(cols,rows)) if (cols,rows)==after));
    v.simulate_keystrokes("escape");
    v.update(|w, cx| assert!(view.read(cx).ime.focus_handle(cx).is_focused(w)));
    v.simulate_input("x");
    assert!(matches!(incoming.try_recv(),Ok(Input::Data(text)) if text==b"x"));
}

#[gpui::test]
fn scroll_stays_in_the_terminal_with_the_sidebar_open_or_closed(cx: &mut TestAppContext) {
    let (view, mut v) = workspace(cx);
    let scroll = |v: &mut VisualTestContext, x, y| {
        v.simulate_event(ScrollEvent {
            position: point(px(x), px(y)),
            delta: gpui::ScrollDelta::Lines(point(0., 1.)),
            ..Default::default()
        })
    };
    for (x, y) in [
        (70., 120.),
        (248., 170.),
        (670., 51.),
        (800., 686.),
        (1137., 180.),
    ] {
        scroll(&mut v, x, y);
    }
    v.update(|_, cx| assert_eq!(view.read(cx).demo.offset, 0));
    scroll(&mut v, 310., 170.);
    v.update(|_, cx| assert_eq!(view.read(cx).demo.offset, 1));
    click(&mut v, 272., 28.);
    v.update(|_, cx| assert!(!view.read(cx).expanded));
    scroll(&mut v, 248., 170.);
    v.update(|_, cx| assert_eq!(view.read(cx).demo.offset, 2));
    v.simulate_keystrokes("cmd-,");
    scroll(&mut v, 310., 170.);
    v.update(|_, cx| assert_eq!(view.read(cx).demo.offset, 2));
}

#[gpui::test]
fn file_picker_is_bound_to_its_tab_and_transfer_can_be_cancelled(cx: &mut TestAppContext) {
    use crate::files::{Entry, Kind, Update};
    let (tab, mut v) = workspace(cx);
    let (events, mut input) = connect_mock(&mut v, &tab, "files.test");
    let next_job = |input: &mut mpsc::Receiver<Input>| loop {
        match input.try_recv() {
            Ok(Input::Resize(..)) => continue,
            Ok(Input::Files(job)) => break job,
            _ => panic!("expected a file request and no shell input"),
        }
    };
    click(&mut v, 997., 27.);
    assert!(matches!(next_job(&mut input).op,Operation::List(ref path) if path=="."));
    let entries = vec![
        Entry {
            name: "数据".into(),
            kind: Kind::Directory,
            size: None,
        },
        Entry {
            name: "results.tsv".into(),
            kind: Kind::File,
            size: Some(12),
        },
    ];
    let listing = || {
        Event::Files(Update::Directory {
            path: "/work".into(),
            entries: entries.clone(),
        })
    };
    assert!(events.try_send(listing()).is_ok());
    v.run_until_parked();
    v.update(|_, cx| assert!(tab.read(cx).files.open));
    click(&mut v, 890., 244.);
    assert!(cx.did_prompt_for_new_path());
    cx.simulate_new_path_selection(|_| Some("/tmp/renamed.tsv".into()));
    v.run_until_parked();
    let job = next_job(&mut input);
    assert!(
        matches!(job.op,Operation::Download{local,remote} if local.as_path()==std::path::Path::new("/tmp/renamed.tsv")&&remote=="/work/results.tsv")
    );
    assert!(
        events
            .try_send(Event::Files(Update::Progress(5, Some(12))))
            .is_ok()
    );
    v.run_until_parked();
    click(&mut v, 1093., 653.);
    assert!(job.cancelled.load(std::sync::atomic::Ordering::Relaxed));
    assert!(events.try_send(Event::Files(Update::Cancelled)).is_ok());
    v.run_until_parked();
    click(&mut v, 1036., 82.);
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|options| {
        assert!(options.files && !options.multiple && !options.directories);
        Some(vec!["/tmp/实验 1.tsv".into()])
    });
    v.run_until_parked();
    assert!(
        matches!(next_job(&mut input).op,Operation::Upload{remote,..} if remote=="/work/实验 1.tsv")
    );
    v.simulate_keystrokes("cmd-t");
    v.update(|w, cx| assert!(!active_tab(w, cx).read(cx).files.open));
    assert!(events.try_send(Event::Files(Update::Finished(25))).is_ok());
    v.run_until_parked();
    assert!(matches!(next_job(&mut input).op,Operation::List(ref path) if path=="/work"));
    assert!(events.try_send(listing()).is_ok());
    v.simulate_keystrokes("cmd-1");
    v.run_until_parked();
    click(&mut v, 838., 210.);
    assert!(matches!(next_job(&mut input).op,Operation::List(ref path) if path=="/work/数据"));
    assert!(
        events
            .try_send(Event::Files(Update::Failed("拒绝访问".into())))
            .is_ok()
    );
    v.run_until_parked();
    v.update(|_, cx| {
        let t = tab.read(cx);
        assert!(t.live && t.files.error && t.files.open);
        assert_eq!(t.files.path, "/work");
    });
    click(&mut v, 906., 128.);
    v.update(|w, cx| assert!(tab.read(cx).fields[6].focus_handle(cx).is_focused(w)));
    v.simulate_input("/test");
    v.simulate_keystrokes("enter");
    assert!(matches!(next_job(&mut input).op,Operation::List(ref path) if path=="/work/test"));
    assert!(events.try_send(listing()).is_ok());
    v.run_until_parked();
    v.simulate_keystrokes("cmd-shift-f");
    v.update(|w, cx| {
        assert!(!tab.read(cx).files.open && tab.read(cx).ime.focus_handle(cx).is_focused(w))
    });
}

#[gpui::test]
fn finder_drop_uses_the_visible_panel_directory_and_never_clicks_through(cx: &mut TestAppContext) {
    use crate::files::{Entry, Kind, Operation, Update};
    use gpui::FileDropEvent;
    let (view, mut v) = workspace(cx);
    let (events, mut incoming) = connect_mock(&mut v, &view, "drop.test");
    let drop_files = |v: &mut VisualTestContext, x, y, paths: &[&str]| {
        let position = point(px(x), px(y));
        v.simulate_event(FileDropEvent::Entered {
            position: point(px(5.), px(90.)),
            paths: gpui::ExternalPaths(paths.iter().map(std::path::PathBuf::from).collect()),
        });
        v.simulate_event(FileDropEvent::Pending { position });
        v.run_until_parked();
        v.simulate_event(FileDropEvent::Submit { position });
        v.simulate_event(FileDropEvent::Ended);
        v.run_until_parked();
    };
    let paths = &["/tmp/数据 1.tsv"];
    drop_files(&mut v, 864., 387., paths);
    assert!(incoming.is_empty(), "hidden panel");
    click(&mut v, 997., 27.);
    assert!(matches!(incoming.try_recv(), Ok(Input::Files(_))));
    while let Ok(msg) = incoming.try_recv() {
        assert!(matches!(msg, Input::Resize(..)));
    }
    drop_files(&mut v, 864., 387., paths);
    assert!(incoming.is_empty(), "waiting for initial directory");
    assert!(
        events
            .try_send(Event::Files(Update::Directory {
                path: "/home/guest".into(),
                entries: vec![
                    Entry {
                        name: "子目录".into(),
                        kind: Kind::Directory,
                        size: None,
                    },
                    Entry {
                        name: "readme.txt".into(),
                        kind: Kind::File,
                        size: Some(12),
                    },
                ]
            }))
            .is_ok()
    );
    v.run_until_parked();
    drop_files(&mut v, 344., 180., paths);
    assert!(incoming.is_empty(), "over the terminal");
    click(&mut v, 906., 128.);
    v.update(|_, cx| assert_eq!(view.read(cx).panel, Some(Panel::FilePath)));
    drop_files(&mut v, 1044., 520., paths);
    assert!(incoming.is_empty(), "modal is open");
    v.simulate_keystrokes("escape");
    // Finder can enter directly after a keypress, without a mouse move.
    v.update(|w, cx| {
        assert!(w.last_input_was_keyboard());
        assert!(view.read(cx).panel.is_none());
    });
    drop_files(&mut v, 864., 387., &["/tmp/a", "/tmp/b"]);
    assert!(incoming.is_empty(), "multiple files");
    v.update(|_, cx| assert!(view.read(cx).files.error));
    // Blank space, a directory, a downloadable file, the upload button and
    // the path field should all target the same displayed directory.
    for (x, y) in [
        (864., 387.),
        (839., 209.),
        (890., 244.),
        (1036., 82.),
        (906., 128.),
    ] {
        drop_files(&mut v, x, y, paths);
        let Ok(Input::Files(job)) = incoming.try_recv() else {
            panic!("expected a file request at ({x}, {y})");
        };
        let Operation::Upload { remote, local } = job.op else {
            panic!("dropping on a row must not activate it");
        };
        assert_eq!(remote, "/home/guest/数据 1.tsv");
        assert_eq!(local, std::path::Path::new(paths[0]));
        assert!(!cx.did_prompt_for_paths() && !cx.did_prompt_for_new_path());
        v.update(|_, cx| assert!(view.read(cx).panel.is_none()));
        drop_files(&mut v, 932., 327., paths);
        assert!(incoming.is_empty(), "busy panel");
        assert!(events.try_send(Event::Files(Update::Cancelled)).is_ok());
        v.run_until_parked();
    }
}

#[gpui::test]
fn offline_file_button_connects_selected_host_without_a_second_login(cx: &mut TestAppContext) {
    let (view, mut v) = workspace(cx);
    v.update(|_, cx| {
        let store = view.read(cx).store.as_ref().unwrap();
        let profile = Profile::parse("alias.example", "2222", "guest", "").unwrap();
        store.save_host(None, "qa", &profile).unwrap();
        store.save_host(None, "另一入口", &profile).unwrap();
    });
    v.simulate_keystrokes("cmd-shift-f");
    v.update(|_, cx| assert_eq!(view.read(cx).panel, Some(Panel::Hosts)));
    click(&mut v, 366., 302.);
    let mut peer = attempt(&mut v);
    assert!(peer.events.try_send(Event::Connected).is_ok());
    v.run_until_parked();
    v.update(|_, cx| {
        let tab = view.read(cx);
        assert!(tab.live && tab.files.open);
        assert_eq!(tab.recent[0].name, "qa");
    });
    assert!(matches!(peer.input.try_recv(), Ok(Input::Files(_))));
    assert!(
        peer.events
            .try_send(Event::Files(crate::files::Update::Failed(
                "SFTP 未启用".into()
            )))
            .is_ok()
    );
    v.run_until_parked();
    v.update(|_, cx| assert!(view.read(cx).live));
    click(&mut v, 70., 370.);
    let other = attempt(&mut v);
    assert_eq!(other.profile, peer.profile);
    v.update(|w, cx| {
        let next = active_tab(w, cx);
        assert_eq!(next.read(cx).session_name, "qa");
        assert!(!next.read(cx).files.open);
    });
}

// The mock captures the file promise only, so a drag cannot touch Finder,
// the local filesystem or the network in a simulated window.
#[derive(Default)]
pub(super) struct Finder(std::cell::RefCell<Vec<(String, crate::file_promise::Offer)>>);
impl gpui::Global for Finder {}
impl Finder {
    pub(super) fn record(&self, name: &str, offer: crate::file_promise::Offer) {
        self.0.borrow_mut().push((name.into(), offer));
    }
}

fn remote_drag(v: &mut VisualTestContext) -> crate::file_promise::Offer {
    let start = point(px(855.), px(212.));
    let moved = point(px(941.), px(212.));
    v.simulate_mouse_down(start, MouseButton::Left, Default::default());
    v.simulate_mouse_move(moved, MouseButton::Left, Default::default());
    v.run_until_parked();
    // Even a release on the original row must not open the save dialog.
    v.simulate_mouse_up(moved, MouseButton::Left, Default::default());
    v.run_until_parked();
    v.update(|_, cx| {
        assert!(!cx.has_active_drag(), "AppKit takes over the GPUI drag");
        let mut requests = cx.global::<Finder>().0.borrow_mut();
        assert_eq!(requests.len(), 1);
        let (name, offer) = requests.pop().unwrap();
        assert_eq!(name, "结果 1.tsv");
        offer
    })
}

fn accept_drop(offer: crate::file_promise::Offer) -> std::rc::Rc<std::cell::RefCell<Vec<bool>>> {
    let result = std::rc::Rc::new(std::cell::RefCell::new(vec![]));
    let captured = result.clone();
    let _ = offer.send(crate::file_promise::Destination::new(
        "/tmp/结果 1 2.tsv".into(),
        move |ok| captured.borrow_mut().push(ok),
    ));
    result
}

#[gpui::test]
fn drag_out_is_lazy_and_only_fulfils_finders_promise_on_the_original_tab(cx: &mut TestAppContext) {
    use crate::files::{Entry, Kind, Update};
    cx.update(|cx| cx.set_global(Finder::default()));
    let (tab, mut v) = workspace(cx);
    let (events, mut input) = connect_mock(&mut v, &tab, "files.test");
    click(&mut v, 997., 27.);
    assert!(matches!(input.try_recv(), Ok(Input::Files(_))));
    while let Ok(msg) = input.try_recv() {
        assert!(matches!(msg, Input::Resize(..)));
    }
    let listing = |path: &str| {
        Event::Files(Update::Directory {
            path: path.into(),
            entries: vec![
                Entry {
                    name: "结果 1.tsv".into(),
                    kind: Kind::File,
                    size: Some(64),
                },
                Entry {
                    name: "子目录".into(),
                    kind: Kind::Directory,
                    size: None,
                },
            ],
        })
    };
    assert!(events.try_send(listing("/work")).is_ok());
    v.run_until_parked();

    // Escape, missing drop destination, or an unsupported target.
    drop(remote_drag(&mut v));
    v.run_until_parked();
    assert!(!cx.did_prompt_for_new_path() && input.is_empty());
    let offer = remote_drag(&mut v);
    assert!(!cx.did_prompt_for_new_path() && input.is_empty());

    // Change directory and switch tabs before Finder asks for file contents.
    click(&mut v, 849., 242.);
    assert!(
        matches!(input.try_recv(), Ok(Input::Files(job)) if matches!(&job.op,Operation::List(path) if path=="/work/子目录"))
    );
    assert!(events.try_send(listing("/work/子目录")).is_ok());
    v.run_until_parked();
    v.simulate_keystrokes("cmd-t");
    let result = accept_drop(offer);
    v.run_until_parked();
    assert!(
        matches!(input.try_recv(), Ok(Input::Files(job)) if matches!(&job.op,Operation::Download{local,remote}
        if local == std::path::Path::new("/tmp/结果 1 2.tsv") && remote=="/work/结果 1.tsv"))
    );
    assert!(
        events
            .try_send(Event::Files(Update::Progress(10, Some(64))))
            .is_ok()
    );
    v.run_until_parked();
    assert!(result.borrow().is_empty());
    v.update(|w, cx| {
        assert!(!active_tab(w, cx).read(cx).files.locked());
        assert_eq!(tab.read(cx).files.progress, Some((10, Some(64))));
    });
    assert!(events.try_send(Event::Files(Update::Finished(64))).is_ok());
    v.run_until_parked();
    assert_eq!(&*result.borrow(), &[true]);
    assert!(input.is_empty());
}

#[gpui::test]
fn drag_out_rejects_busy_and_stale_sessions_and_reports_cancellation_once(cx: &mut TestAppContext) {
    use crate::files::{Entry, Kind, Update};
    cx.update(|cx| cx.set_global(Finder::default()));
    let (tab, mut v) = workspace(cx);
    let (events, mut input) = connect_mock(&mut v, &tab, "files.test");
    click(&mut v, 997., 27.);
    assert!(matches!(input.try_recv(), Ok(Input::Files(_))));
    while let Ok(msg) = input.try_recv() {
        assert!(matches!(msg, Input::Resize(..)));
    }
    assert!(
        events
            .try_send(Event::Files(Update::Directory {
                path: "/work".into(),
                entries: vec![Entry {
                    name: "结果 1.tsv".into(),
                    kind: Kind::File,
                    size: Some(64)
                }],
            }))
            .is_ok()
    );
    v.run_until_parked();
    let late = remote_drag(&mut v);
    let duplicate = remote_drag(&mut v);
    let status = accept_drop(remote_drag(&mut v));
    v.run_until_parked();
    let Ok(Input::Files(job)) = input.try_recv() else {
        panic!("expected a download")
    };
    let refused = accept_drop(duplicate);
    v.run_until_parked();
    assert_eq!(&*refused.borrow(), &[false]);
    assert!(input.is_empty());
    click(&mut v, 1093., 653.);
    assert!(job.cancelled.load(std::sync::atomic::Ordering::Relaxed));
    assert!(events.try_send(Event::Files(Update::Cancelled)).is_ok());
    v.run_until_parked();
    assert_eq!(&*status.borrow(), &[false]);
    let second = accept_drop(remote_drag(&mut v));
    v.run_until_parked();
    assert!(matches!(input.try_recv(), Ok(Input::Files(_))));
    v.update(|_, cx| tab.update(cx, |t, cx| t.stop(cx)));
    v.run_until_parked();
    assert_eq!(&*second.borrow(), &[false]);
    let (_other, mut next) = connect_mock(&mut v, &tab, "other.test");
    let stale = accept_drop(late);
    v.run_until_parked();
    assert_eq!(&*stale.borrow(), &[false]);
    // Closing the panel on disconnect may reflow the next terminal.
    while let Ok(msg) = next.try_recv() {
        assert!(matches!(msg, Input::Resize(..)), "stale file request");
    }
}
